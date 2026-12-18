//! agy 子进程的隔离与附件落盘(2026-11-15)。
//!
//! ## 为什么要有
//!
//! agy 自带的 `read_file` / `list_dir` 等**读类工具不走 `session/request_permission`**(空 HOME
//! 默认配置实测;`allowNonWorkspaceAccess:false` 也挡不住),权限闸门拦不到。agy 若以 root 运行,
//! 任何用户都能让模型读出容器里的 `/app/config`、`/app/data`(管理密钥、全部号令牌)。
//! 读到的内容由 agy 直接经 HTTPS 发给 Google,网关不在这条路上,事后「去掉」做不到。
//!
//! 三层:
//! 1. **降权**([`privdrop_ids`]):agy 子进程跑在按账号派生的独立非 root uid 下,账号目录
//!    [`chown_tree`] 给它;root 600 的敏感文件它物理上读不到。这一层可靠。
//! 2. **会话绑定附件目录**([`session_attachment_dir`]):PDF 落到 `<账号目录>/att/<会话前缀>/`,
//!    前缀 = 进程随机密钥 + 会话 ID 的哈希,别的会话猜不到;路径只出现在本会话提示词里。
//! 3. **越界检测**([`find_violation`]):盯 agy 读类工具的 `tool_call` 通知,路径落在本会话
//!    允许范围外且服务器上真实存在时立即取消该轮。跟 agy 抢时间,尽力而为,是补充防线。
//!
//! 附件只支持 PDF(agy `read_file` 原生读 PDF,本机实测);图片本来就走 ACP image 块。
//! 落盘有 TTL 与总量上限([`sweep_attachments`]),服务器硬盘小。

use std::os::unix::fs::{lchown, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// 附件闲置多久删除(每次被请求引用都会续期)。客户端每轮都重发全量历史,删了也能按需重写。
pub const ATTACHMENT_TTL: Duration = Duration::from_secs(30 * 60);
/// 全部账号附件总量上限,超出按最久未用删除。
pub const ATTACHMENT_MAX_TOTAL_BYTES: u64 = 300 * 1024 * 1024;
/// 单个 PDF 上限(超出不落盘,告诉模型太大)。
pub const ATTACHMENT_MAX_FILE_BYTES: usize = 32 * 1024 * 1024;
/// 降权 uid 起点与跨度(按账号哈希取模,落在普通用户区间之外)。
const PRIVDROP_UID_BASE: u32 = 200_000;
const PRIVDROP_UID_SPAN: u64 = 100_000;
/// 账号目录下附件根目录名。
pub const ATTACHMENT_DIR_NAME: &str = "att";

/// agy 读类工具(这些工具不请求权限,只能事后检测)。
const READ_LIKE_TOOLS: [&str; 8] = [
    "read_file",
    "view_file",
    "view_file_outline",
    "list_dir",
    "grep_search",
    "find_by_name",
    "read_url_content",
    "view_code_item",
];

/// 当前进程是否以 root 运行(读 `/proc/self` 的属主即有效 uid,不引 libc)。
fn running_as_root() -> bool {
    std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0)
}

/// 本账号 agy 子进程应降到的 `(uid, gid)`。非 root 运行(本机开发)或 `AGY_PRIVDROP=0` 时返回 `None`。
pub fn privdrop_ids(account_id: &str) -> Option<(u32, u32)> {
    if std::env::var("AGY_PRIVDROP").as_deref() == Ok("0") || !running_as_root() {
        return None;
    }
    let d = Sha256::digest(account_id.as_bytes());
    let h = u64::from_be_bytes(d[..8].try_into().ok()?);
    let id = PRIVDROP_UID_BASE + (h % PRIVDROP_UID_SPAN) as u32;
    Some((id, id))
}

/// 递归把目录树属主改给降权用户(不跟随符号链接)。
pub fn chown_tree(root: &Path, uid: u32, gid: u32) -> std::io::Result<()> {
    lchown(root, Some(uid), Some(gid))?;
    let meta = std::fs::symlink_metadata(root)?;
    if meta.is_dir() {
        for entry in std::fs::read_dir(root)? {
            chown_tree(&entry?.path(), uid, gid)?;
        }
    }
    Ok(())
}

/// 进程级随机密钥(会话附件目录前缀用,重启后变化 = 别人无法离线推算)。
fn process_secret() -> &'static [u8; 32] {
    static SECRET: OnceLock<[u8; 32]> = OnceLock::new();
    SECRET.get_or_init(|| {
        let mut s = [0u8; 32];
        s[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        s[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        s
    })
}

/// 本会话的附件目录 `<账号目录>/att/<会话前缀>`(同进程内对同一会话稳定)。
pub fn session_attachment_dir(account_dir: &Path, base_conversation_id: &str) -> PathBuf {
    let mut h = Sha256::new();
    h.update(process_secret());
    h.update(base_conversation_id.as_bytes());
    let d = h.finalize();
    let prefix: String = d[..12].iter().map(|b| format!("{b:02x}")).collect();
    account_dir.join(ATTACHMENT_DIR_NAME).join(prefix)
}

fn ensure_dir_owned(dir: &Path, owner: Option<(u32, u32)>) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    if let Some((u, g)) = owner {
        lchown(dir, Some(u), Some(g))?;
        if let Some(parent) = dir.parent() {
            // att 根目录也要让降权用户能进
            lchown(parent, Some(u), Some(g))?;
        }
    }
    Ok(())
}

/// 落盘一个 PDF(内容哈希命名,已存在只续期),返回绝对路径。
fn store_pdf(dir: &Path, data: &[u8], owner: Option<(u32, u32)>) -> std::io::Result<PathBuf> {
    ensure_dir_owned(dir, owner)?;
    let d = Sha256::digest(data);
    let name: String = d[..12].iter().map(|b| format!("{b:02x}")).collect();
    let path = dir.join(format!("{name}.pdf"));
    if path.exists() {
        // 续期:TTL 按 mtime 算
        let _ = std::fs::File::options()
            .append(true)
            .open(&path)
            .and_then(|f| f.set_modified(SystemTime::now()));
        return Ok(path);
    }
    let tmp = dir.join(format!(".{name}.tmp"));
    std::fs::write(&tmp, data)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    if let Some((u, g)) = owner {
        lchown(&tmp, Some(u), Some(g))?;
    }
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// 一个 document 块应替换成的文本;不是需要处理的块返回 `None`。
fn materialize_block(
    block: &Value,
    dir: &Path,
    owner: Option<(u32, u32)>,
    stored: &mut usize,
) -> Option<Value> {
    if block.get("type").and_then(Value::as_str) != Some("document") {
        return None;
    }
    let src = block.get("source")?;
    if src.get("type").and_then(Value::as_str) != Some("base64") {
        return None; // 文本文档等交给原有渲染
    }
    let mime = src
        .get("media_type")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream");
    if mime.starts_with("text/") {
        return None;
    }
    let title = block
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("attachment");
    if mime != "application/pdf" {
        return Some(json!({
            "type": "text",
            "text": format!("[Attachment `{title}` ({mime}) cannot be read here: only PDF and image attachments are supported.]")
        }));
    }
    let raw = src.get("data").and_then(Value::as_str).unwrap_or("");
    use base64::Engine;
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(raw) else {
        return Some(json!({"type": "text", "text": format!("[PDF `{title}` is corrupted (invalid base64) and cannot be read.]")}));
    };
    if bytes.len() > ATTACHMENT_MAX_FILE_BYTES {
        return Some(json!({"type": "text", "text": format!(
            "[PDF `{title}` is too large ({} MB, limit {} MB) and cannot be read.]",
            bytes.len() / (1024 * 1024),
            ATTACHMENT_MAX_FILE_BYTES / (1024 * 1024)
        )}));
    }
    match store_pdf(dir, &bytes, owner) {
        Ok(path) => {
            *stored += 1;
            Some(json!({"type": "text", "text": format!(
                "[PDF attachment `{title}` is saved at {}. Read it with your read_file tool on exactly this path; \
do not read it again if you already have its content.]",
                path.display()
            )}))
        }
        Err(e) => {
            tracing::warn!("agy PDF 附件落盘失败: {e}");
            Some(json!({"type": "text", "text": format!("[PDF `{title}` could not be prepared for reading (server error).]")}))
        }
    }
}

fn materialize_array(arr: &mut [Value], dir: &Path, owner: Option<(u32, u32)>, stored: &mut usize) {
    for b in arr.iter_mut() {
        if let Some(rep) = materialize_block(b, dir, owner, stored) {
            *b = rep;
            continue;
        }
        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
            if let Some(inner) = b.get_mut("content").and_then(Value::as_array_mut) {
                materialize_array(inner, dir, owner, stored);
            }
        }
    }
}

/// 把请求体里所有 base64 PDF(消息正文与 tool_result 内)落盘到本会话附件目录,
/// 原位换成「用 read_file 读这个路径」的文字;其它二进制文档换成「不支持」说明。
/// 返回落盘(含续期)的 PDF 数。替换文本对同一文件跨轮逐字节稳定(内容哈希命名),不破坏续轮指纹。
pub fn materialize_documents(body: &mut Value, dir: &Path, owner: Option<(u32, u32)>) -> usize {
    let mut stored = 0;
    if let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for m in msgs.iter_mut() {
            if let Some(arr) = m.get_mut("content").and_then(Value::as_array_mut) {
                materialize_array(arr, dir, owner, &mut stored);
            }
        }
    }
    stored
}

/// 只落盘 tool_result 里的二进制文档,保留普通用户消息中的 PDF 给 ACP resource 通道。
pub fn materialize_tool_result_documents(body: &mut Value, dir: &Path, owner: Option<(u32, u32)>) -> usize {
    let mut stored = 0;
    if let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for m in msgs.iter_mut() {
            if let Some(arr) = m.get_mut("content").and_then(Value::as_array_mut) {
                for b in arr.iter_mut() {
                    if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                        if let Some(inner) = b.get_mut("content").and_then(Value::as_array_mut) {
                            materialize_array(inner, dir, owner, &mut stored);
                        }
                    }
                }
            }
        }
    }
    stored
}

/// 请求体里是否有需要落盘处理的 document 块(快路径:没有就不碰磁盘)。
pub fn has_binary_documents(body: &Value) -> bool {
    fn arr_has(arr: &[Value]) -> bool {
        arr.iter().any(|b| match b.get("type").and_then(Value::as_str) {
            Some("document") => b
                .get("source")
                .and_then(|s| s.get("type"))
                .and_then(Value::as_str)
                == Some("base64"),
            Some("tool_result") => b
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|a| arr_has(a)),
            _ => false,
        })
    }
    body.get("messages")
        .and_then(Value::as_array)
        .is_some_and(|msgs| {
            msgs.iter().any(|m| {
                m.get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|a| arr_has(a))
            })
        })
}

/// 清理所有账号的附件:删超过 TTL 的文件,总量超上限时按最久未用继续删,再删空目录。
/// 返回删除的文件数。`runtime_root` 下每个账号目录的 `att/` 都会被扫。
pub fn sweep_attachments(runtime_root: &Path, ttl: Duration, max_total: u64) -> usize {
    let now = SystemTime::now();
    let mut files: Vec<(PathBuf, SystemTime, u64)> = Vec::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let Ok(accts) = std::fs::read_dir(runtime_root) else {
        return 0;
    };
    for acct in accts.flatten() {
        let att = acct.path().join(ATTACHMENT_DIR_NAME);
        let Ok(sessions) = std::fs::read_dir(&att) else {
            continue;
        };
        for s in sessions.flatten() {
            let sp = s.path();
            if let Ok(entries) = std::fs::read_dir(&sp) {
                for f in entries.flatten() {
                    if let Ok(m) = f.metadata() {
                        if m.is_file() {
                            files.push((f.path(), m.modified().unwrap_or(now), m.len()));
                        }
                    }
                }
            }
            dirs.push(sp);
        }
    }
    let mut removed = 0;
    files.sort_by_key(|(_, t, _)| *t); // 最旧在前
    let mut total: u64 = files.iter().map(|(_, _, l)| *l).sum();
    for (p, t, len) in &files {
        let expired = now.duration_since(*t).unwrap_or_default() > ttl;
        if (expired || total > max_total) && std::fs::remove_file(p).is_ok() {
            removed += 1;
            total = total.saturating_sub(*len);
        }
    }
    for d in dirs {
        let _ = std::fs::remove_dir(d); // 只删得掉空目录
    }
    removed
}

/// 词法规整路径(处理 `.` / `..`,不访问文件系统、不跟随链接)。
fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 同号其他会话的私有数据所在(越界检测只保护这些;密钥、令牌、其他号的目录由降权后的
/// 操作系统权限挡住,不靠检测)。2026-11-15 起由「白名单外一律拦」改为只拦这些:前者 10 分钟
/// 误拦 agy 自己的 `mcp/` 工具定义 6 次,每次用户都吃一个 400。
pub fn session_protected_paths(home_dir: &Path, account_dir: &Path) -> Vec<PathBuf> {
    let base = home_dir.join(".gemini").join("antigravity-cli");
    vec![
        base.join("brain"),
        base.join("conversations"),
        base.join("annotations"),
        base.join("implicit"),
        base.join("conversation_summaries.db"),
        base.join("conversation_summaries.db-wal"),
        base.join("conversation_summaries.db-shm"),
        base.join("jetbox_summaries_proto.pb"),
        base.join("history.jsonl"),
        account_dir.join(ATTACHMENT_DIR_NAME),
    ]
}

/// 本会话在 agy HOME 里允许读的目录(均为 2026-11-15 线上误拦后补):
/// - `brain/<会话id>/`:agy 把计划/产物写在这再读回;
/// - `mcp/`:工具说明过长时 agy 把完整定义写成 `mcp/c_<哈希>/<工具>.json` 让模型按需读,只有工具 schema;
/// - `builtin/`:内置静态内容。
///
/// 同号其他会话的 brain、会话库、会话摘要库都不在内。
pub fn session_home_allowlist(home_dir: &Path, acp_session_id: &str) -> Vec<PathBuf> {
    let base = home_dir.join(".gemini").join("antigravity-cli");
    vec![
        base.join("brain").join(acp_session_id),
        base.join("mcp"),
        base.join("builtin"),
    ]
}

/// 检查 agy 读类工具调用的参数是否越界:取所有像路径的字符串参数(`~` 展开为 agy 的 HOME),
/// 规整后**落在受保护范围内(或是其上层目录的列举)、不在本会话允许前缀内、且服务器上真实存在**
/// 即越界。返回首个越界路径。
pub fn find_violation(
    tool_name: &str,
    args: &Value,
    workspace: &Path,
    home_dir: &Path,
    allowed_prefixes: &[PathBuf],
    protected: &[PathBuf],
) -> Option<String> {
    if !READ_LIKE_TOOLS.contains(&tool_name) {
        return None;
    }
    let mut candidates = Vec::new();
    collect_strings(args, &mut candidates);
    for raw in candidates {
        let s = raw.trim();
        let s = s.strip_prefix("file://").unwrap_or(s);
        let expanded;
        let p = if s == "~" {
            home_dir
        } else if let Some(rest) = s.strip_prefix("~/") {
            expanded = home_dir.join(rest);
            expanded.as_path()
        } else {
            Path::new(s)
        };
        let full = if p.is_absolute() {
            lexical_normalize(p)
        } else if s.contains("..") {
            lexical_normalize(&workspace.join(p))
        } else {
            continue; // 相对路径且无 `..` = 工作区内
        };
        if full.starts_with(workspace) || allowed_prefixes.iter().any(|a| full.starts_with(a)) {
            continue;
        }
        if !protected.iter().any(|p| full.starts_with(p)) {
            continue;
        }
        if std::fs::symlink_metadata(&full).is_ok() {
            return Some(full.display().to_string());
        }
    }
    None
}

fn collect_strings<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
    match v {
        Value::String(s) if s.starts_with('/') || s.starts_with('~') || s.starts_with("file://") || s.contains("..") => {
            out.push(s)
        }
        Value::Array(a) => a.iter().for_each(|x| collect_strings(x, out)),
        Value::Object(o) => o.values().for_each(|x| collect_strings(x, out)),
        _ => {}
    }
}

/// 删除 agy 为某个 ACP 会话留在 HOME 里的会话记录(会话关闭后调用,防同号其他会话翻看)。
pub fn remove_session_records(home_dir: &Path, acp_session_id: &str) {
    if acp_session_id.is_empty()
        || acp_session_id.contains('/')
        || acp_session_id.contains("..")
    {
        return;
    }
    let base = home_dir.join(".gemini").join("antigravity-cli");
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(
            base.join("conversations")
                .join(format!("{acp_session_id}.db{suffix}")),
        );
    }
    let _ = std::fs::remove_dir_all(base.join("brain").join(acp_session_id));
    let _ = std::fs::remove_file(
        base.join("annotations")
            .join(format!("{acp_session_id}.pbtxt")),
    );
}

/// 清掉某账号 HOME 里太久没动过的会话记录(对话库及其附属目录)。
///
/// 进程轮换后会话记录保留在盘上等下一轮 `session/resume`;登记表里的记录过期(2 小时)后
/// 这些文件就再也用不上了。每次拉起 agy 进程时扫一遍,防止越积越多。返回删掉的会话数。
pub fn sweep_stale_session_records(home_dir: &Path, max_age: std::time::Duration) -> usize {
    let conv_dir = home_dir
        .join(".gemini")
        .join("antigravity-cli")
        .join("conversations");
    let Ok(entries) = std::fs::read_dir(&conv_dir) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("db") {
            continue;
        }
        let stale = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > max_age);
        if !stale {
            continue;
        }
        if let Some(sid) = path.file_stem().and_then(|x| x.to_str()) {
            remove_session_records(home_dir, sid);
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 过期的会话记录被清掉_新的留着() {
        let home = std::env::temp_dir().join(format!("agy-sweep-{}", uuid::Uuid::new_v4().simple()));
        let base = home.join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(base.join("conversations")).unwrap();
        std::fs::create_dir_all(base.join("brain").join("old-sid")).unwrap();
        std::fs::write(base.join("conversations").join("old-sid.db"), b"x").unwrap();
        std::fs::write(base.join("conversations").join("old-sid.db-wal"), b"x").unwrap();
        std::fs::write(base.join("conversations").join("new-sid.db"), b"x").unwrap();
        // 保留期设为 0:凡是「现在之前」写的都算过期;再写一个新的验证不误删
        std::thread::sleep(std::time::Duration::from_millis(30));
        let removed = sweep_stale_session_records(&home, std::time::Duration::from_secs(3600));
        assert_eq!(removed, 0, "一小时内的都留着");
        let removed = sweep_stale_session_records(&home, std::time::Duration::ZERO);
        assert_eq!(removed, 2);
        assert!(!base.join("conversations").join("old-sid.db").exists());
        assert!(!base.join("conversations").join("old-sid.db-wal").exists());
        assert!(!base.join("brain").join("old-sid").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gw-agy-sbx-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn pdf_落盘换成读路径文字_同内容同路径_其他二进制文档标不支持() {
        use base64::Engine;
        let root = tmpdir("mat");
        let dir = session_attachment_dir(&root, "conv-1");
        let pdf_b64 = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4 fake");
        let mk = || {
            json!({"messages": [
                {"role": "user", "content": [
                    {"type": "document", "title": "a.pdf", "source": {"type": "base64", "media_type": "application/pdf", "data": pdf_b64}},
                    {"type": "text", "text": "看看"}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": [
                        {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": pdf_b64}},
                        {"type": "document", "title": "b.docx", "source": {"type": "base64", "media_type": "application/msword", "data": "AAAA"}}
                    ]}
                ]}
            ]})
        };
        let mut body = mk();
        assert!(has_binary_documents(&body));
        assert_eq!(materialize_documents(&mut body, &dir, None), 2);
        let t0 = body["messages"][0]["content"][0]["text"].as_str().unwrap().to_string();
        assert!(t0.contains(&dir.display().to_string()) && t0.contains("read_file"));
        let t1 = body["messages"][1]["content"][0]["content"][0]["text"].as_str().unwrap();
        assert!(t1.contains(&dir.display().to_string()));
        assert!(body["messages"][1]["content"][0]["content"][1]["text"]
            .as_str()
            .unwrap()
            .contains("only PDF and image"));
        assert!(!has_binary_documents(&body));
        // 第二轮同内容:替换文本逐字节一致(续轮指纹稳定)
        let mut body2 = mk();
        materialize_documents(&mut body2, &dir, None);
        assert_eq!(body2["messages"][0]["content"][0]["text"].as_str().unwrap(), t0);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "同内容只落一个文件");
        // 别的会话目录不同
        assert_ne!(session_attachment_dir(&root, "conv-2"), dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 清理按_ttl_与总量上限删最旧并删空目录() {
        let root = tmpdir("sweep");
        let d1 = root.join("acct1").join(ATTACHMENT_DIR_NAME).join("s1");
        std::fs::create_dir_all(&d1).unwrap();
        let old = d1.join("old.pdf");
        let new = d1.join("new.pdf");
        std::fs::write(&old, vec![0u8; 100]).unwrap();
        std::fs::write(&new, vec![0u8; 100]).unwrap();
        let f = std::fs::File::options().append(true).open(&old).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
        // 总量上限 150:old 超 TTL 先删,剩 100 不超限
        assert_eq!(sweep_attachments(&root, ATTACHMENT_TTL, 150), 1);
        assert!(!old.exists() && new.exists());
        // 上限 50:new 也删,目录空了一并删
        assert_eq!(sweep_attachments(&root, ATTACHMENT_TTL, 50), 1);
        assert!(!d1.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 越界检测只拦服务器上真实存在的范围外路径() {
        let root = tmpdir("viol");
        let ws = root.join("workspace");
        let att = root.join("att").join("abc");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&att).unwrap();
        let home = root.join("home");
        let brain = home.join(".gemini").join("antigravity-cli").join("brain");
        std::fs::create_dir_all(brain.join("sess-a")).unwrap();
        std::fs::create_dir_all(brain.join("sess-b")).unwrap();
        let mut allowed = vec![att.clone()];
        allowed.extend(session_home_allowlist(&home, "sess-a"));
        std::fs::create_dir_all(root.join("att").join("other")).unwrap();
        let protected = session_protected_paths(&home, &root);
        let fv = |args: Value| find_violation("read_file", &args, &ws, &home, &allowed, &protected);
        // 本会话附件:放行
        assert_eq!(fv(json!({"Path": att.join("x.pdf").display().to_string()})), None);
        // 同号别的会话的附件:拦;不在受保护范围的服务器路径(密钥靠降权挡):放行
        let bad = json!({"Path": root.join("att").join("other").display().to_string()});
        assert!(find_violation("list_dir", &bad, &ws, &home, &allowed, &protected).is_some());
        assert_eq!(fv(json!({"Path": root.display().to_string()})), None);
        // 用 .. 从工作区爬出去:规整后落在本会话附件内放行,落进别的会话附件拦
        assert_eq!(fv(json!({"DirectoryPath": "../att/abc"})), None);
        assert!(fv(json!({"DirectoryPath": "../att/other"})).is_some());
        // 客户端机器上的路径(服务器不存在):放行
        assert_eq!(fv(json!({"Path": "/mnt/c/Users/someone/Desktop/a.pdf"})), None);
        // 本会话自己的 brain(含 ~ 写法):放行;同号别的会话的 brain、HOME 根:拦
        assert_eq!(fv(json!({"Path": brain.join("sess-a").display().to_string()})), None);
        assert_eq!(fv(json!({"Path": "~/.gemini/antigravity-cli/brain/sess-a"})), None);
        assert!(fv(json!({"Path": brain.join("sess-b").display().to_string()})).is_some());
        assert_eq!(fv(json!({"Path": "~/.gemini"})), None, "HOME 根不在保护范围(没有会话数据)");
        // agy 写给模型按需读的工具定义:放行
        let mcpdir = home.join(".gemini").join("antigravity-cli").join("mcp").join("c_1");
        std::fs::create_dir_all(&mcpdir).unwrap();
        assert_eq!(fv(json!({"Path": mcpdir.join("Skill.json").display().to_string()})), None);
        // 非读类工具不管
        assert_eq!(find_violation("mcp_c_read", &bad, &ws, &home, &allowed, &protected), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
