//! 拒答证据的摘要提取与目录索引(只读)。
//!
//! 证据文件由 worker 的 `gates::refusal_evidence` 写入,写完即不再改,所以按文件名缓存
//! 解析结果:每次列表只解析新出现的文件,消失的从缓存移除。管理员「长期保留」的文件
//! 挪进 `kept/` 子目录 —— worker 的清理只扫顶层 `*.json.gz`,不会碰它。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const KEPT_DIR: &str = "kept";
/// 预览截取字数。
const PREVIEW_CHARS: usize = 200;

/// 证据文件名是否合法:`<毫秒>-<模型/号片段>.json.gz`,片段只含 `[A-Za-z0-9._-]`。
/// 所有按名字访问文件的接口都先过它(防路径穿越:不含 `/`,也不以 `.` 开头)。
pub fn valid_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json.gz") else {
        return false;
    };
    let Some((ts, rest)) = stem.split_once('-') else {
        return false;
    };
    !ts.is_empty()
        && ts.len() <= 20
        && ts.bytes().all(|b| b.is_ascii_digit())
        && !rest.is_empty()
        && rest.len() <= 128
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// 一份证据的摘要(不含请求全文)。
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub name: String,
    pub ts_ms: u64,
    pub model: String,
    pub account_id: String,
    pub end_user: String,
    /// 客户 key 的 sha256 前 6 字节(hex),证据里不存 key 本身。
    pub key_hash: String,
    /// 会话键前缀(对得上会话级拦截);报文太短建不出键时为空。
    pub conv_key: String,
    /// 客户收到的拒答文案。
    pub client_message: String,
    /// 拦截类别(从文案里的「类别:XXX」取,取不到为空)。
    pub category: String,
    pub messages: usize,
    pub tools: usize,
    pub system_chars: usize,
    pub body_bytes: usize,
    pub has_media: bool,
    /// 最后一条用户消息的文字开头。
    pub preview: String,
    /// 系统提示指纹(数字与模型行规范化后的 sha256 前 6 字节);无系统提示为空。
    pub system_fp: String,
    /// 客户端形态猜测(Chatbox / 编码 agent / ACP 代理 / agent / 空)。
    pub client: String,
    /// 文件解析失败(损坏或格式不对)。
    pub broken: bool,
}

/// 从证据记录(已解压的 JSON)提取摘要。`body_bytes` 用解压后的总长近似。
pub fn summarize(name: &str, rec: &Value, raw_len: usize) -> Summary {
    let s = |k: &str| rec.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let body = rec.get("body").unwrap_or(&Value::Null);
    let system = system_text(body.get("system"));
    let messages = body.get("messages").and_then(Value::as_array);
    let tool_names: Vec<&str> = body
        .get("tools")
        .and_then(Value::as_array)
        .map(|ts| ts.iter().filter_map(|t| t.get("name").and_then(Value::as_str)).collect())
        .unwrap_or_default();
    let client_message = s("client_message");
    Summary {
        name: name.to_string(),
        ts_ms: rec.get("ts_ms").and_then(Value::as_u64).unwrap_or_else(|| ts_from_name(name)),
        model: s("model"),
        account_id: s("account_id"),
        end_user: s("end_user"),
        key_hash: s("client_key_sha256"),
        conv_key: s("conv_key"),
        category: category(&client_message),
        client_message,
        messages: messages.map_or(0, Vec::len),
        tools: tool_names.len(),
        system_chars: system.chars().count(),
        body_bytes: raw_len,
        has_media: messages.is_some_and(|ms| ms.iter().any(|m| has_media(m.get("content")))),
        preview: messages.map(|ms| last_user_preview(ms)).unwrap_or_default(),
        system_fp: system_fingerprint(&system),
        client: guess_client(&system, &tool_names).to_string(),
        broken: false,
    }
}

/// 解析失败的文件也列出来(只有文件名里的信息),方便发现并处理。
pub fn broken(name: &str) -> Summary {
    let model = name
        .strip_suffix(".json.gz")
        .and_then(|s| s.split_once('-'))
        .map(|(_, rest)| rest.split("-agy-").next().unwrap_or(rest).to_string())
        .unwrap_or_default();
    Summary {
        name: name.to_string(),
        ts_ms: ts_from_name(name),
        model,
        account_id: String::new(),
        end_user: String::new(),
        key_hash: String::new(),
        conv_key: String::new(),
        client_message: String::new(),
        category: String::new(),
        messages: 0,
        tools: 0,
        system_chars: 0,
        body_bytes: 0,
        has_media: false,
        preview: String::new(),
        system_fp: String::new(),
        client: String::new(),
        broken: true,
    }
}

fn ts_from_name(name: &str) -> u64 {
    name.split('-').next().and_then(|t| t.parse().ok()).unwrap_or(0)
}

/// system 可能是字符串,也可能是 `[{type:text,text}]` 数组。
pub fn system_text(sys: Option<&Value>) -> String {
    match sys {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// 「类别:PROMPT_BLOCKED,…」→ `PROMPT_BLOCKED`。全角/半角冒号都认。
fn category(msg: &str) -> String {
    let Some(i) = msg.find("类别") else {
        return String::new();
    };
    let rest = msg[i + "类别".len()..].trim_start_matches([':', '：', ' ']);
    rest.chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

fn has_media(content: Option<&Value>) -> bool {
    let Some(Value::Array(blocks)) = content else {
        return false;
    };
    blocks.iter().any(|b| match b.get("type").and_then(Value::as_str) {
        Some("image" | "document") => true,
        Some("tool_result") => has_media(b.get("content")),
        _ => false,
    })
}

/// 最后一条 user 消息里的文字(跳过 tool_result),截前 [`PREVIEW_CHARS`] 字。
fn last_user_preview(messages: &[Value]) -> String {
    let Some(m) = messages.iter().rev().find(|m| m.get("role").and_then(Value::as_str) == Some("user")) else {
        return String::new();
    };
    let text = match m.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect();
            if texts.is_empty() {
                let kinds: HashSet<&str> = blocks.iter().filter_map(|b| b.get("type").and_then(Value::as_str)).collect();
                if kinds.contains("tool_result") {
                    "[工具结果]".to_string()
                } else if kinds.contains("image") {
                    "[图片]".to_string()
                } else {
                    String::new()
                }
            } else {
                texts.join("\n")
            }
        }
        _ => String::new(),
    };
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(PREVIEW_CHARS).collect()
}

/// 系统提示指纹。同一客户端模板在不同时间、不同模型下要算出同一个值,所以先规范化:
/// 去掉 `Current model:` 这类模型行,数字串替换成 `#`(日期、时间戳、计数),空白折叠。
pub fn system_fingerprint(system: &str) -> String {
    if system.trim().is_empty() {
        return String::new();
    }
    let mut norm = String::with_capacity(system.len());
    for line in system.lines() {
        let l = line.trim();
        let lower = l.to_ascii_lowercase();
        if lower.starts_with("current model:") || lower.starts_with("model:") {
            continue;
        }
        let mut in_digits = false;
        for c in l.chars() {
            if c.is_ascii_digit() {
                if !in_digits {
                    norm.push('#');
                }
                in_digits = true;
            } else {
                in_digits = false;
                if c.is_whitespace() {
                    if !norm.ends_with(' ') {
                        norm.push(' ');
                    }
                } else {
                    norm.push(c);
                }
            }
        }
        norm.push('\n');
    }
    hex_prefix(&Sha256::digest(norm.as_bytes()), 6)
}

fn guess_client(system: &str, tools: &[&str]) -> &'static str {
    if system.contains("Chatbox") {
        return "Chatbox";
    }
    let has = |n: &str| tools.contains(&n);
    if has("Read") && has("Edit") && has("Glob") {
        return "编码 agent";
    }
    if tools.iter().any(|t| t.starts_with("acp_")) {
        return "ACP 代理";
    }
    if tools.len() >= 10 {
        return "agent";
    }
    ""
}

pub fn hex_prefix(bytes: &[u8], n: usize) -> String {
    bytes.iter().take(n).map(|b| format!("{b:02x}")).collect()
}

/// 读一份证据并解压解析。
pub fn read_record(path: &Path) -> anyhow::Result<(Value, usize)> {
    let raw = std::fs::read(path)?;
    let text = gw_store::ungzip_text(raw);
    let len = text.len();
    Ok((serde_json::from_str(&text)?, len))
}

/// 证据目录索引:按文件名缓存摘要。
pub struct EvidenceIndex {
    root: PathBuf,
    cache: Mutex<HashMap<String, Arc<Summary>>>,
}

/// 一次扫描的结果:摘要 + 是否在 `kept/`。
pub struct Entry {
    pub summary: Arc<Summary>,
    pub kept: bool,
}

impl EvidenceIndex {
    pub fn new(root: PathBuf) -> Self {
        Self { root, cache: Mutex::new(HashMap::new()) }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn kept_dir(&self) -> PathBuf {
        self.root.join(KEPT_DIR)
    }

    /// 找到文件当前所在路径(顶层或 kept/),不存在为 None。调用方须先 [`valid_name`]。
    pub fn locate(&self, name: &str) -> Option<(PathBuf, bool)> {
        let top = self.root.join(name);
        if top.is_file() {
            return Some((top, false));
        }
        let kept = self.kept_dir().join(name);
        kept.is_file().then_some((kept, true))
    }

    /// 扫描两层目录,补齐新文件的摘要,剔除已消失的。阻塞 IO,调用方放到 spawn_blocking。
    pub fn scan(&self) -> Vec<Entry> {
        let mut names: Vec<(String, bool)> = list_names(&self.root).into_iter().map(|n| (n, false)).collect();
        names.extend(list_names(&self.kept_dir()).into_iter().map(|n| (n, true)));
        // 同名同时出现在两处(挪动的瞬间)只算一份,以 kept 为准。
        let mut seen: HashMap<String, bool> = HashMap::new();
        for (n, k) in names {
            let e = seen.entry(n).or_insert(k);
            *e = *e || k;
        }
        let missing: Vec<(String, bool)> = {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            seen.iter().filter(|(n, _)| !cache.contains_key(*n)).map(|(n, k)| (n.clone(), *k)).collect()
        };
        let parsed: Vec<(String, Arc<Summary>)> = missing
            .into_iter()
            .filter_map(|(n, kept)| {
                let dir = if kept { self.kept_dir() } else { self.root.clone() };
                let s = match read_record(&dir.join(&n)) {
                    Ok((rec, len)) => summarize(&n, &rec, len),
                    // 读文件本身失败(挪动/清理的瞬间、权限)不缓存,下次再试;只有内容坏了才记成损坏。
                    Err(e) if e.downcast_ref::<std::io::Error>().is_some() => return None,
                    Err(e) => {
                        tracing::warn!(file = %n, error = %e, "拒答证据解析失败");
                        broken(&n)
                    }
                };
                Some((n, Arc::new(s)))
            })
            .collect();
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        cache.extend(parsed);
        cache.retain(|n, _| seen.contains_key(n));
        let mut out: Vec<Entry> = seen
            .into_iter()
            .filter_map(|(n, kept)| cache.get(&n).map(|s| Entry { summary: s.clone(), kept }))
            .collect();
        out.sort_by(|a, b| b.summary.ts_ms.cmp(&a.summary.ts_ms).then_with(|| b.summary.name.cmp(&a.summary.name)));
        out
    }
}

fn list_names(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| valid_name(n))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chatbox_rec(model: &str, date: &str) -> Value {
        json!({
            "ts_ms": 1796000000000u64,
            "model": model,
            "account_id": "agy-x",
            "end_user": "",
            "client_key_sha256": "e920e16befe5",
            "conv_key": "ebe434c6bd0ed2db",
            "client_message": "请求被模型的内容安全分类器拒绝(类别:PROMPT_BLOCKED,上游内容风控拦截了这次请求)",
            "body": {
                "model": model,
                "system": [{"type": "text", "text": format!("You are a helpful assistant.\n\nAdditional info (Chatbox)\n## Runtime\nCurrent model: {model}\nConversation started: {date}")}],
                "messages": [
                    {"role": "user", "content": "第一句"},
                    {"role": "assistant", "content": "好"},
                    {"role": "user", "content": [{"type": "text", "text": "  继续\n讲\t故事 "}, {"type": "image", "source": {}}]}
                ]
            }
        })
    }

    #[test]
    fn 摘要提取_chatbox() {
        let s = summarize("1796000000000-gemini-4-argon-agy-x.json.gz", &chatbox_rec("gemini-4-argon", "2026-11-30 10:00"), 1234);
        assert_eq!(s.category, "PROMPT_BLOCKED");
        assert_eq!((s.messages, s.tools, s.body_bytes), (3, 0, 1234));
        assert!(s.has_media);
        assert_eq!(s.preview, "继续 讲 故事");
        assert_eq!(s.client, "Chatbox");
        assert_eq!(s.key_hash, "e920e16befe5");
        assert_eq!(s.system_fp.len(), 12);
    }

    #[test]
    fn 系统提示指纹忽略日期与模型行() {
        let a = summarize("1-a.json.gz", &chatbox_rec("gemini-4-argon", "2026-11-30 10:00"), 0).system_fp;
        let b = summarize("2-b.json.gz", &chatbox_rec("gemini-4-carbon", "2026-12-01 23:59"), 0).system_fp;
        assert_eq!(a, b);
        assert_ne!(a, system_fingerprint("You are a pirate."));
        assert_eq!(system_fingerprint("  \n"), "");
    }

    #[test]
    fn 客户端猜测() {
        assert_eq!(guess_client("", &["Read", "Edit", "Glob", "Write"]), "编码 agent");
        assert_eq!(guess_client("", &["acp_status"]), "ACP 代理");
        let many: Vec<&str> = (0..12).map(|_| "t").collect();
        assert_eq!(guess_client("", &many), "agent");
        assert_eq!(guess_client("hi", &[]), "");
    }

    #[test]
    fn 类别提取() {
        assert_eq!(category("拒绝(类别:PROMPT_BLOCKED,上游)"), "PROMPT_BLOCKED");
        assert_eq!(category("类别: CYBER)"), "CYBER");
        assert_eq!(category("类别：VIOLENCE，"), "VIOLENCE");
        assert_eq!(category("无"), "");
    }

    #[test]
    fn 文件名校验() {
        assert!(valid_name("1796009312272-gemini-4-neon-agy-amsa2353.json.gz"));
        assert!(valid_name("1-m-a_b.c.json.gz"));
        for bad in [
            "../x.json.gz",
            "1-../../etc/passwd.json.gz",
            "1-a/b.json.gz",
            ".1-a.json.gz.tmp",
            "abc-x.json.gz",
            "1-.json.gz",
            "1-x.json",
            "1-x y.json.gz",
            "",
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn 扫描缓存_保留目录与损坏文件() {
        let dir = std::env::temp_dir().join(format!("refidx-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(KEPT_DIR)).unwrap();
        let w = |p: PathBuf, ts: u64, model: &str| {
            let mut v = chatbox_rec(model, "d");
            v["ts_ms"] = json!(ts);
            std::fs::write(p, gw_store::gzip_text(&v.to_string())).unwrap()
        };
        w(dir.join("2-gemini-4-argon-agy-a.json.gz"), 2, "gemini-4-argon");
        w(dir.join(KEPT_DIR).join("1-gemini-4-carbon-agy-b.json.gz"), 1, "gemini-4-carbon");
        std::fs::write(dir.join("3-gemini-4-neon-agy-c.json.gz"), b"not gzip json").unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        let idx = EvidenceIndex::new(dir.clone());
        let v = idx.scan();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].summary.name, "3-gemini-4-neon-agy-c.json.gz", "按时间倒序");
        assert!(v[0].summary.broken);
        assert_eq!(v[0].summary.model, "gemini-4-neon");
        assert!(v[2].kept && !v[1].kept);
        std::fs::remove_file(dir.join("2-gemini-4-argon-agy-a.json.gz")).unwrap();
        assert_eq!(idx.scan().len(), 2, "消失的文件从结果与缓存里剔除");
        assert_eq!(idx.cache.lock().unwrap().len(), 2);
        assert!(idx.locate("1-gemini-4-carbon-agy-b.json.gz").unwrap().1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
