//! 纯文本工具模式下的轮次规划。
//!
//! 与 MCP 模式的区别：工具结果不再走 `tool_result` 帧，而是渲染成下一条 user_message
//! 的正文；所以「工具续轮」和「普通追问」都是同一种增量——把已确认前缀之后的 user 侧
//! 内容（文字 + 工具结果）拼成一条文本发上去，assistant 侧（就是 Quick 自己上一轮的
//! 输出，已在服务端历史里）跳过。

use std::collections::HashMap;

use gw_core::error::UpstreamError;
use serde_json::Value;

use crate::config::MAX_CUSTOM_PROMPT_BYTES;
use crate::frame_fit::{
    history_spill_note, message_spill_note, transcript_markdown, wire_len, SpillFile,
    FRAME_TEXT_BUDGET, MIN_TEXT_BUDGET,
};
use crate::session_map::{
    bounded_transcript_prompt, custom_prompt_too_large, is_strict_prefix, no_new_input,
    prompt_for_increment, transcript_entries, truncate_utf8, with_tool_guidance, CanonicalRequest,
};
use crate::text_tools::{
    render_results, render_results_capped, tool_result_text, TextToolResult, MAX_TOTAL_RESULT_BYTES,
    MAX_USER_TEXT_BYTES,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextTurn {
    pub text: String,
    pub custom_prompt: Option<String>,
    /// true = 需要新 thread（首轮/历史被编辑/上一轮输出对不上/重试），历史放进 custom_prompt。
    pub rebuild: bool,
    /// 为什么这样规划（只进日志）。
    pub reason: &'static str,
    /// 从这条（整理后）消息起的媒体挂到本轮：增量 = 新消息；重建 = 全部（新 thread 看不到旧附件）。
    pub media_from: usize,
    /// 超出单条 64KB 上限、改成文本附件随本轮上传的内容(见 `frame_fit`)。
    pub spills: Vec<SpillFile>,
}

/// 网关上一轮实际下发给客户端的 assistant 内容：正文 + tool_use id 序列。
///
/// 下一轮客户端回显的 assistant 必须与之一致，才能确认「这个上游 thread 就是这段
/// 对话」：同一客户端两个首问相同的会话、或客户端改了工具调用，都会在这里对不上，
/// 转为新 thread 重建，而不是把结果续到别人的 thread 上。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmittedTurn {
    pub text: String,
    /// 实际下发的工具调用：(id, name, input)。比对时只看 id + name：id 是网关生成的随机
    /// 值，足以认定「这是我们那一轮」；**参数不比**——真实客户端会改写回显的参数
    /// （实测 Claude Code 把 `cd <cwd> && cmd` 存成 `cmd`），比参数会让每轮都重建。
    pub tool_calls: Vec<(String, String, Value)>,
}

impl EmittedTurn {
    pub fn matches(&self, message: &Value) -> bool {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            return false;
        }
        let (text, calls) = match message.get("content") {
            Some(Value::String(text)) => (text.clone(), Vec::new()),
            Some(Value::Array(blocks)) => {
                let mut text = String::new();
                let mut calls = Vec::new();
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => text.push_str(
                            block.get("text").and_then(Value::as_str).unwrap_or_default(),
                        ),
                        Some("tool_use") => calls.push((
                            block.get("id").and_then(Value::as_str).unwrap_or_default().to_owned(),
                            block.get("name").and_then(Value::as_str).unwrap_or_default().to_owned(),
                            block.get("input").cloned().unwrap_or_else(|| serde_json::json!({})),
                        )),
                        _ => {}
                    }
                }
                (text, calls)
            }
            _ => return false,
        };
        let same_calls = calls.len() == self.tool_calls.len()
            && calls
                .iter()
                .zip(&self.tool_calls)
                .all(|(echo, sent)| echo.0 == sent.0 && echo.1 == sent.1);
        same_calls && text.trim() == self.text.trim()
    }
}

pub fn plan_text_turn(
    confirmed: &[String],
    emitted: Option<&EmittedTurn>,
    request: &CanonicalRequest,
    tool_prompt: &str,
) -> Result<TextTurn, UpstreamError> {
    let names = tool_names(&request.messages);
    let reason = if confirmed.is_empty() {
        "new_session"
    } else if is_strict_prefix(confirmed, &request.message_hashes) {
        let suffix = &request.messages[confirmed.len()..];
        let echoed = match (emitted, suffix.first()) {
            (Some(emitted), Some(first)) => emitted.matches(first),
            _ => false,
        };
        if echoed {
            let system = with_tool_guidance(&request.system_prompt, tool_prompt);
            let custom_prompt = prompt_for_increment(&system)?;
            let budget = text_budget(custom_prompt.as_deref().map_or(0, wire_len))?;
            let (text, spill) = render_user_side(&suffix[1..], &names, budget)?;
            return Ok(TextTurn {
                text,
                custom_prompt,
                rebuild: false,
                reason: "increment",
                media_from: confirmed.len() + 1,
                spills: spill.into_iter().collect(),
            });
        }
        "assistant_mismatch"
    } else if confirmed == request.message_hashes.as_slice() {
        // 成功后的原样重试（下游丢了响应）或另一个首问相同的新会话：都开新 thread 重答。
        "identical_request"
    } else {
        "history_edited"
    };
    rebuild(request, tool_prompt, &names, reason)
}

/// 新 thread：末尾连续的 user 消息作为本轮输入，之前的全部进 transcript。
fn rebuild(
    request: &CanonicalRequest,
    tool_prompt: &str,
    names: &HashMap<String, String>,
    reason: &'static str,
) -> Result<TextTurn, UpstreamError> {
    let messages = &request.messages;
    let split = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) != Some("user"))
        .map(|index| index + 1)
        .unwrap_or(0);
    if split == messages.len() {
        return Err(no_new_input());
    }
    let mut history = Vec::new();
    let mut transcript_names = HashMap::new();
    for message in &messages[..split] {
        history.extend(transcript_entries(message, &mut transcript_names)?);
    }
    let separator = if !tool_prompt.is_empty() && (!request.system_prompt.is_empty() || !history.is_empty()) {
        2
    } else {
        0
    };
    let reserved = tool_prompt.len() + separator;
    let max_bytes = MAX_CUSTOM_PROMPT_BYTES
        .checked_sub(reserved)
        .ok_or_else(|| custom_prompt_too_large(request.system_prompt.len().saturating_add(reserved)))?;

    // 预算顺序:系统提示 + 工具说明(必须在消息里)> 本轮输入(有历史时最多占一半)> 历史。
    let fixed = with_tool_guidance(&request.system_prompt, tool_prompt);
    let avail = text_budget(wire_len(&fixed))?;
    let text_cap = if history.is_empty() { avail } else { (avail / 2).max(MIN_TEXT_BUDGET) };
    let (text, text_spill) = render_user_side(&messages[split..], names, text_cap)?;
    let mut spills: Vec<SpillFile> = text_spill.into_iter().collect();

    let full = bounded_transcript_prompt(&request.system_prompt, &history, max_bytes)?;
    let full = with_tool_guidance(&full, tool_prompt);
    let prompt = if wire_len(&full) + wire_len(&text) <= FRAME_TEXT_BUDGET {
        full
    } else {
        let spill = SpillFile::new("history", transcript_markdown(&history));
        let note = history_spill_note(&spill.name);
        let prompt = fit_transcript(request, &history, tool_prompt, &note, wire_len(&text))?;
        spills.push(spill);
        prompt
    };
    Ok(TextTurn {
        text,
        custom_prompt: (!prompt.is_empty()).then_some(prompt),
        rebuild: true,
        reason,
        media_from: 0,
        spills,
    })
}

/// 给本轮输入的预算 = 总预算 - custom_prompt;不够最低额度说明系统提示 + 工具说明本身太大。
fn text_budget(prompt_wire: usize) -> Result<usize, UpstreamError> {
    FRAME_TEXT_BUDGET
        .checked_sub(prompt_wire)
        .filter(|budget| *budget >= MIN_TEXT_BUDGET)
        .ok_or_else(|| {
            UpstreamError::bad_request_visible(format!(
                "Quick 单条消息上限 64KB:系统提示 + 工具说明已占 {prompt_wire} 字节,放不下本轮输入;请精简系统提示或减少工具"
            ))
        })
}

/// 历史放不下时:逐步收紧历史预算(保留首条用户消息 + 最近若干条),末尾附溢出说明。
fn fit_transcript(
    request: &CanonicalRequest,
    history: &[Value],
    tool_prompt: &str,
    note: &str,
    text_wire: usize,
) -> Result<String, UpstreamError> {
    let target = FRAME_TEXT_BUDGET.saturating_sub(text_wire);
    // 历史是 JSON 再被转义一次,原始字节先按 3/4 估,再按实测收紧。
    let mut raw = target * 3 / 4;
    for _ in 0..16 {
        let bounded = bounded_transcript_prompt(&request.system_prompt, history, raw)
            .unwrap_or_else(|_| request.system_prompt.clone());
        let with_note = if bounded.is_empty() {
            note.to_owned()
        } else {
            format!("{bounded}\n\n{note}")
        };
        let prompt = with_tool_guidance(&with_note, tool_prompt);
        if wire_len(&prompt) <= target {
            return Ok(prompt);
        }
        raw = raw * 17 / 20;
    }
    Err(UpstreamError::bad_request_visible(
        "Quick 单条消息上限 64KB:历史已省略到只剩系统提示仍放不下;请精简系统提示或开新会话",
    ))
}

fn tool_names(messages: &[Value]) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for message in messages {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                if let (Some(id), Some(name)) = (
                    block.get("id").and_then(Value::as_str),
                    block.get("name").and_then(Value::as_str),
                ) {
                    names.insert(id.to_owned(), name.to_owned());
                }
            }
        }
    }
    names
}

/// 把一段消息里 user 侧的文字和工具结果拼成一条上行文本；assistant 侧跳过。
fn render_user_side(
    messages: &[Value],
    names: &HashMap<String, String>,
    frame_budget: usize,
) -> Result<(String, Option<SpillFile>), UpstreamError> {
    let mut results = Vec::new();
    let mut texts = Vec::new();
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        match message.get("content") {
            Some(Value::String(text)) => texts.push(text.clone()),
            Some(Value::Array(blocks)) => {
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => texts.push(
                            block
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                        ),
                        Some("tool_result") => {
                            let id = block
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            results.push(TextToolResult {
                                name: names.get(&id).cloned(),
                                tool_use_id: id,
                                content: tool_result_text(block),
                                is_error: block
                                    .get("is_error")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                            });
                        }
                        // 图片/文档已在 CanonicalRequest::parse 拒绝；其他未知块不发上去。
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let texts = texts
        .into_iter()
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>();
    if results.is_empty() && texts.is_empty() {
        return Err(no_new_input());
    }
    let user_text = texts.join("\n\n");
    let budget = MAX_USER_TEXT_BYTES.saturating_sub(user_text.len() + 2);
    let mut out = render_results_capped(&results, budget, MAX_TOTAL_RESULT_BYTES);
    if !user_text.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&user_text);
    }
    if out.len() > MAX_USER_TEXT_BYTES {
        return Err(UpstreamError::bad_request_visible(format!(
            "本轮发往 Quick 的文本 {} 字节超过 {} 字节上限（用户文字过长）；请缩短后重试",
            out.len(),
            MAX_USER_TEXT_BYTES
        )));
    }
    if wire_len(&out) <= frame_budget {
        return Ok((out, None));
    }
    // 放不下:完整内容进附件,消息里留说明 + 节选(工具结果按更小预算截断,用户文字截头)。
    let spill = SpillFile::new("message", out);
    let note = message_spill_note(&spill.name);
    let user_part = if wire_len(&user_text) > frame_budget / 2 {
        truncate_utf8(&user_text, frame_budget / 3) + "\n[……用户消息已截断，完整内容见上述附件]"
    } else {
        user_text
    };
    let mut result_budget = frame_budget.saturating_sub(wire_len(&note) + wire_len(&user_part) + 64) * 4 / 5;
    for _ in 0..16 {
        let mut text = note.clone();
        let rendered = if results.is_empty() { String::new() } else { render_results(&results, result_budget) };
        for part in [rendered.as_str(), user_part.as_str()] {
            if !part.is_empty() {
                text.push_str("\n\n");
                text.push_str(part);
            }
        }
        if wire_len(&text) <= frame_budget {
            return Ok((text, Some(spill)));
        }
        if results.is_empty() || result_budget == 0 {
            break;
        }
        result_budget = result_budget * 17 / 20;
    }
    Err(UpstreamError::bad_request_visible(
        "Quick 单条消息上限 64KB:本轮输入截断后仍放不下;请缩短后重试",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(messages: Vec<Value>) -> CanonicalRequest {
        CanonicalRequest::parse(&json!({"system": "SYS", "messages": messages})).unwrap()
    }

    fn assistant_call(id: &str, name: &str) -> Value {
        json!({"role":"assistant","content":[
            {"type":"text","text":"我先查一下"},
            {"type":"tool_use","id":id,"name":name,"input":{"pattern":"x"}}
        ]})
    }

    fn user_result(id: &str, text: &str) -> Value {
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":text}]})
    }

    fn emitted_named(id: &str, name: &str) -> EmittedTurn {
        EmittedTurn {
            text: "我先查一下".into(),
            tool_calls: vec![(id.into(), name.into(), json!({"pattern":"x"}))],
        }
    }

    fn emitted(id: &str) -> EmittedTurn {
        emitted_named(id, "grep")
    }

    fn frame_wire(turn: &TextTurn) -> usize {
        wire_len(&turn.text) + turn.custom_prompt.as_deref().map_or(0, wire_len)
    }

    #[test]
    fn 小请求不溢出() {
        let req = request(vec![json!({"role":"user","content":"hi"})]);
        let turn = plan_text_turn(&[], None, &req, "TOOLS").unwrap();
        assert!(turn.spills.is_empty());
    }

    #[test]
    fn 续轮超长工具结果转附件_消息里留说明和节选() {
        let first = request(vec![json!({"role":"user","content":"读文件"})]);
        let confirmed = first.message_hashes.clone();
        let big = "line \"quoted\" 内容\n".repeat(8000);
        let req = request(vec![
            json!({"role":"user","content":"读文件"}),
            assistant_call("toolu_1", "read"),
            user_result("toolu_1", &big),
        ]);
        let turn = plan_text_turn(&confirmed, Some(&emitted_named("toolu_1", "read")), &req, "TOOLS").unwrap();
        assert_eq!(turn.reason, "increment");
        assert_eq!(turn.spills.len(), 1);
        let spill = &turn.spills[0];
        assert!(spill.name.starts_with("message-"));
        assert!(spill.content.contains("<client_tool_result"));
        assert!(spill.content.len() > big.len());
        assert!(turn.text.starts_with("[本轮内容超过 Quick 单条消息 64KB 上限"));
        assert!(turn.text.contains(&spill.name));
        assert!(turn.text.contains("<client_tool_result"));
        assert!(frame_wire(&turn) <= FRAME_TEXT_BUDGET, "{}", frame_wire(&turn));
    }

    #[test]
    fn 重建长历史_最近历史留在消息里_完整历史转附件() {
        let mut messages = Vec::new();
        for i in 0..60 {
            messages.push(json!({"role":"user","content":format!("第 {i} 个问题 {}", "问".repeat(400))}));
            messages.push(json!({"role":"assistant","content":format!("第 {i} 个回答 {}", "答".repeat(400))}));
        }
        messages.push(json!({"role":"user","content":"最后的问题"}));
        let req = request(messages);
        let turn = plan_text_turn(&[], None, &req, "TOOLS").unwrap();
        assert!(turn.rebuild);
        assert_eq!(turn.text, "最后的问题");
        assert_eq!(turn.spills.len(), 1);
        let spill = &turn.spills[0];
        assert!(spill.name.starts_with("history-"));
        assert!(spill.content.contains("第 0 个回答") && spill.content.contains("第 59 个回答"));
        let prompt = turn.custom_prompt.as_deref().unwrap();
        assert!(prompt.starts_with("SYS"));
        assert!(prompt.ends_with("TOOLS"));
        assert!(prompt.contains(&spill.name));
        assert!(prompt.contains("第 59 个回答"), "最近的历史要留在消息里");
        assert!(!prompt.contains("第 30 个回答"), "中间的历史被省略");
        assert!(frame_wire(&turn) <= FRAME_TEXT_BUDGET, "{}", frame_wire(&turn));
    }

    #[test]
    fn 系统提示加工具说明本身超限_明确报错() {
        let req = request(vec![json!({"role":"user","content":"hi"})]);
        let tools = "T".repeat(FRAME_TEXT_BUDGET);
        let error = plan_text_turn(&[], None, &req, &tools).unwrap_err();
        assert!(error.message.contains("64KB"), "{}", error.message);
    }

    #[test]
    fn 首轮新thread且工具说明进custom_prompt() {
        let req = request(vec![json!({"role":"user","content":"hi"})]);
        let turn = plan_text_turn(&[], None, &req, "TOOLS").unwrap();
        assert!(turn.rebuild);
        assert_eq!(turn.reason, "new_session");
        assert_eq!(turn.text, "hi");
        assert_eq!(turn.custom_prompt.as_deref(), Some("SYS\n\nTOOLS"));
    }

    #[test]
    fn 工具续轮只发结果文本并带工具名() {
        let first = request(vec![json!({"role":"user","content":"找 x"})]);
        let confirmed = first.message_hashes.clone();
        let req = request(vec![
            json!({"role":"user","content":"找 x"}),
            assistant_call("toolu_1", "grep"),
            user_result("toolu_1", "a.rs:1:x"),
        ]);
        let turn = plan_text_turn(&confirmed, Some(&emitted("toolu_1")), &req, "TOOLS").unwrap();
        assert!(!turn.rebuild);
        assert_eq!(
            turn.text,
            "<client_tool_result tool_use_id=\"toolu_1\" name=\"grep\">\na.rs:1:x\n</client_tool_result>"
        );
        assert!(!turn.text.contains("我先查一下"));
        assert_eq!(turn.custom_prompt.as_deref(), Some("SYS\n\nTOOLS"));
    }

    #[test]
    fn 结果和用户追加文字一起发() {
        let first = request(vec![json!({"role":"user","content":"q"})]);
        let req = request(vec![
            json!({"role":"user","content":"q"}),
            assistant_call("t1", "read"),
            json!({"role":"user","content":[
                {"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"body"}],"is_error":true},
                {"type":"text","text":"别读了，直接回答"}
            ]}),
        ]);
        let turn = plan_text_turn(&first.message_hashes, Some(&emitted_named("t1", "read")), &req, "").unwrap();
        assert!(!turn.rebuild);
        assert!(turn.text.starts_with("<client_tool_result tool_use_id=\"t1\" name=\"read\" is_error=\"true\">"));
        assert!(turn.text.ends_with("\n\n别读了，直接回答"));
        assert_eq!(turn.custom_prompt.as_deref(), Some("SYS"));
    }

    #[test]
    fn 回显的assistant对不上就新thread() {
        let first = request(vec![json!({"role":"user","content":"q"})]);
        let req = request(vec![
            json!({"role":"user","content":"q"}),
            assistant_call("t1", "grep"),
            user_result("t1", "hit"),
        ]);
        // 另一个首问相同的会话占用了这个 thread，它上一轮发出的是别的调用。
        let turn = plan_text_turn(&first.message_hashes, Some(&emitted("t-other")), &req, "").unwrap();
        assert!(turn.rebuild);
        assert_eq!(turn.reason, "assistant_mismatch");
        // 客户端改了正文也一样。
        let edited = EmittedTurn { text: "原来的话".into(), tool_calls: emitted("t1").tool_calls };
        let turn = plan_text_turn(&first.message_hashes, Some(&edited), &req, "").unwrap();
        assert_eq!(turn.reason, "assistant_mismatch");
        let turn = plan_text_turn(&first.message_hashes, None, &req, "").unwrap();
        assert_eq!(turn.reason, "assistant_mismatch");
        // 同 id 但客户端改了工具名。
        let renamed = emitted_named("t1", "read");
        assert_eq!(plan_text_turn(&first.message_hashes, Some(&renamed), &req, "").unwrap().reason, "assistant_mismatch");
        // 参数被客户端改写（Claude Code 会去掉 `cd <cwd> &&`）仍算同一轮。
        let mut changed = emitted("t1");
        changed.tool_calls[0].2 = json!({"pattern":"y"});
        assert_eq!(plan_text_turn(&first.message_hashes, Some(&changed), &req, "").unwrap().reason, "increment");
        assert_eq!(plan_text_turn(&first.message_hashes, Some(&emitted("t1")), &req, "").unwrap().reason, "increment");
    }

    #[test]
    fn 编辑历史后重建且末尾工具结果作为本轮输入() {
        let req = request(vec![
            json!({"role":"user","content":"q"}),
            assistant_call("t1", "grep"),
            user_result("t1", "hit"),
        ]);
        let turn = plan_text_turn(&["stale".into()], None, &req, "TOOLS").unwrap();
        assert!(turn.rebuild);
        assert_eq!(turn.reason, "history_edited");
        assert!(turn.text.contains("name=\"grep\""));
        let prompt = turn.custom_prompt.unwrap();
        assert!(prompt.starts_with("SYS\n\n"));
        assert!(prompt.contains("\"tool_call\""));
        assert!(prompt.ends_with("TOOLS"));
    }

    #[test]
    fn 相同请求开新thread重答而不是拒绝() {
        let req = request(vec![json!({"role":"user","content":"q"})]);
        let turn = plan_text_turn(&req.message_hashes.clone(), Some(&EmittedTurn::default()), &req, "").unwrap();
        assert!(turn.rebuild);
        assert_eq!(turn.reason, "identical_request");
        assert_eq!(turn.text, "q");
    }

    #[test]
    fn 末尾是assistant时没有新输入() {
        let req = request(vec![
            json!({"role":"user","content":"q"}),
            json!({"role":"assistant","content":"a"}),
        ]);
        assert!(plan_text_turn(&[], None, &req, "").is_err());
    }
}
