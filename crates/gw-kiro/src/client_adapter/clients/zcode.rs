//! ZCode 的翻译器。

use gw_core::clients::ClientSignals;

use super::{AdapterClient, Capability, ClientTranslator, TitleTemplate};
use crate::anthropic_types::MessagesRequest;
use crate::client_adapter::title::{text_of, TitleOutput};

pub(crate) struct ZCode;

impl ClientTranslator for ZCode {
    fn client(&self) -> AdapterClient {
        AdapterClient::ZCode
    }

    fn name(&self) -> &'static str {
        "zcode"
    }
    fn dialect(&self, tool_name: &str) -> Option<Capability> {
        zcode_dialect(tool_name)
    }

    fn direct_tool_priority(&self) -> &'static [&'static str] {
        DIRECT_TOOL_PRIORITY
    }

    fn read_offset_delta(&self) -> i64 {
        0
    }

    fn title_templates(&self) -> &'static [TitleTemplate] {
        TITLE_TEMPLATES
    }
}

/// ZCode 标题提示词的开头(前两段固定)。
const ZCODE_TITLE_SYSTEM: &str = "Generate a concise title for this coding session.\n\nThis is a title-generation task, not a conversation.";

static TITLE_TEMPLATES: &[TitleTemplate] = &[TitleTemplate {
    name: "zcode",
    detect: detect_title,
    accepts: None,
    first_message: first_message_title,
    output: TitleOutput::Json,
}];

fn detect_title(_req: &MessagesRequest, system: &str) -> bool {
    system.starts_with(ZCODE_TITLE_SYSTEM)
}

/// 第一条 user 消息的文本(ZCode:user 就是第一条消息原文,无包装)。
fn first_message_title(req: &MessagesRequest) -> Option<String> {
    req.messages
        .iter()
        .find(|message| message.role == "user")
        .map(|message| text_of(&message.content))
}

/// 第 4 环:system 以 `You are ZCode` 开头。
pub(super) fn ring(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    signals.system_text.trim_start().starts_with("You are ZCode")
}

/// 多个客户端工具对应同一个原生工具时的优先顺序。
const DIRECT_TOOL_PRIORITY: &[&str] = &[
    "bash",
    "shell",
    "Bash",
    "read",
    "read_file",
    "Read",
    "write",
    "write_file",
    "Write",
    "edit",
    "edit_file",
    "Edit",
    "task",
    "agent",
    "Agent",
    "Task",
    "webfetch",
    "web_fetch",
    "WebFetch",
];

/// ZCode 的工具方言:OpenCode 那套优先,再认 Claude Code 那套。
fn zcode_dialect(name: &str) -> Option<Capability> {
    super::opencode::open_dialect(name).or_else(|| super::claude_code::claude_dialect(name))
}
