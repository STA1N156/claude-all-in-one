//! 拒答证据留存:上游内容分类器拒答的请求,把完整客户报文落盘保留 48 小时。
//!
//! # 为什么要做
//!
//! 2026-11-29 追查「谁的违规请求让 10 个企业号被收回模型」时,DOG 不存请求正文,
//! caio 请求日志只留最新 2000 行(约 40 分钟),事发 3 小时后已无从查起。被拒的请求
//! 本身就是封号风险最高的那一类,单独留一份,下次能直接看到发了什么。
//!
//! # 做法
//!
//! - 目录 = 控制面库同级的 `refusal-evidence/`(容器里是 `/app/data/refusal-evidence`),
//!   目录 0700、文件 0600:里面是客户原文。
//! - 每条一个 `<毫秒时间戳>-<模型>-<号前缀>.json.gz`:元数据(时间、模型、号、终端用户、
//!   客户 key 的 sha256 前缀(不存 key 本身)、会话键前缀(对得上会话级拦截)、客户收到的
//!   拒答文案)+ 原始请求体。只在 Kiro worker 上留(与 [`super::conv_refusal`] 同开关)。
//! - 记录组装、哈希、压缩、写盘都丢给阻塞线程池,不卡请求收尾;失败只打日志。
//! - 清理:启动时一次;之后每次尝试写入(成功与否)若距上次清理超过 10 分钟,删 48 小时前的
//!   文件与残留的临时文件;总量超过 300MB 或 5000 个时从最旧的删起(139 根分区常年 80%+)。
//!
//! 未初始化(单测、没有库路径的进程)时不落盘。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

const DIR_NAME: &str = "refusal-evidence";
const RETENTION: Duration = Duration::from_secs(48 * 3600);
const MAX_TOTAL_BYTES: u64 = 300 * 1024 * 1024;
const MAX_FILES: usize = 5000;
const PURGE_EVERY: Duration = Duration::from_secs(600);

static DIR: OnceLock<PathBuf> = OnceLock::new();
static LAST_PURGE: Mutex<Option<Instant>> = Mutex::new(None);

/// 启动时调用一次:`db_path` 是控制面库路径,证据目录放在它旁边。
pub fn init(db_path: &Path) {
    let dir = db_path.parent().unwrap_or_else(|| Path::new(".")).join(DIR_NAME);
    if dir.exists() {
        purge(&dir, SystemTime::now());
    }
    *LAST_PURGE.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    let _ = DIR.set(dir);
}

/// 一条拒答证据的元数据(原始请求体另传)。
pub struct Meta<'a> {
    pub model: &'a str,
    pub account_id: &'a str,
    pub end_user: &'a str,
    pub client_key: &'a str,
    pub client_message: Option<&'a str>,
}

/// 记一条拒答证据。异步落盘,永不失败(失败只打日志)。
pub fn save(meta: Meta<'_>, body: &Value) {
    if !super::conv_refusal::enabled() {
        return;
    }
    let Some(dir) = DIR.get().cloned() else {
        return;
    };
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let name = format!("{now_ms}-{}-{}.json.gz", sanitize(meta.model, 40), sanitize(meta.account_id, 24));
    // 请求体的深拷贝躲不掉(要带进线程池);哈希与组装 JSON 都挪到线程池里做。
    let (model, account_id, end_user, client_key, client_message) = (
        meta.model.to_string(),
        meta.account_id.to_string(),
        meta.end_user.to_string(),
        meta.client_key.to_string(),
        meta.client_message.map(str::to_string),
    );
    let body = body.clone();
    let job = move || {
        let key_sha = hex_prefix(&Sha256::digest(client_key.as_bytes()), 6);
        let conv = super::conv_refusal::conv_key(&client_key, &end_user, &body).map(|k| hex_prefix(&k, 8));
        let record = serde_json::json!({
            "ts_ms": now_ms as u64,
            "model": model,
            "account_id": account_id,
            "end_user": end_user,
            "client_key_sha256": key_sha,
            "conv_key": conv,
            "client_message": client_message,
            "body": body,
        });
        write_and_purge(&dir, &name, &record);
    };
    match tokio::runtime::Handle::try_current() {
        Ok(h) => {
            h.spawn_blocking(job);
        }
        Err(_) => job(),
    }
}

fn write_and_purge(dir: &Path, name: &str, record: &Value) {
    if let Err(e) = write_one(dir, name, record) {
        tracing::warn!(error = %e, "拒答证据落盘失败");
    }
    // 写失败(多半是磁盘满)更要清理,所以不管成败都看一眼。
    let due = {
        let mut last = LAST_PURGE.lock().unwrap_or_else(|p| p.into_inner());
        let due = last.is_none_or(|t| t.elapsed() >= PURGE_EVERY);
        if due {
            *last = Some(Instant::now());
        }
        due
    };
    if due {
        purge(dir, SystemTime::now());
    }
}

fn write_one(dir: &Path, name: &str, record: &Value) -> std::io::Result<()> {
    create_private_dir(dir)?;
    let text = serde_json::to_string(record).map_err(std::io::Error::other)?;
    let gz = gw_store::gzip_text(&text);
    let tmp = dir.join(format!(".{name}.tmp"));
    write_private_file(&tmp, &gz)?;
    std::fs::rename(&tmp, dir.join(name))
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !dir.exists() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(unix)]
fn write_private_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(data)
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, data)
}

/// 删过期文件,再按总量 / 个数从最旧的删起。只碰本模块写的 `*.json.gz`。
fn purge(dir: &Path, now: SystemTime) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let entries: Vec<std::fs::DirEntry> = rd.filter_map(Result::ok).collect();
    // 写到一半失败残留的临时文件:超过 1 小时的直接删(正常写入毫秒级就 rename 掉了)。
    for e in &entries {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') && name.ends_with(".json.gz.tmp") {
            let stale = e
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > Duration::from_secs(3600)));
            if stale {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .iter()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json.gz"))
        .filter_map(|e| {
            let md = e.metadata().ok()?;
            Some((md.modified().ok()?, md.len(), e.path()))
        })
        .collect();
    files.sort_by_key(|f| f.0);
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    let mut count = files.len();
    let mut removed = 0usize;
    for (mtime, len, path) in &files {
        let expired = now.duration_since(*mtime).is_ok_and(|age| age > RETENTION);
        if !expired && total <= MAX_TOTAL_BYTES && count <= MAX_FILES {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total = total.saturating_sub(*len);
            count -= 1;
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::info!(removed, kept = count, kept_bytes = total, "拒答证据:清理过期/超量文件");
    }
}

fn hex_prefix(bytes: &[u8], n: usize) -> String {
    bytes.iter().take(n).map(|b| format!("{b:02x}")).collect()
}

/// 文件名片段:只留字母数字和 `-_.`,截断到 `max` 字符。
fn sanitize(s: &str, max: usize) -> String {
    let out: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .take(max)
        .collect();
    if out.is_empty() { "-".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 写入可读回且权限私有() {
        let dir = std::env::temp_dir().join(format!("refev-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let rec = json!({"model": "m", "body": {"messages": [{"role": "user", "content": "x"}]}});
        write_one(&dir, "1-m-a.json.gz", &rec).unwrap();
        let raw = std::fs::read(dir.join("1-m-a.json.gz")).unwrap();
        assert_eq!(&raw[..2], &[0x1f, 0x8b], "gzip");
        let s = gw_store::ungzip_text(raw);
        assert_eq!(serde_json::from_str::<Value>(&s).unwrap(), rec);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(dir.join("1-m-a.json.gz")).unwrap().permissions().mode();
            assert_eq!(m & 0o777, 0o600);
            let d = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(d & 0o777, 0o700);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 清理删过期留新的() {
        let dir = std::env::temp_dir().join(format!("refev-purge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_one(&dir, "old.json.gz", &json!({})).unwrap();
        write_one(&dir, "new.json.gz", &json!({})).unwrap();
        std::fs::write(dir.join("other.txt"), b"x").unwrap();
        std::fs::write(dir.join(".dead.json.gz.tmp"), b"x").unwrap();
        // 把「现在」挪到 49 小时后:两份都过期;但 other.txt 不是本模块的文件,不能碰。
        purge(&dir, SystemTime::now() + Duration::from_secs(49 * 3600));
        assert!(!dir.join("old.json.gz").exists() && !dir.join("new.json.gz").exists());
        assert!(dir.join("other.txt").exists());
        assert!(!dir.join(".dead.json.gz.tmp").exists(), "残留临时文件也清");
        write_one(&dir, "fresh.json.gz", &json!({})).unwrap();
        purge(&dir, SystemTime::now());
        assert!(dir.join("fresh.json.gz").exists(), "未过期、未超量不删");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 文件名清洗() {
        assert_eq!(sanitize("claude-opus-5-5", 40), "claude-opus-5-5");
        assert_eq!(sanitize("a/../b c", 40), "a_.._b_c");
        assert_eq!(sanitize("", 5), "-");
        assert_eq!(sanitize("abcdefgh", 3), "abc");
    }
}
