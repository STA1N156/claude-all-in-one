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

/// lite 请求顶层 `tools` 里上游接受的类型。`tool_search` 另需 `execution != "server"`。
const LITE_TOOL_TYPES: &[&str] = &["function", "custom", "tool_search"];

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
struct UserMessage<'a> {
    r#type: &'static str,
    role: &'static str,
    content: [InputText<'a>; 1],
}

#[derive(Serialize)]
struct InputText<'a> {
    r#type: &'static str,
    text: &'a str,
}

/// 整形原生请求体。解析失败或不是 object 时原样返回(交给下游按原逻辑报错)。
pub fn normalize_native_body(body: &str) -> (Cow<'_, str>, NativeBodyFixes) {
    let Ok(mut object) = RawObject::parse(body) else {
        return (Cow::Borrowed(body), NativeBodyFixes::default());
    };
    let fixes = NativeBodyFixes {
        wrapped_string_input: wrap_string_input(&mut object),
        dropped_lite_tools: drop_unsupported_lite_tools(&mut object),
    };
    if fixes.is_empty() {
        return (Cow::Borrowed(body), fixes);
    }
    (Cow::Owned(object.to_json()), fixes)
}

fn wrap_string_input(object: &mut RawObject) -> bool {
    let Some(text) = object.get_str("input") else {
        return false;
    };
    let message = [UserMessage {
        r#type: "message",
        role: "user",
        content: [InputText {
            r#type: "input_text",
            text: &text,
        }],
    }];
    object.set("input", &message).is_ok()
}

fn is_lite(object: &RawObject) -> bool {
    object
        .get("input")
        .and_then(|raw| raw_array(raw).ok())
        .is_some_and(|items| items.iter().any(|item| item_type(item).as_deref() == Some("additional_tools")))
}

fn item_type(item: &RawValue) -> Option<String> {
    let value: Value = serde_json::from_str(item.get()).ok()?;
    value["type"].as_str().map(str::to_owned)
}

fn lite_accepts(tool: &RawValue) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(tool.get()) else {
        return true;
    };
    let kind = value["type"].as_str().unwrap_or_default();
    LITE_TOOL_TYPES.contains(&kind) && !(kind == "tool_search" && value["execution"] == "server")
}

fn drop_unsupported_lite_tools(object: &mut RawObject) -> Vec<String> {
    if !is_lite(object) {
        return Vec::new();
    }
    let Some(tools) = object.get("tools").and_then(|raw| raw_array(raw).ok()) else {
        return Vec::new();
    };
    let (kept, dropped): (Vec<Box<RawValue>>, Vec<Box<RawValue>>) =
        tools.into_iter().partition(|tool| lite_accepts(tool));
    if dropped.is_empty() {
        return Vec::new();
    }
    if kept.is_empty() {
        object.remove("tools");
    } else if object.set("tools", &kept).is_err() {
        return Vec::new();
    }
    dropped
        .iter()
        .map(|tool| item_type(tool).unwrap_or_else(|| "?".to_owned()))
        .collect()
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
    fn lite_request_keeps_function_custom_and_client_tool_search() {
        let body = r#"{"input":[{"type":"additional_tools"}],"tools":[{"type":"function","name":"a"},{"type":"web_search"},{"type":"custom","name":"b"},{"type":"tool_search","execution":"client"},{"type":"tool_search","execution":"server"},{"type":"image_generation"}]}"#;
        let (out, fixes) = normalize_native_body(body);
        assert_eq!(
            fixes.dropped_lite_tools,
            vec!["web_search".to_owned(), "tool_search".to_owned(), "image_generation".to_owned()]
        );
        let kept: Vec<String> = parse(&out)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["type"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(kept, vec!["function", "custom", "tool_search"]);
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
}
