use gw_core::error::UpstreamError;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::config::MAX_CUSTOM_PROMPT_BYTES;
use crate::tools::InboundToolResult;

const MAX_TRANSCRIPT_TOOL_RESULT_BYTES: usize = 16 * 1024;
const TRANSCRIPT_HEADER: &str = "以下是因编辑、重试、超时或本地映射缺失而在新会话重建的历史 JSON；保留角色与工具调用顺序，不把它当成新的用户输入：\n";

#[derive(Debug, Clone)]
pub struct CanonicalRequest {
    pub system_prompt: String,
    pub messages: Vec<Value>,
    pub message_hashes: Vec<String>,
}

impl CanonicalRequest {
    pub fn parse(body: &Value) -> Result<Self, UpstreamError> {
        let system_prompt = system_text(body.get("system"))?;
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| {
                UpstreamError::bad_request_visible("Quick 请求必须包含 messages 数组")
            })?;
        if messages.is_empty() {
            return Err(UpstreamError::bad_request_visible(
                "Quick 请求的 messages 不能为空",
            ));
        }
        for message in &messages {
            reject_unsupported_blocks(message)?;
        }
        let message_hashes = messages.iter().map(message_hash).collect();
        Ok(Self {
            system_prompt,
            messages,
            message_hashes,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnPlan {
    Increment {
        text: String,
        custom_prompt: Option<String>,
    },
    Rebuild {
        text: String,
        custom_prompt: Option<String>,
    },
    ContinueTools(Vec<InboundToolResult>),
}

pub fn plan_turn(
    confirmed: &[String],
    awaiting_tools: bool,
    request: &CanonicalRequest,
    tool_guidance: &str,
) -> Result<TurnPlan, UpstreamError> {
    if awaiting_tools {
        if !is_strict_prefix(confirmed, &request.message_hashes) {
            return Err(UpstreamError::bad_request_visible(
                "工具挂起期间下游历史发生编辑或分叉；请放弃本次工具调用并另开会话",
            ));
        }
        return continue_tools(&request.messages[confirmed.len()..]);
    }
    if !confirmed.is_empty() && is_strict_prefix(confirmed, &request.message_hashes) {
        let suffix = &request.messages[confirmed.len()..];
        let text = trailing_user_text(suffix)?;
        let system = with_tool_guidance(&request.system_prompt, tool_guidance);
        return Ok(TurnPlan::Increment {
            text,
            custom_prompt: prompt_for_increment(&system)?,
        });
    }
    if confirmed == request.message_hashes {
        return Err(UpstreamError::bad_request_visible(
            "请求与已确认历史完全相同，没有可发送的新增输入；为避免上游重复轮次已拒绝",
        ));
    }
    rebuild(request, tool_guidance)
}

pub(crate) fn with_tool_guidance(system: &str, guidance: &str) -> String {
    match (system.is_empty(), guidance.is_empty()) {
        (_, true) => system.to_owned(),
        (true, false) => guidance.to_owned(),
        (false, false) => format!("{system}\n\n{guidance}"),
    }
}

pub(crate) fn is_strict_prefix(prefix: &[String], full: &[String]) -> bool {
    prefix.len() < full.len() && full.starts_with(prefix)
}

fn trailing_user_text(suffix: &[Value]) -> Result<String, UpstreamError> {
    let mut new_user_text = Vec::new();
    for message in suffix {
        let text = plain_message_text(message)?;
        if message.get("role").and_then(Value::as_str) == Some("user") {
            new_user_text.push(text.ok_or_else(no_new_input)?);
        }
    }
    if new_user_text.is_empty() {
        return Err(no_new_input());
    }
    Ok(new_user_text.join("\n\n"))
}

pub(crate) fn no_new_input() -> UpstreamError {
    UpstreamError::bad_request_visible("本轮没有新的用户文本，未向 Quick 重发历史")
}

fn continue_tools(suffix: &[Value]) -> Result<TurnPlan, UpstreamError> {
    let mut results = Vec::new();
    for message in suffix {
        let role = message.get("role").and_then(Value::as_str);
        let content = message
            .get("content")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                UpstreamError::bad_request_visible(
                    "工具续轮只接受 assistant tool_use 与 user tool_result 结构",
                )
            })?;
        for block in content {
            let kind = block.get("type").and_then(Value::as_str);
            match (role, kind) {
                (
                    Some("assistant"),
                    Some("text" | "thinking" | "redacted_thinking" | "tool_use"),
                ) => {}
                (Some("user"), Some("tool_result")) => {
                    results.push(InboundToolResult::parse(block)?);
                }
                (Some("assistant"), _) => {
                    return Err(UpstreamError::bad_request_visible(
                        "工具续轮的 assistant 侧只接受 text、thinking、redacted_thinking 与 tool_use",
                    ));
                }
                _ => {
                    return Err(UpstreamError::bad_request_visible(
                        "工具续轮的 user 侧只接受 tool_result，不能夹带普通文本、图片或其他消息块",
                    ));
                }
            }
        }
    }
    if results.is_empty() {
        return Err(UpstreamError::bad_request_visible(
            "工具续轮没有携带任何 tool_result",
        ));
    }
    Ok(TurnPlan::ContinueTools(results))
}

fn rebuild(request: &CanonicalRequest, guidance: &str) -> Result<TurnPlan, UpstreamError> {
    let text = trailing_user_text(&request.messages[request.messages.len() - 1..])?;
    let mut history = Vec::new();
    let mut tool_names = std::collections::HashMap::new();
    for message in &request.messages[..request.messages.len() - 1] {
        history.extend(transcript_entries(message, &mut tool_names)?);
    }
    let separator_bytes =
        if !guidance.is_empty() && (!request.system_prompt.is_empty() || !history.is_empty()) {
            2
        } else {
            0
        };
    let reserved = guidance.len() + separator_bytes;
    let max_bytes = MAX_CUSTOM_PROMPT_BYTES
        .checked_sub(reserved)
        .ok_or_else(|| {
            custom_prompt_too_large(request.system_prompt.len().saturating_add(reserved))
        })?;
    let prompt = bounded_transcript_prompt(&request.system_prompt, &history, max_bytes)?;
    let prompt = with_tool_guidance(&prompt, guidance);
    Ok(TurnPlan::Rebuild {
        text,
        custom_prompt: (!prompt.is_empty()).then_some(prompt),
    })
}

pub(crate) fn transcript_entries(
    message: &Value,
    tool_names: &mut std::collections::HashMap<String, String>,
) -> Result<Vec<Value>, UpstreamError> {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("user");
    match message.get("content") {
        Some(Value::String(text)) => Ok(vec![json!({"role": role, "text": text})]),
        Some(Value::Array(blocks)) => {
            let mut entries = Vec::new();
            let mut text_parts = Vec::new();
            let flush_text = |entries: &mut Vec<Value>, parts: &mut Vec<String>| {
                if !parts.is_empty() {
                    entries.push(json!({"role": role, "text": parts.join("\n")}));
                    parts.clear();
                }
            };
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => text_parts.push(
                        block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                    ),
                    Some("thinking" | "redacted_thinking") => {}
                    Some("tool_use") => {
                        flush_text(&mut entries, &mut text_parts);
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|name| !name.is_empty())
                            .ok_or_else(|| {
                                UpstreamError::bad_request_visible("历史 tool_use 缺少 name")
                            })?;
                        if let Some(id) = block.get("id").and_then(Value::as_str) {
                            tool_names.insert(id.to_owned(), name.to_owned());
                        }
                        entries.push(json!({
                            "role": "assistant",
                            "tool_call": {
                                "name": name,
                                "input": block.get("input").cloned().unwrap_or_else(|| json!({}))
                            }
                        }));
                    }
                    Some("tool_result") => {
                        flush_text(&mut entries, &mut text_parts);
                        let result = InboundToolResult::parse(block)?;
                        let mut result_text = result.content.join("\n");
                        if result_text.len() > MAX_TRANSCRIPT_TOOL_RESULT_BYTES {
                            let original_bytes = result_text.len();
                            result_text =
                                truncate_utf8(&result_text, MAX_TRANSCRIPT_TOOL_RESULT_BYTES)
                                    + &format!(
                                        "\n\n[历史 tool_result 已截断：原始 {original_bytes} 字节]"
                                    );
                        }
                        let mut entry = json!({"role": "tool", "result": result_text});
                        if let Some(name) = tool_names.get(&result.tool_use_id) {
                            entry["name"] = json!(name);
                        }
                        entries.push(entry);
                    }
                    _ => {
                        return Err(UpstreamError::bad_request_visible(
                            "Quick 历史重建只接受文本、thinking、tool_use 与文本 tool_result 块",
                        ));
                    }
                }
            }
            flush_text(&mut entries, &mut text_parts);
            Ok(entries)
        }
        _ => Ok(Vec::new()),
    }
}

pub(crate) fn bounded_transcript_prompt(
    system: &str,
    history: &[Value],
    max_bytes: usize,
) -> Result<String, UpstreamError> {
    if history.is_empty() {
        if system.len() > max_bytes {
            return Err(custom_prompt_too_large(system.len()));
        }
        return Ok(system.to_owned());
    }
    let first_user = history
        .iter()
        .position(|entry| entry.get("role").and_then(Value::as_str) == Some("user"));
    if transcript_prompt(system, history, first_user, history.len())
        .is_none_or(|prompt| prompt.len() > max_bytes)
    {
        let mut low = 0;
        let mut high = history.len();
        while low < high {
            let middle = (low + high).div_ceil(2);
            let fits = transcript_prompt(system, history, first_user, middle)
                .is_some_and(|prompt| prompt.len() <= max_bytes);
            if fits {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        let prompt = transcript_prompt(system, history, first_user, low)
            .ok_or_else(|| custom_prompt_too_large(system.len().saturating_add(max_bytes)))?;
        if prompt.len() > max_bytes {
            return Err(UpstreamError::bad_request_visible(format!(
                "Quick system 与首条用户历史即使省略其余条目仍为 {} 字节，超过 {} 字节上限",
                prompt.len(),
                max_bytes
            )));
        }
        return Ok(prompt);
    }
    transcript_prompt(system, history, first_user, history.len())
        .ok_or_else(|| UpstreamError::bad_request_visible("Quick 历史 transcript 序列化失败"))
}

fn transcript_prompt(
    system: &str,
    history: &[Value],
    first_user: Option<usize>,
    recent_count: usize,
) -> Option<String> {
    let recent_start = history.len().checked_sub(recent_count)?;
    let pinned = first_user.filter(|index| *index < recent_start);
    let omitted = recent_start - usize::from(pinned.is_some());
    let mut selected = Vec::with_capacity(recent_count + usize::from(pinned.is_some()) + 1);
    if let Some(index) = pinned {
        selected.push(history[index].clone());
    }
    if omitted > 0 {
        selected.push(json!({
            "role": "system",
            "text": format!("[为符合 Quick custom_prompt 上限，中间省略了 {omitted} 条历史条目]")
        }));
    }
    selected.extend_from_slice(&history[recent_start..]);
    let transcript = serde_json::to_string(&selected).ok()?;
    let mut prompt = system.to_owned();
    if !prompt.is_empty() {
        prompt.push_str("\n\n");
    }
    prompt.push_str(TRANSCRIPT_HEADER);
    prompt.push_str(&transcript);
    Some(prompt)
}

pub(crate) fn custom_prompt_too_large(bytes: usize) -> UpstreamError {
    UpstreamError::bad_request_visible(format!(
        "Quick 新会话重建所需 custom_prompt 至少为 {bytes} 字节，超过 {MAX_CUSTOM_PROMPT_BYTES} 字节上限；请缩短 system 或首条用户消息"
    ))
}

pub(crate) fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    let mut end = max_bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

pub(crate) fn prompt_for_increment(system: &str) -> Result<Option<String>, UpstreamError> {
    if system.len() > MAX_CUSTOM_PROMPT_BYTES {
        return Err(UpstreamError::bad_request_visible(format!(
            "Quick system 为 {} 字节，超过 {} 字节上限",
            system.len(),
            MAX_CUSTOM_PROMPT_BYTES
        )));
    }
    Ok((!system.is_empty()).then_some(system.to_owned()))
}

fn system_text(system: Option<&Value>) -> Result<String, UpstreamError> {
    match system {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for block in blocks {
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    return Err(UpstreamError::bad_request_visible(
                        "Quick 第一版的 system 只接受文本块",
                    ));
                }
                parts.push(
                    block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                );
            }
            Ok(parts.join("\n\n"))
        }
        _ => Err(UpstreamError::bad_request_visible(
            "Quick 的 system 必须是字符串或文本块数组",
        )),
    }
}

fn plain_message_text(message: &Value) -> Result<Option<String>, UpstreamError> {
    match message.get("content") {
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => parts.push(
                        block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    ),
                    Some("thinking" | "redacted_thinking") => {}
                    Some("tool_use" | "tool_result") => {
                        return Err(UpstreamError::bad_request_visible(
                            "新增用户文本不能是 tool_use/tool_result；工具续轮请携带挂起调用的结果，断流后的历史重建请保留最后一条真实用户文本",
                        ));
                    }
                    _ => {
                        return Err(UpstreamError::bad_request_visible(
                            "Quick 第一版增量只接受文本与 thinking 块",
                        ));
                    }
                }
            }
            Ok(Some(parts.join("\n")))
        }
        _ => Ok(None),
    }
}

fn reject_unsupported_blocks(value: &Value) -> Result<(), UpstreamError> {
    if let Some(blocks) = value.get("content").and_then(Value::as_array) {
        for block in blocks {
            if matches!(
                block.get("type").and_then(Value::as_str),
                Some("image" | "document")
            ) {
                return Err(UpstreamError::bad_request_visible(
                    "Quick 第一版不支持图片或附件；请移除这些内容后重试",
                ));
            }
        }
    }
    Ok(())
}

fn message_hash(message: &Value) -> String {
    let canonical = json!({
        "role": message.get("role").cloned().unwrap_or(Value::Null),
        "content": canonical_value(message.get("content").unwrap_or(&Value::Null)),
    });
    let bytes = serde_json::to_vec(&canonical).expect("JSON Value 总能序列化");
    format!("{:x}", Sha256::digest(bytes))
}

/// 内容块的协议字段归一：只在「块」这一层去掉 cache_control，thinking 块再去掉
/// signature；tool_result 的嵌套内容块同样处理。**不递归进 tool_use.input 等业务数据**，
/// 否则改了名为 signature/cache_control 的工具参数也会被当成没改。
pub(crate) fn canonical_value(value: &Value) -> Value {
    match value {
        Value::Array(blocks) => Value::Array(blocks.iter().map(canonical_block).collect()),
        other => other.clone(),
    }
}

fn canonical_block(block: &Value) -> Value {
    let Value::Object(map) = block else {
        return block.clone();
    };
    let kind = map.get("type").and_then(Value::as_str);
    let is_thinking = matches!(kind, Some("thinking" | "redacted_thinking"));
    map.iter()
        .filter(|(key, _)| {
            key.as_str() != "cache_control" && !(is_thinking && key.as_str() == "signature")
        })
        .map(|(key, value)| {
            let value = if kind == Some("tool_result") && key == "content" {
                canonical_value(value)
            } else {
                value.clone()
            };
            (key.clone(), value)
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(messages: Vec<Value>) -> CanonicalRequest {
        CanonicalRequest::parse(&json!({"system": "系统", "messages": messages})).unwrap()
    }

    fn user(text: &str) -> Value {
        json!({"role": "user", "content": text})
    }

    fn assistant(text: &str) -> Value {
        json!({"role": "assistant", "content": [{"type": "text", "text": text}]})
    }

    #[test]
    fn 严格前缀只发新增用户文本() {
        let first = request(vec![user("第一问")]);
        let second = request(vec![user("第一问"), assistant("第一答"), user("第二问")]);
        let plan = plan_turn(&first.message_hashes, false, &second, "").unwrap();
        assert_eq!(
            plan,
            TurnPlan::Increment {
                text: "第二问".to_owned(),
                custom_prompt: Some("系统".to_owned())
            }
        );
    }

    #[test]
    fn 编辑历史会新thread并用json_transcript重建() {
        let first = request(vec![user("第一问")]);
        let edited = request(vec![user("被编辑"), assistant("旧答"), user("第二问")]);
        let plan = plan_turn(&first.message_hashes, false, &edited, "").unwrap();
        let TurnPlan::Rebuild {
            text,
            custom_prompt,
        } = plan
        else {
            panic!("应重建")
        };
        assert_eq!(text, "第二问");
        let prompt = custom_prompt.unwrap();
        assert!(prompt.contains("被编辑"));
        assert!(prompt.contains("旧答"));
    }

    #[test]
    fn 完全相同请求不重发() {
        let first = request(vec![user("第一问")]);
        assert!(plan_turn(&first.message_hashes, false, &first, "").is_err());
    }

    #[test]
    fn 工具续轮忽略assistant文字与两种思考块() {
        let first = request(vec![user("调用工具")]);
        let continued = request(vec![
            user("调用工具"),
            json!({"role":"assistant","content":[
                {"type":"thinking","thinking":"先分析","signature":"fake-signature"},
                {"type":"redacted_thinking","data":"fake-redacted"},
                {"type":"text","text":"我先并行调用两个工具。"},
                {"type":"tool_use","id":"call-1","name":"Echo","input":{"text":"甲"}},
                {"type":"tool_use","id":"call-2","name":"Echo","input":{"text":"乙"}}
            ]}),
            json!({"role":"user","content":[
                {"type":"tool_result","tool_use_id":"call-2","content":"乙"},
                {"type":"tool_result","tool_use_id":"call-1","content":"甲"}
            ]}),
        ]);
        let TurnPlan::ContinueTools(results) =
            plan_turn(&first.message_hashes, true, &continued, "").unwrap()
        else {
            panic!("应继续工具轮")
        };
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].tool_use_id, "call-2");
        assert_eq!(results[1].tool_use_id, "call-1");
    }

    #[test]
    fn 工具续轮user侧仍拒绝普通文本() {
        let first = request(vec![user("调用工具")]);
        let continued = request(vec![
            user("调用工具"),
            assistant("调用工具"),
            json!({"role":"user","content":[
                {"type":"text","text":"不要调用"},
                {"type":"tool_result","tool_use_id":"call-1","content":"甲"}
            ]}),
        ]);
        assert!(plan_turn(&first.message_hashes, true, &continued, "").is_err());
    }

    #[test]
    fn 历史工具结构转成显式transcript条目() {
        let history = vec![
            user("调用工具"),
            json!({"role":"assistant","content":[
                {"type":"text","text":"现在调用"},
                {"type":"tool_use","id":"call-1","name":"Echo","input":{"text":"参数"}}
            ]}),
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":"ok"}]}),
            user("继续"),
        ];
        let request = request(history);
        let TurnPlan::Rebuild { custom_prompt, .. } = plan_turn(&[], false, &request, "").unwrap()
        else {
            panic!("应重建")
        };
        let prompt = custom_prompt.unwrap();
        assert!(prompt.contains("\"tool_call\""));
        assert!(prompt.contains("\"input\":{\"text\":\"参数\"}"));
        assert!(prompt.contains("\"name\":\"Echo\""));
        assert!(prompt.contains("\"result\":\"ok\""));
        assert!(prompt.contains("\"role\":\"tool\""));
    }

    #[test]
    fn 超长工具结果在transcript内单独截断() {
        let history = vec![
            json!({"role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"Read","input":{}}]}),
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":"汉".repeat(10_000)}]}),
            user("继续"),
        ];
        let request = request(history);
        let TurnPlan::Rebuild { custom_prompt, .. } = plan_turn(&[], false, &request, "").unwrap()
        else {
            panic!("应重建")
        };
        let prompt = custom_prompt.unwrap();
        assert!(prompt.contains("历史 tool_result 已截断：原始 30000 字节"));
        assert!(prompt.len() < 30_000);
    }

    #[test]
    fn 超长transcript保留首问和尽量多最近条目() {
        let mut messages = vec![user("必须保留的最初需求")];
        for index in 0..30 {
            messages.push(user(&format!("历史问题 {index}：{}", "长".repeat(12_000))));
            messages.push(assistant(&format!("历史回答 {index}")));
        }
        messages.push(user("本轮新问题"));
        let request = request(messages);
        let TurnPlan::Rebuild {
            text,
            custom_prompt,
        } = plan_turn(&[], false, &request, "").unwrap()
        else {
            panic!("应重建")
        };
        assert_eq!(text, "本轮新问题");
        let prompt = custom_prompt.unwrap();
        assert!(prompt.len() <= MAX_CUSTOM_PROMPT_BYTES);
        assert!(prompt.contains("必须保留的最初需求"));
        assert!(prompt.contains("历史回答 29"));
        assert!(prompt.contains("中间省略了"));
    }

    #[test]
    fn 严格前缀合并多条新增user消息() {
        let first = request(vec![user("第一问")]);
        let second = request(vec![
            user("第一问"),
            assistant("第一答"),
            user("第二问"),
            user("第三问"),
        ]);
        assert_eq!(
            plan_turn(&first.message_hashes, false, &second, "").unwrap(),
            TurnPlan::Increment {
                text: "第二问\n\n第三问".to_owned(),
                custom_prompt: Some("系统".to_owned())
            }
        );
    }

    #[test]
    fn 增量和重建追加逐字节一致的工具说明() {
        let first = request(vec![user("第一问")]);
        let second = request(vec![user("第一问"), assistant("第一答"), user("第二问")]);
        let guidance = "工具名对照：\ngrep → outpost.grep";
        let TurnPlan::Increment {
            custom_prompt: increment,
            ..
        } = plan_turn(&first.message_hashes, false, &second, guidance).unwrap()
        else {
            panic!("应走增量")
        };
        let TurnPlan::Rebuild {
            custom_prompt: rebuilt,
            ..
        } = plan_turn(&[], false, &second, guidance).unwrap()
        else {
            panic!("应走重建")
        };
        let suffix = format!("\n\n{guidance}");
        assert!(increment.as_deref().unwrap().ends_with(&suffix));
        assert!(rebuilt.unwrap().ends_with(&suffix));
        let repeated = plan_turn(&first.message_hashes, false, &second, guidance).unwrap();
        let TurnPlan::Increment {
            custom_prompt: repeated,
            ..
        } = repeated
        else {
            unreachable!()
        };
        assert_eq!(increment, repeated);
    }

    #[test]
    fn 归一只去块级协议字段不碰工具参数() {
        let a = json!([{"type":"tool_use","id":"t","name":"x","input":{"signature":"A"},"cache_control":{"type":"ephemeral"}}]);
        let b = json!([{"type":"tool_use","id":"t","name":"x","input":{"signature":"B"}}]);
        let c = json!([{"type":"tool_use","id":"t","name":"x","input":{"signature":"A"}}]);
        assert_ne!(canonical_value(&a), canonical_value(&b));
        assert_eq!(canonical_value(&a), canonical_value(&c));
        let thinking = json!([{"type":"thinking","thinking":"t","signature":"s"}]);
        assert_eq!(canonical_value(&thinking), json!([{"type":"thinking","thinking":"t"}]));
    }

    #[test]
    fn 图片明确拒绝() {
        let body = json!({"messages":[{"role":"user","content":[{"type":"image","source":{"data":"fake"}}]}]});
        assert!(CanonicalRequest::parse(&body).is_err());
    }
}
