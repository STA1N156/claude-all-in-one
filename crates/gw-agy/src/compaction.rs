//! 客户端「上下文压缩」请求识别(2026-11-16)。
//!
//! 背景:Claude Code / opencode 压缩对话时照常带着全套工具定义,只在最后一条 user 消息里
//! 要求「总结对话」。Claude 会老实输出摘要;Gemini 经 agy 跑时却常常继续调工具
//! (线上 474 条消息的 opencode 对话连续两次压缩都只回了一个 tool_use),客户端拿不到
//! 摘要文字,压缩就失败、用户反复重试。
//!
//! 2026-11-16 晚改为**在原会话里压缩**:压缩请求就是一轮普通请求(会话照续、工具照挂),只多三件事 ——
//! 末尾追加 [`COMPACTION_GUIDE`];模型若调客户端工具,由网关直接回「本轮不能用工具」,不转给客户端;
//! agy 自带工具不再翻译成客户端工具。原先的做法是新开一个不挂工具的会话、把整段历史当一条消息重发,
//! 结果撞上 agy 单条输入上限(见 [`crate::fold_parts`]):模型连「请总结」都没看到。
//! 139 实测:压缩指令作为一条真正的用户消息进入带工具的原会话,carbon 一次工具都不调、直接出摘要。
//! 误判的代价很低:用户自己要求「总结对话」本来也不需要工具。

use serde_json::Value;

/// 识别到压缩请求时追加在本轮输入末尾的压缩指引(新建/续用会话都生效,不走系统提示)。
///
/// 线上 Gemini 压缩失败的三种样子:继续调工具、把摘要写进文件(调 `run_command`)、
/// 接着干活而不是总结。这里逐条点名;格式以客户端自己的要求为准。
pub const COMPACTION_GUIDE: &str = "[Context compaction] The last user message asks you to \
summarize this conversation (or the part of it that the message specifies) so the work can continue \
in a fresh context window. Rules:\n\
1. Put the entire summary directly in your reply text. Do NOT call any tools, run commands, or \
write files; anything outside your reply text is lost.\n\
2. Only summarize. Do not continue, redo, or plan new work beyond recording the next step.\n\
3. If the user specified a format (sections, headings, or tags such as <summary>), follow it exactly.\n\
4. Cover: the user's goals and explicit instructions or constraints; key technical decisions; \
files read or modified, with full paths and what changed; errors hit and how they were fixed; \
the current state; pending tasks; and the immediate next step.\n\
5. Be specific (paths, names, values, commands) and complete, without filler.";

/// 只在最后一条 user 消息里**每个文字块**的开头这么多字符里找指令,避免用户粘贴的长文本里碰巧出现。
const MARKER_WINDOW_CHARS: usize = 600;

/// 各客户端压缩指令的特征短语(全小写)。
const COMPACTION_MARKERS: &[&str] = &[
    // Claude Code 三种压缩(原句取自 2.1.325 程序):整段「…of the conversation so far」、
    // 接续式「…of this conversation. This summary will be placed at the start of a continuing session」、
    // 部分压缩「…of the RECENT portion of the conversation」
    "your task is to create a detailed summary of",
    // 其他沿用 Claude Code 这句的客户端(开头不带 Your task is to)
    "create a detailed summary of the conversation",
    // opencode 新版:开头即「…summarize the conversation…」,后接 Goal / Instructions / Relevant files 模板
    "summarize the conversation",
    // opencode 旧版
    "provide a detailed prompt for continuing our conversation",
    // opencode 2.2.5:已有摘要时的「更新检查点」版本(开头即此句,「summarize」要到 700 多字后才出现)
    "update the existing checkpoint in the conversation above",
    // opencode 2.2.5:首次压缩
    "summarize the conversation above into a structured summary",
    // opencode 2.2.5:上一次没按模板出摘要后的追问(单独一条短消息,模板在前一条)
    "did not fill in the required summary template",
];

/// 最后一条消息是不是客户端发起的上下文压缩指令。
///
/// 逐个看最后一条 user 消息里的文字块(工具结果的内容不看,工具读到的文件里碰巧有这句不算)。
/// 同一条消息里带 `tool_result` 也照样认:Claude Code 在工具回路中途压缩时,会把压缩指令
/// 并进工具结果那条 user 消息,形如 `[tool_result, <system-reminder>, 压缩指令]`
/// (11-16 线上 gemini-3.8-flash 连续 5 次压缩全漏识别:带着工具回 Bash,还先吃一串超上限 400)。
pub fn is_compaction_request(body: &Value) -> bool {
    let Some(last) = body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|m| m.last())
    else {
        return false;
    };
    if last.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    match last.get("content") {
        Some(Value::String(s)) => starts_with_marker(s),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .any(starts_with_marker),
        _ => false,
    }
}

/// 这段文字开头 [`MARKER_WINDOW_CHARS`] 字内有没有压缩指令特征句。
fn starts_with_marker(text: &str) -> bool {
    let head: String = text
        .chars()
        .take(MARKER_WINDOW_CHARS)
        .collect::<String>()
        .to_lowercase();
    COMPACTION_MARKERS.iter().any(|m| head.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body_with_last(content: Value) -> Value {
        json!({
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "ok"},
                {"role": "user", "content": content}
            ],
            "tools": [{"name": "read"}]
        })
    }

    #[test]
    fn 识别_claude_code_与_opencode_的压缩指令() {
        assert!(is_compaction_request(&body_with_last(json!(
            "Your task is to create a detailed summary of the conversation so far."
        ))));
        assert!(is_compaction_request(&body_with_last(json!([
            {"type": "text", "text": "Please summarize the conversation above.\n## Goal\n..."}
        ]))));
        assert!(is_compaction_request(&body_with_last(json!(
            "Provide a detailed prompt for continuing our conversation above."
        ))));
    }

    #[test]
    fn 识别_claude_code_接续式与部分压缩() {
        let preamble = "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\n- Do NOT use Read, Bash, Grep, Glob, Edit, Write, or ANY other tool.\n\n";
        assert!(is_compaction_request(&body_with_last(json!(format!(
            "{preamble}Your task is to create a detailed summary of this conversation. This summary will be placed at the start of a continuing session; newer messages that build on this context will follow after your summary."
        )))));
        assert!(is_compaction_request(&body_with_last(json!([
            {"type": "tool_result", "tool_use_id": "t1", "content": "x"},
            {"type": "text", "text": format!("{preamble}Your task is to create a detailed summary of the RECENT portion of the conversation — the messages that follow earlier retained context.")}
        ]))));
    }

    #[test]
    fn 识别_opencode_2_2_5_的更新检查点与模板追问() {
        // 2026-11-16 线上:更新版指令开头 600 字内没有「summarize the conversation」,漏识别后
        // Gemini 带着工具回 tool_use,客户端报「Compaction produced no summary」
        let update = format!(
            "Update the existing checkpoint in the conversation above into one consolidated summary.\n{}\nSummarize only what the user and the assistant said and did.",
            "x".repeat(700)
        );
        assert!(is_compaction_request(&body_with_last(json!([
            {"type": "text", "text": update}
        ]))));
        assert!(is_compaction_request(&body_with_last(json!([
            {"type": "text", "text": "The previous response did not fill in the required summary template. Do not call tools. Return the summary as text using the exact section headings from the template."}
        ]))));
        assert!(is_compaction_request(&body_with_last(json!(
            "You MUST summarize the conversation above into a structured summary that will be given to another agent to resume the work."
        ))));
    }

    #[test]
    fn 识别_claude_code_工具回路中途压缩_指令并在工具结果那条消息里() {
        // 11-16 线上原形:[tool_result, <system-reminder>…(786 字), 压缩指令(特征句在第 395 字)]
        let reminder = format!("<system-reminder>\n{}\n</system-reminder>", "r".repeat(760));
        let instruction = format!(
            "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n{}\nYour task is to create a detailed summary of the conversation so far.",
            "-".repeat(330)
        );
        assert!(is_compaction_request(&body_with_last(json!([
            {"type": "tool_result", "tool_use_id": "t1", "content": "x"},
            {"type": "text", "text": reminder},
            {"type": "text", "text": instruction}
        ]))));
        assert!(is_compaction_request(&body_with_last(json!([
            {"type": "tool_result", "tool_use_id": "t1", "content": "x"},
            {"type": "text", "text": "Summarize the conversation above."}
        ]))));
    }

    #[test]
    fn 工具结果内容_普通提问_指令埋在长文末尾都不算压缩() {
        // 工具读到的文件里碰巧有特征句:不看工具结果内容
        assert!(!is_compaction_request(&body_with_last(json!([
            {"type": "tool_result", "tool_use_id": "t1", "content": "summarize the conversation"},
            {"type": "text", "text": "继续"}
        ]))));
        assert!(!is_compaction_request(&body_with_last(json!([
            {"type": "tool_result", "tool_use_id": "t1", "content": [
                {"type": "text", "text": "Your task is to create a detailed summary of the conversation"}
            ]}
        ]))));
        assert!(!is_compaction_request(&body_with_last(json!(
            "帮我改一下这个函数"
        ))));
        let long = format!(
            "{}summarize the conversation",
            "a".repeat(MARKER_WINDOW_CHARS)
        );
        assert!(!is_compaction_request(&body_with_last(json!(long))));
        assert!(!is_compaction_request(&json!({"messages": []})));
    }
}
