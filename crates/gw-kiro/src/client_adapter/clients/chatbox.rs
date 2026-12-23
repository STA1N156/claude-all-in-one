//! Chatbox 的翻译器。

use gw_core::clients::ClientSignals;
use gw_core::prompt_rewrite::StaticRule;
use serde_json::Value;

use super::{AdapterClient, Capability, ClientTranslator, TitleTemplate};
use crate::anthropic_types::MessagesRequest;
use crate::client_adapter::title::{text_of, TitleOutput};

pub(crate) struct Chatbox;

impl ClientTranslator for Chatbox {
    fn client(&self) -> AdapterClient {
        AdapterClient::Chatbox
    }

    fn name(&self) -> &'static str {
        "chatbox"
    }
    fn dialect(&self, tool_name: &str) -> Option<Capability> {
        chatbox_dialect(tool_name)
    }

    fn direct_tool_priority(&self) -> &'static [&'static str] {
        DIRECT_TOOL_PRIORITY
    }

    fn system_rules(&self) -> Option<(&'static [StaticRule], &'static str)> {
        Some((CHATBOX_RULES, "chatbox"))
    }

    fn title_templates(&self) -> &'static [TitleTemplate] {
        TITLE_TEMPLATES
    }
}

/// Chatbox 起名提示词:无 system,首尾两行固定。
const CHATBOX_NAME_PREFIX: &str = "Based on the chat history, give this conversation a name.";
const CHATBOX_NAME_SUFFIX: &str = "The name is:";
/// Chatbox 把多条消息用一行连字符隔开。
const CHATBOX_MESSAGE_SEPARATOR: &str = "---------";

static TITLE_TEMPLATES: &[TitleTemplate] = &[TitleTemplate {
    name: "chatbox_naming",
    detect: detect_naming,
    accepts: None,
    first_message: first_message_naming,
    output: TitleOutput::Plain,
}];

fn detect_naming(req: &MessagesRequest, system: &str) -> bool {
    system.is_empty() && naming_text(req).is_some()
}

/// 起名:无 system、唯一一条 user,首行与末行固定。
fn naming_text(req: &MessagesRequest) -> Option<String> {
    if req.messages.len() != 1 || req.messages[0].role != "user" {
        return None;
    }
    let text = text_of(&req.messages[0].content);
    let trimmed = text.trim();
    (trimmed.starts_with(CHATBOX_NAME_PREFIX) && trimmed.ends_with(CHATBOX_NAME_SUFFIX))
        .then(|| text)
}

/// 起名:对话内容在第一对与最后一对三个反引号之间,多条消息用 `---------` 隔开,
/// 第一段就是第一条人类消息。
fn first_message_naming(req: &MessagesRequest) -> Option<String> {
    let text = naming_text(req)?;
    let fence = "```";
    let start = text.find(fence)? + fence.len();
    let rest = &text[start..];
    let end = rest.rfind(fence)?;
    let body = &rest[..end];
    let first = body.split(CHATBOX_MESSAGE_SEPARATOR).next().unwrap_or(body);
    Some(first.trim().to_string())
}

/// Chatbox 专属的 system 清理规则。
const CHATBOX_RULES: &[StaticRule] = &[
    (
        "chatbox_agent",
        r"(?m)^You are Chatbox agent, running inside the Chatbox client\.(?:\n|$)",
        "",
    ),
    (
        "chatbox_current_model",
        r"(?m)^Current model: [^\n]+(?:\n|$)",
        "",
    ),
    ("chatbox_body", r"(?i)Chatbox", "this environment"),
];

pub(crate) const CHATBOX_AGENT_PREFIX: &str = "You are Chatbox agent, running inside the Chatbox client.";
pub(crate) const CHATBOX_RUNTIME_MARKER: &str = "out-of-band runtime metadata from Chatbox";
/// Chatbox 的两种非标题辅助请求:不带工具、只认这两个精确开头,认出来按 Chatbox 放行,不改写。
pub(crate) const CHATBOX_AGENT_MODE_AUX_PREFIX: &str =
    "Decide whether this first user message should be answered in Agent Mode.";
pub(crate) const CHATBOX_WEB_SEARCH_AUX_PREFIX: &str =
    "You are deciding whether a web search would help answer the user's query.";
const CHATBOX_SIGNATURE_TOOLS: [&str; 5] = [
    "knowledge_base",
    "parse_link",
    "search_conversation_history",
    "create_download",
    "chatbox_cli",
];

/// 第 11 环:Chatbox 判据(system 开头 / 运行时标记 / 辅助请求开头 / 签名工具)。
pub(super) fn ring(req: &MessagesRequest, signals: &ClientSignals) -> bool {
    let system = signals.system_text.trim_start();
    // 辅助请求的 system 可能在顶层,也可能放在 messages[0] 的 role=system 里。
    let leading_system = req
        .messages
        .first()
        .filter(|message| message.role == "system")
        .map(|message| leading_system_text(&message.content))
        .unwrap_or_default();
    let leading_system = leading_system.trim_start();
    if system.starts_with(CHATBOX_AGENT_PREFIX)
        || signals.system_text.contains(CHATBOX_RUNTIME_MARKER)
        || system.starts_with(CHATBOX_AGENT_MODE_AUX_PREFIX)
        || system.starts_with(CHATBOX_WEB_SEARCH_AUX_PREFIX)
        || leading_system.starts_with(CHATBOX_AGENT_MODE_AUX_PREFIX)
        || leading_system.starts_with(CHATBOX_WEB_SEARCH_AUX_PREFIX)
    {
        return true;
    }
    CHATBOX_SIGNATURE_TOOLS
        .iter()
        .filter(|name| signals.tool_names.iter().any(|tool| tool == *name))
        .count()
        >= 2
}

/// messages[0] 的 role=system 文本(字符串或 text 块数组)。
fn leading_system_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// 多个客户端工具对应同一个原生工具时的优先顺序。
const DIRECT_TOOL_PRIORITY: &[&str] = &[
    "read_file",
    "view_image",
    "write_file",
    "run_command",
    "parse_link",
];

/// Chatbox 的工具方言:客户端工具名 → 能力。
fn chatbox_dialect(name: &str) -> Option<Capability> {
    use Capability::*;
    Some(match name {
        "read_file" | "view_image" => Read,
        "write_file" => Write,
        "run_command" => Shell,
        "parse_link" => WebFetch,
        "web_search" => WebSearch,
        "list_files" => List,
        "search_files" => Grep,
        // edit_file 的 edits[] 是原子多次替换；browser/code_execution 等也不伪造原生映射。
        _ => return None,
    })
}
