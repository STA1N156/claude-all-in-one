//! 上游流里「看不见的提示」观察(2026-12-03,只记日志,不改任何行为)。
//!
//! 背景:号被 Kiro 限制使用模型时,提示是经 `response.refusal.delta` 当正文流下来的;有人
//! 反映最终封号前上游还会先给一次警告,但网关此前:
//! - 不认识的 SSE 事件统一折成 passthrough、不留痕;
//! - 拒答文字只当正文转发,不落日志;
//! - 收尾事件只读停止原因,其余字段不看。
//!
//! 这里把这三处都记下来,方便找到「警告」长什么样、走哪条路。日志都截断,不记客户内容
//! (拒答文字是上游写的;未知事件只记类型与前 300 字)。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde_json::Value;

/// 已知、无需关注的 Responses SSE 类型(其余算「未知」)。
const KNOWN_SSE: &[&str] = &[
    "kiro:keep_alive",
    "response.created",
    "response.in_progress",
    "response.queued",
    "response.output_item.added",
    "response.output_item.done",
    "response.content_part.added",
    "response.content_part.done",
    "response.output_text.delta",
    "response.output_text.done",
    "response.output_text.annotation.added",
    "response.reasoning_text.delta",
    "response.reasoning_text.done",
    "response.reasoning.delta",
    "response.reasoning.done",
    "response.reasoning_part.added",
    "response.reasoning_part.done",
    "response.reasoning_summary_part.added",
    "response.reasoning_summary_part.done",
    "response.reasoning_summary_text.delta",
    "response.reasoning_summary_text.done",
    "response.function_call_arguments.delta",
    "response.function_call_arguments.done",
    "response.refusal.delta",
    "response.refusal.done",
    "response.completed",
    "response.incomplete",
    "response.failed",
    "error",
];

/// 旧协议已处理的事件类型。
const KNOWN_EVENTS: &[&str] = &[
    "assistantResponseEvent",
    "reasoningContentEvent",
    "toolUseEvent",
    "tokenUsageEvent",
    "contextUsageEvent",
    "meteringEvent",
    "metadataEvent",
];

/// 字段名里出现这些词就记下来(只看键名,不看正文)。
const WATCH_KEYS: &[&str] = &["warn", "notice", "notif", "violat", "strike", "suspend", "restrict"];
/// 回显请求 / 承载模型输出的字段:里面是客户内容(工具 schema、指令、正文、推理),不扫不记。
const SKIP_KEYS: &[&str] = &["tools", "instructions", "input", "output", "text", "delta", "part", "item", "arguments", "reasoning", "content", "summary"];

const PREVIEW: usize = 300;

static SEEN: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// 同一种东西只在第 1、10、100、1000… 次记日志,免得刷屏。
fn should_log(key: &str) -> bool {
    let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    if seen.len() > 10_000 {
        seen.clear();
    }
    let n = seen.entry(key.to_owned()).or_insert(0);
    *n += 1;
    let n = *n;
    let mut m = n;
    while m % 10 == 0 {
        m /= 10;
    }
    m == 1
}

fn preview(s: &str) -> String {
    s.chars().take(PREVIEW).collect()
}

/// 新协议:每条 SSE 事件过一遍。
pub fn observe_sse(kind: &str, v: &Value) {
    if kind == "response.refusal.done" {
        let text = v.get("refusal").and_then(Value::as_str).unwrap_or("");
        tracing::warn!(refusal = %preview(text), "上游拒答文字(response.refusal.done,已当正文下发)");
    }
    if !KNOWN_SSE.contains(&kind) && should_log(&format!("sse:{kind}")) {
        // 只记字段名结构,不记值(未知事件里可能带正文 / 推理)。
        tracing::warn!(kind, keys = %preview(&key_shape(v, 0)), "上游出现未识别的 SSE 事件");
    }
    // created / in_progress 回显请求(含客户的工具 schema),不扫。
    if !matches!(kind, "response.created" | "response.in_progress" | "response.queued") {
        scan_keys(kind, v);
    }
}

/// 旧协议:未处理的事件类型。
pub fn observe_event(event_type: &str, payload: &str) {
    if !KNOWN_EVENTS.contains(&event_type) && should_log(&format!("evt:{event_type}")) {
        let keys = serde_json::from_str::<Value>(payload).map(|v| key_shape(&v, 0)).unwrap_or_else(|_| "<非 JSON>".into());
        tracing::warn!(event_type, keys = %preview(&keys), "上游出现未识别的事件");
    }
}

/// 只保留字段名的结构,如 `{a,b:{c}}`(深度 ≤ 3)。
fn key_shape(v: &Value, depth: usize) -> String {
    match v {
        Value::Object(map) if depth < 3 => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, c)| match c {
                    Value::Object(_) => format!("{k}:{}", key_shape(c, depth + 1)),
                    _ => k.clone(),
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        Value::Object(_) => "{…}".into(),
        _ => String::new(),
    }
}

/// 旧协议 metadataEvent:除停止原因外的字段也看一眼。
pub fn observe_metadata(v: &Value) {
    scan_keys("metadataEvent", v);
}

/// 递归找键名含关注词的字段(深度 ≤ 6,跳过大正文)。
fn scan_keys(kind: &str, v: &Value) {
    fn walk(kind: &str, v: &Value, path: &mut Vec<String>, depth: usize) {
        if depth > 6 {
            return;
        }
        match v {
            Value::Object(map) => {
                for (k, child) in map {
                    if SKIP_KEYS.contains(&k.as_str()) {
                        continue;
                    }
                    let lower = k.to_ascii_lowercase();
                    path.push(k.clone());
                    if WATCH_KEYS.iter().any(|w| lower.contains(w)) && !child.is_null() {
                        let p = path.join(".");
                        if should_log(&format!("key:{kind}:{p}")) {
                            // 值只记前 300 字;SKIP_KEYS 已排除承载客户内容的字段。
                            tracing::warn!(kind, path = %p, value = %preview(&child.to_string()), "上游事件里出现警告类字段");
                        }
                    }
                    walk(kind, child, path, depth + 1);
                    path.pop();
                }
            }
            Value::Array(items) => {
                for item in items.iter().take(50) {
                    walk(kind, item, path, depth + 1);
                }
            }
            _ => {}
        }
    }
    walk(kind, v, &mut Vec::new(), 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 计数日志节奏() {
        let key = "test:节奏";
        let logged: Vec<u64> = (1..=1000).filter(|_| should_log(key)).map(|_| 0).collect();
        // 第 1、10、100、1000 次
        assert_eq!(logged.len(), 4);
    }

    #[test]
    fn 字段结构不带值() {
        let shape = key_shape(&serde_json::json!({"type":"x","part":{"text":"秘密内容"},"n":1}), 0);
        assert!(!shape.contains("秘密"), "{shape}");
        assert!(shape.contains("part:{text}"), "{shape}");
    }

    #[test]
    fn 扫描不崩且不吞() {
        observe_sse("response.weird_new_event", &serde_json::json!({"type":"x","account_warning":{"level":2}}));
        observe_sse("response.completed", &serde_json::json!({"response":{"status":"completed","usage":{}}}));
        observe_event("someNewEvent", "{}");
        observe_metadata(&serde_json::json!({"stopReason":"END_TURN","policyNotice":"x"}));
    }
}
