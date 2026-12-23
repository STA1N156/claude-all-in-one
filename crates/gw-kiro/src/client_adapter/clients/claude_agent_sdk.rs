//! Claude Agent SDK 的翻译器(工具方言与 Claude Code 完全相同,复用它的)。

use gw_core::clients::ClientSignals;

use super::{AdapterClient, Capability, ClientTranslator, TitleTemplate};
use crate::anthropic_types::MessagesRequest;
use crate::client_adapter::title::{all_user_text, extract_tag, TitleOutput};

pub(crate) struct ClaudeAgentSdk;

impl ClientTranslator for ClaudeAgentSdk {
    fn client(&self) -> AdapterClient {
        AdapterClient::ClaudeAgentSdk
    }

    fn name(&self) -> &'static str {
        "claude_agent_sdk"
    }
    fn dialect(&self, tool_name: &str) -> Option<Capability> {
        super::claude_code::claude_dialect(tool_name)
    }

    fn direct_tool_priority(&self) -> &'static [&'static str] {
        super::claude_code::DIRECT_TOOL_PRIORITY
    }

    /// 与 Claude Code 工具完全相同、方言表共用,同一族。
    fn family(&self) -> AdapterClient {
        AdapterClient::ClaudeCode
    }

    fn title_templates(&self) -> &'static [TitleTemplate] {
        TITLE_TEMPLATES
    }
}

/// Claude Agent SDK 系标题提示词。
const SDK_TAGGED_TITLE_SYSTEM: &str =
    "You write short session titles. Reply with only the tagged fields the prompt asks for.";
/// SDK 模板里「只要求 <title> 一个字段」的判据。
const TITLE_TAG_INSTRUCTION: &str = "Wrap the title in <title> tags.";

static TITLE_TEMPLATES: &[TitleTemplate] = &[TitleTemplate {
    name: "sdk_tagged",
    detect: detect_tagged,
    accepts: None,
    first_message: first_message_tagged,
    output: TitleOutput::Tagged,
}];

fn detect_tagged(_req: &MessagesRequest, system: &str) -> bool {
    system.contains(SDK_TAGGED_TITLE_SYSTEM)
}

fn first_message_tagged(req: &MessagesRequest) -> Option<String> {
    let text = all_user_text(req);
    if !requests_only_title_tag(&text) {
        return None;
    }
    Some(extract_tag(&text, "description")?.trim().to_string())
}

/// user 里只要求 `<title>` 一个标签字段(`Wrap the X in <Y> tags.` 只出现 title)。
/// 要求多个字段(例如还要 `<summary>`)时格式对不上,不改写。
fn requests_only_title_tag(text: &str) -> bool {
    if !text.contains(TITLE_TAG_INSTRUCTION) {
        return false;
    }
    let mut fields = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("Wrap the ") {
        rest = &rest[start + "Wrap the ".len()..];
        let Some(tag_start) = rest.find(" in <") else {
            break;
        };
        let after = &rest[tag_start + " in <".len()..];
        let Some(tag_end) = after.find("> tags") else {
            break;
        };
        fields.push(&after[..tag_end]);
        rest = &after[tag_end + "> tags".len()..];
    }
    fields == ["title"]
}

/// 第 1 环:system 以 Agent SDK 身份行开头(直撇号与弯撇号两种)。
pub(super) fn ring(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    let system = signals.system_text.trim_start();
    system.starts_with("You are a Claude agent, built on Anthropic's Claude Agent SDK.")
        || system.starts_with("You are a Claude agent, built on Anthropic’s Claude Agent SDK.")
}
