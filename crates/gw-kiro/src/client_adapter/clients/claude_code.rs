//! Claude Code 的翻译器。

use gw_core::clients::{ClientKind, ClientSignals};

use serde_json::Value;

use super::{sig, AdapterClient, Capability, ClientTranslator, Signature, TitleTemplate};
use crate::anthropic_types::MessagesRequest;
use crate::client_adapter::title::{all_user_text, extract_tag, TitleOutput};

pub(crate) struct ClaudeCode;

impl ClientTranslator for ClaudeCode {
    fn client(&self) -> AdapterClient {
        AdapterClient::ClaudeCode
    }

    fn name(&self) -> &'static str {
        "claude_code"
    }

    fn tool_signatures(&self) -> &'static [&'static [Signature]] {
        SIGNATURES
    }
    fn dialect(&self, tool_name: &str) -> Option<Capability> {
        claude_dialect(tool_name)
    }

    fn direct_tool_priority(&self) -> &'static [&'static str] {
        DIRECT_TOOL_PRIORITY
    }

    fn title_templates(&self) -> &'static [TitleTemplate] {
        TITLE_TEMPLATES
    }
}

/// Claude Code 新版命名提示词(前面可能带计费头与身份行,故用 contains)。
const CC_NAMING_TITLE_SYSTEM: &str =
    "You are naming a coding session so the user can pick it out of a long list of sessions.";
/// Claude Code 老版本命名提示词(同样可能带身份行)。
const CC_LEGACY_TITLE_SYSTEM: &str = "Generate a concise, sentence-case title (3-7 words)";

static TITLE_TEMPLATES: &[TitleTemplate] = &[
    TitleTemplate {
        name: "cc_naming",
        detect: detect_naming,
        accepts: Some(cc_naming_requests_json),
        first_message: first_message_session,
        output: TitleOutput::Json,
    },
    TitleTemplate {
        name: "cc_legacy_concise",
        detect: detect_legacy,
        accepts: None,
        first_message: first_message_session,
        output: TitleOutput::Json,
    },
];

fn detect_naming(_req: &MessagesRequest, system: &str) -> bool {
    system.contains(CC_NAMING_TITLE_SYSTEM)
}

fn detect_legacy(_req: &MessagesRequest, system: &str) -> bool {
    system.contains(CC_LEGACY_TITLE_SYSTEM)
}

/// 取 user 文本里 `<session>`…`</session>` 之间的正文。
fn first_message_session(req: &MessagesRequest) -> Option<String> {
    Some(extract_tag(&all_user_text(req), "session")?.trim().to_string())
}

/// Claude Code 新版:结构化输出只要求 `title` 一个字段时才按 JSON 回包。
fn cc_naming_requests_json(req: &MessagesRequest) -> bool {
    let Some(schema) = req
        .output_config
        .as_ref()
        .and_then(|config| config.json_schema())
    else {
        return false;
    };
    let only_title_property = schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| properties.len() == 1 && properties.contains_key("title"));
    let requires_title = schema
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|required| required.len() == 1 && required[0] == "title");
    only_title_property && requires_title
}

/// 第 2 环:system 以 `You are an agent for Claude Code.` 开头。
pub(super) fn ring_agent_for_claude_code(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    signals
        .system_text
        .trim_start()
        .starts_with("You are an agent for Claude Code.")
}

/// 第 5 环:公共链的 Claude Code 判据(计费头或身份行)。
pub(super) fn ring_common(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    gw_core::clients::matches(ClientKind::ClaudeCode, signals)
}

/// Claude Code / Agent SDK 的工具形状签名(→ ClaudeCode;Agent SDK 工具与它完全相同)。
static CLAUDE_CODE: &[Signature] = &[
    sig("Read", &["allow_large", "file_path", "limit", "offset", "pages"]),
    sig("Edit", &["file_path", "new_string", "old_string", "replace_all"]),
    sig("Write", &["content", "file_path"]),
    sig(
        "Bash",
        &[
            "command",
            "dangerouslyDisableSandbox",
            "description",
            "run_in_background",
            "timeout",
        ],
    ),
    sig("Glob", &["path", "pattern"]),
    sig(
        "Grep",
        &[
            "-A", "-B", "-C", "-i", "-n", "-o", "context", "glob", "head_limit",
            "multiline", "offset", "output_mode", "path", "pattern", "type",
        ],
    ),
    sig("Skill", &["args", "skill"]),
    sig(
        "AskUserQuestion",
        &["annotations", "answers", "metadata", "questions"],
    ),
    sig(
        "Agent",
        &[
            "description",
            "effort",
            "isolation",
            "model",
            "prompt",
            "subagent_type",
        ],
    ),
    sig("WebFetch", &["offset", "prompt", "url"]),
    sig("WebSearch", &["allowed_domains", "blocked_domains", "query"]),
    sig("ToolSearch", &["max_results", "query"]),
    // 审查补充(yapi 语料 40~45 个终端用户一致):Claude Code 主对话常带 30 个上下的工具,
    // 只靠上面这些签名「占一半」容易不达标(如自定义 system 的 Agent SDK 应用)。
    sig("ReportFindings", &["findings", "level"]),
    sig(
        "Workflow",
        &["args", "description", "name", "resumeFromRunId", "script", "scriptPath", "title"],
    ),
    sig("ScheduleWakeup", &["delaySeconds", "noop", "prompt", "reason", "stop"]),
    sig("ListAgents", &["channel", "cursor", "q"]),
    sig("TaskStop", &["shell_id", "task_id"]),
    sig("Monitor", &["command", "description", "timeout_ms", "ws"]),
    sig("ExitPlanMode", &["allowedPrompts"]),
    // 空参数签名：计入分母、不计入命中数（证据太弱）。
    sig("EnterPlanMode", &[]),
];

static SIGNATURES: &[&[Signature]] = &[CLAUDE_CODE];

/// 多个客户端工具对应同一个原生工具时的优先顺序。
pub(super) const DIRECT_TOOL_PRIORITY: &[&str] =
    &["Bash", "Read", "Write", "Edit", "Agent", "Task", "WebFetch"];

/// Claude Code 的工具方言:客户端工具名 → 能力。
pub(super) fn claude_dialect(name: &str) -> Option<Capability> {
    use Capability::*;
    Some(match name {
        "Bash" => Shell,
        "Read" => Read,
        "Write" => Write,
        "Edit" => Edit,
        "MultiEdit" => MultiEdit,
        "Agent" | "Task" => Agent,
        "WebFetch" => WebFetch,
        "WebSearch" => WebSearch,
        "Grep" => Grep,
        "Glob" => Glob,
        "LS" => List,
        "Skill" => Skill,
        _ => return None,
    })
}
