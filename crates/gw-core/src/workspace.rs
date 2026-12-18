//! 客户端自报的工作目录解析(通用层,gw-cursor 与 gw-kiro 共用)。
//!
//! 由 `gw-cursor/src/workspace.rs` 上收而来(2026-12-17),判据逐字节照搬:
//! - system 里整行的 `Primary working directory: X`(Claude Code)/ `Working directory: X`(opencode);
//! - system 或第一条 user 消息里 `<environment_context>` 块内的 `<cwd>X</cwd>`(Codex)。
//!
//! 只收 POSIX 绝对路径(上游自称 Linux CLI / macOS IDE,Windows 路径与之矛盾)。

use serde_json::Value;

/// 工作目录最长字节数,超出视为取不到。
pub const CLIENT_CWD_MAX: usize = 1024;

/// 从 Anthropic 请求体里取客户端报的工作目录;取第一处命中。
pub fn client_cwd(body: &Value) -> Option<String> {
    let system = body.get("system").map(texts).unwrap_or_default();
    let first_user = body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|ms| ms.iter().find(|m| m.get("role").and_then(Value::as_str) == Some("user")))
        .and_then(|m| m.get("content"))
        .map(texts)
        .unwrap_or_default();
    client_cwd_from_texts(&system, &first_user)
}

/// [`client_cwd`] 的纯文本版:`system` = system 各段文本,`first_user` = 第一条 user 消息各段文本。
/// 先在 system 里找整行键名形态;都没有再在 system + 第一条 user 里找 Codex 的 `<cwd>`。
pub fn client_cwd_from_texts(system: &[String], first_user: &[String]) -> Option<String> {
    if let Some(p) = system.iter().find_map(|t| cwd_line(t)) {
        return Some(p);
    }
    system.iter().chain(first_user.iter()).find_map(|t| codex_cwd(t))
}

/// 字符串,或内容块数组里 `type=text` 的 `text`。
fn texts(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(items) => items
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

/// 整行形态:行首(允许缩进与 `- ` 列表符)就是键名。
fn cwd_line(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let l = line.trim_start();
        let l = l.strip_prefix("- ").unwrap_or(l);
        ["Primary working directory:", "Working directory:"]
            .iter()
            .find_map(|key| l.strip_prefix(key))
            .and_then(valid_cwd)
    })
}

/// Codex:`<environment_context>` 块内的 `<cwd>`。
fn codex_cwd(text: &str) -> Option<String> {
    let block_start = text.find("<environment_context>")?;
    let block = &text[block_start..];
    let block = &block[..block.find("</environment_context>")?];
    let start = block.find("<cwd>")? + "<cwd>".len();
    let end = block[start..].find("</cwd>")? + start;
    valid_cwd(&block[start..end])
}

fn valid_cwd(raw: &str) -> Option<String> {
    let p = raw.trim();
    let ok = p.starts_with('/') && p.len() <= CLIENT_CWD_MAX && !p.chars().any(char::is_control);
    ok.then(|| p.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 纯文本版与请求体版同口径() {
        let sys = vec!["x".to_string(), "# Environment\n - Primary working directory: /home/u/proj".to_string()];
        assert_eq!(client_cwd_from_texts(&sys, &[]).as_deref(), Some("/home/u/proj"));
        let codex_user = vec!["<environment_context>\n  <cwd>/work/repo</cwd>\n</environment_context>".to_string()];
        assert_eq!(client_cwd_from_texts(&[], &codex_user).as_deref(), Some("/work/repo"));
        let body = json!({"system": "Working directory: /srv/app", "messages": []});
        assert_eq!(client_cwd(&body).as_deref(), Some("/srv/app"));
        assert_eq!(client_cwd_from_texts(&["Working directory: C:\\x".to_string()], &[]), None);
    }
}
