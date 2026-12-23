//! 原生 `/v1/responses` 请求体的上游兼容整形。
//!
//! 真 Codex 发来的请求一个字节都不动;只有已知会被上游拒掉、或被上游静默误读的两种形态才改写:
//!
//! 1. **`input` 是字符串**。OpenAI 公共 API 允许,等价于一条 user 消息;ChatGPT 后端却不认:
//!    首轮全量时上游**静默丢掉**这段文字,只按 `instructions` 作答(线上 2026-11-19 实测这类请求
//!    `input_tokens` 恒为 279,与输入长短无关,回答是错的却报 200);同会话第二条走增量判定时
//!    又直接 400 `Input must be a list`。包成一条 user 消息,两种问题一起消失。
//! 2. **lite 请求顶层 `tools` 带了 lite 不支持的类型**(如 `web_search`)。lite = input 里有
//!    `additional_tools`,网关会给它打 lite 标记;上游对 lite 只收 function / custom /
//!    客户端执行的 tool_search,其余一律 400 `only supports function tools, custom tools, and
//!    client-executed tool search`。真 Codex 0.170 的 lite 请求顶层本来就没有 `tools`,
//!    所以去掉不支持的那几个;去完为空就连键一起删,与真 Codex 一致。
//!
//! 只在确有改动时重新渲染,而且只换被改的那个键的原文,其余键序和字节不动
//! (见 [`crate::raw_json`];用 `serde_json::Value` 重新序列化会把所有对象排成字母序)。

use std::borrow::Cow;

use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::Value;

use crate::raw_json::{raw_array, RawObject};

/// 本次整形做了哪些改动,供调用方记日志。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NativeBodyFixes {
    /// 字符串 `input` 已包成一条 user 消息。
    pub wrapped_string_input: bool,
    /// lite 请求里被去掉的顶层工具类型(按出现顺序)。
    pub dropped_lite_tools: Vec<String>,
}

impl NativeBodyFixes {
    pub fn is_empty(&self) -> bool {
        !self.wrapped_string_input && self.dropped_lite_tools.is_empty()
    }
}

/// 字段顺序同真 Codex 的 `ResponseItem::Message` / `ContentItem::InputText`。
#[derive(Serialize)]
struct UserMessage {
    r#type: &'static str,
    role: &'static str,
    content: [InputText; 1],
}

#[derive(Serialize)]
struct InputText {
    r#type: &'static str,
    text: String,
}

/// lite 请求工具严格正向白名单校验（fail-closed：解析失败或非白名单类型一律拒绝）。
/// 对齐官方 `0.178.0` `tools/src/tool_spec.rs:94-139` + `core/src/tools/spec_plan.rs:938-940`：
/// 保留 `function` / `custom` / `namespace` / `tool_search`（随后由 `translator.rs` 统一打包进 `input[0]` `additional_tools`），
/// 仅剥离 Responses Lite 不支持的托管工具（如 `web_search` / `web_search_preview` / `image_generation` 等）。
fn lite_accepts(tool: &RawValue) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(tool.get()) else {
        return false;
    };
    match value.get("type").and_then(Value::as_str) {
        Some("function" | "custom" | "namespace") => true,
        // 对齐官方 `0.178.0` `tools/src/tool_spec.rs:115-118` + `spec_plan.rs:937-940`：
        // Responses Lite 仅剥离 hosted web_search，保留 tool_search（含 client/server）。
        Some("tool_search") => matches!(
            value.get("execution").and_then(Value::as_str),
            None | Some("client" | "server")
        ),
        _ => false,
    }
}

/// 整形原生请求体：按白名单条件重建新对象，零原地 `.remove()` 黑名单删改。
pub fn normalize_native_body(body: &str) -> (Cow<'_, str>, NativeBodyFixes) {
    let Ok(input_obj) = RawObject::parse(body) else {
        return (Cow::Borrowed(body), NativeBodyFixes::default());
    };
    let wrapped_input = input_obj.get_str("input").map(|text| {
        [UserMessage {
            r#type: "message",
            role: "user",
            content: [InputText {
                r#type: "input_text",
                text,
            }],
        }]
    });
    let (filtered_tools, dropped_lite_tools) = filter_lite_tools(&input_obj);
    let fixes = NativeBodyFixes {
        wrapped_string_input: wrapped_input.is_some(),
        dropped_lite_tools,
    };
    if fixes.is_empty() {
        return (Cow::Borrowed(body), fixes);
    }
    let mut rebuilt = RawObject::new();
    for (key, raw_val) in input_obj.iter() {
        match key {
            "input" => {
                if let Some(ref messages) = wrapped_input {
                    if rebuilt.set("input", messages).is_err() {
                        return (Cow::Borrowed(body), NativeBodyFixes::default());
                    }
                } else {
                    rebuilt.set_raw("input", raw_val.to_owned());
                }
            }
            "tools" => {
                if let Some(ref kept) = filtered_tools {
                    if !kept.is_empty() && rebuilt.set("tools", kept).is_err() {
                        return (Cow::Borrowed(body), NativeBodyFixes::default());
                    }
                } else {
                    rebuilt.set_raw("tools", raw_val.to_owned());
                }
            }
            other => rebuilt.set_raw(other, raw_val.to_owned()),
        }
    }
    (Cow::Owned(rebuilt.to_json()), fixes)
}

fn filter_lite_tools(object: &RawObject) -> (Option<Vec<Box<RawValue>>>, Vec<String>) {
    if !is_lite(object) {
        return (None, Vec::new());
    }
    let Some(tools) = object.get("tools").and_then(|raw| raw_array(raw).ok()) else {
        return (None, Vec::new());
    };
    let (kept, dropped): (Vec<Box<RawValue>>, Vec<Box<RawValue>>) =
        tools.into_iter().partition(|tool| lite_accepts(tool));
    if dropped.is_empty() {
        return (None, Vec::new());
    }
    let dropped_names = dropped
        .iter()
        .map(|tool| item_type(tool).unwrap_or_else(|| "?".to_owned()))
        .collect();
    (Some(kept), dropped_names)
}

fn is_lite(object: &RawObject) -> bool {
    let model = object.get_str("model");
    if model
        .as_deref()
        .is_some_and(crate::translator::model_uses_responses_lite)
    {
        return true;
    }
    if model
        .as_deref()
        .is_some_and(crate::translator::model_is_known_non_lite)
    {
        return false;
    }
    if object
        .get("client_metadata")
        .and_then(|raw| RawObject::parse(raw.get()).ok())
        .and_then(|cm| cm.get_str("ws_request_header_x_openai_internal_codex_responses_lite"))
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
    {
        return true;
    }
    if crate::translator::is_guardian_classifier_raw(object) {
        return true;
    }
    object
        .get("input")
        .and_then(|raw| raw_array(raw).ok())
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item_type(item).as_deref() == Some("additional_tools"))
        })
}

fn item_type(item: &RawValue) -> Option<String> {
    let value: Value = serde_json::from_str(item.get()).ok()?;
    value["type"].as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(body: &str) -> Value {
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn real_codex_request_passes_through_byte_for_byte() {
        // 键序故意不按字母,验证没被重新序列化。
        let body = r#"{"type":"response.create","model":"gpt-6.2-sol","input":[{"type":"additional_tools","role":"developer","tools":[]},{"type":"message","role":"user","content":[]}],"store":false}"#;
        let (out, fixes) = normalize_native_body(body);
        assert!(fixes.is_empty());
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(out, body);
    }

    #[test]
    fn string_input_becomes_single_user_message() {
        let body = r#"{"model":"gpt-6.1-sol","input":"给这段对话起个标题","instructions":"x","text":{}}"#;
        let (out, fixes) = normalize_native_body(body);
        assert!(fixes.wrapped_string_input);
        let value = parse(&out);
        assert_eq!(
            value["input"],
            json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "给这段对话起个标题"}]}])
        );
        assert_eq!(value["instructions"], "x");
        // 只换 input 的原文,其余键序不动;包出来的消息字段顺序同真 Codex。
        assert!(out.starts_with(r#"{"model":"gpt-6.1-sol","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"#), "{out}");
        assert!(out.ends_with(r#""instructions":"x","text":{}}"#), "{out}");
    }

    #[test]
    fn lite_request_drops_web_search_and_empty_tools_key() {
        let body = r#"{"model":"gpt-6.1-sol","input":[{"type":"additional_tools","role":"developer","tools":[]}],"tools":[{"type":"web_search","external_web_access":false}],"tool_choice":"auto"}"#;
        let (out, fixes) = normalize_native_body(body);
        assert_eq!(fixes.dropped_lite_tools, vec!["web_search".to_owned()]);
        let value = parse(&out);
        assert!(value.get("tools").is_none(), "去空后应与真 Codex lite 一致:没有顶层 tools");
        assert_eq!(value["tool_choice"], "auto");
    }

    #[test]
    fn lite_request_keeps_function_custom_namespace_and_tool_search() {
        let body = r#"{"input":[{"type":"additional_tools"}],"tools":[{"type":"function","name":"a"},{"type":"web_search"},{"type":"custom","name":"b"},{"type":"namespace","name":"mcp__browser","tools":[]},{"type":"tool_search","execution":"client"},{"type":"tool_search","execution":"server"},{"type":"image_generation"}]}"#;
        let (out, fixes) = normalize_native_body(body);
        assert_eq!(
            fixes.dropped_lite_tools,
            vec!["web_search".to_owned(), "image_generation".to_owned()]
        );
        let kept: Vec<String> = parse(&out)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["type"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            kept,
            vec!["function", "custom", "namespace", "tool_search", "tool_search"]
        );
    }

    #[test]
    fn non_lite_request_keeps_web_search() {
        // gpt-5.5 这类非 lite 模型,真 Codex 本来就带 web_search,不能动。
        let body = r#"{"input":[{"type":"message","role":"user","content":[]}],"tools":[{"type":"web_search"}]}"#;
        let (out, fixes) = normalize_native_body(body);
        assert!(fixes.is_empty());
        assert_eq!(out, body);
    }

    #[test]
    fn unparseable_body_is_left_for_downstream() {
        let (out, fixes) = normalize_native_body("not json");
        assert!(fixes.is_empty());
        assert_eq!(out, "not json");
    }

    #[test]
    fn lite_tool_whitelist_is_fail_closed_on_malformed_or_unknown_tools() {
        let body = r#"{"model":"gpt-6.3-astra","input":[{"type":"message","role":"user","content":[]}],"tools":["not_an_object",{"type":"function","name":"ok"},{"type":"tool_search","execution":"unknown"}]}"#;
        let (out, fixes) = normalize_native_body(body);
        assert_eq!(fixes.dropped_lite_tools, vec!["?".to_owned(), "tool_search".to_owned()]);
        let parsed = parse(&out);
        let tools = parsed["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "ok");
    }

    #[test]
    fn round4_ws_lite_header_signal_triggers_lite_tool_filtering_on_unknown_model() {
        let body = r#"{"model":"gpt-99-unknown","input":[{"type":"message","role":"user","content":[]}],"tools":[{"type":"web_search"},{"type":"function","name":"ok"}],"client_metadata":{"ws_request_header_x_openai_internal_codex_responses_lite":"true"}}"#;
        let (out, fixes) = normalize_native_body(body);
        assert_eq!(fixes.dropped_lite_tools, vec!["web_search".to_owned()]);
        let parsed = parse(&out);
        let tools = parsed["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "ok");
    }

    #[test]
    fn round5_guardian_classifier_signal_triggers_lite_tool_filtering_on_unknown_model() {
        let body = r#"{"model":"gpt-99-unknown","prompt_cache_key":"guardian-v2:019a0000-0000-7000-8000-000000009301","input":[{"type":"message","role":"user","content":[]}],"tools":[{"type":"web_search"},{"type":"function","name":"ok"}]}"#;
        let (out, fixes) = normalize_native_body(body);
        assert_eq!(fixes.dropped_lite_tools, vec!["web_search".to_owned()]);
        let parsed = parse(&out);
        let tools = parsed["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "ok");
    }
}
