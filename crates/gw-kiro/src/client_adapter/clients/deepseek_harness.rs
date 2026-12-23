//! DeepSeek Harness 的翻译器。

use gw_core::clients::{ClientKind, ClientSignals};
use gw_core::prompt_rewrite::StaticRule;

use serde_json::Value;

use super::{sig, AdapterClient, Capability, ClientTranslator, Signature, SystemHandling, TitleTemplate};
use crate::anthropic_types::MessagesRequest;
use crate::client_adapter::title::{all_user_text, TitleOutput};

pub(crate) struct DeepSeekHarness;

impl ClientTranslator for DeepSeekHarness {
    fn client(&self) -> AdapterClient {
        AdapterClient::DeepSeekHarness
    }

    fn name(&self) -> &'static str {
        "deepseek_harness"
    }

    fn tool_signatures(&self) -> &'static [&'static [Signature]] {
        SIGNATURES
    }
    fn dialect(&self, tool_name: &str) -> Option<Capability> {
        deepseek_dialect(tool_name)
    }

    fn direct_tool_priority(&self) -> &'static [&'static str] {
        DIRECT_TOOL_PRIORITY
    }

    fn system_handling(&self) -> SystemHandling {
        SystemHandling::AlwaysDrop
    }

    fn system_rules(&self) -> Option<(&'static [StaticRule], &'static str)> {
        Some((DEEPSEEK_HARNESS_RULES, "deepseek-harness"))
    }

    fn title_templates(&self) -> &'static [TitleTemplate] {
        TITLE_TEMPLATES
    }
}

/// DeepSeek Harness 标题提示词的开头(task.md 里的 unknown_create_concise)。
const DEEPSEEK_HARNESS_TITLE_SYSTEM: &str =
    "Create a concise title for an AI coding-assistant session from the supplied human messages.";
/// DeepSeek Harness 在 JSON 数组前加的引导语。
const DEEPSEEK_HARNESS_USER_LEAD: &str =
    "Generate the session title from this JSON array of human messages:";

static TITLE_TEMPLATES: &[TitleTemplate] = &[TitleTemplate {
    name: "deepseek_harness",
    detect: detect_title,
    accepts: None,
    first_message: first_message_title,
    output: TitleOutput::Plain,
}];

fn detect_title(_req: &MessagesRequest, system: &str) -> bool {
    system.starts_with(DEEPSEEK_HARNESS_TITLE_SYSTEM)
}

/// user 是 `引导语 + [{"seq":N,"text":"…"}, …]`,第一条消息 = 各元素文本按序拼接。
/// 引导语对不上、JSON 解析失败、或有元素取不到文本 → 不改写。
fn first_message_title(req: &MessagesRequest) -> Option<String> {
    let text = all_user_text(req);
    let array = text
        .trim_start()
        .strip_prefix(DEEPSEEK_HARNESS_USER_LEAD)?
        .trim();
    let entries: Vec<Value> = serde_json::from_str(array).ok()?;
    if entries.is_empty() {
        return None;
    }
    entries
        .iter()
        .map(|entry| {
            let object = entry.as_object()?;
            // 线上样本字段是 `text`;`message` / `content` 是同族模板的常见别名,只在这三个里取。
            ["text", "message", "content"]
                .iter()
                .find_map(|field| object.get(*field).and_then(Value::as_str))
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        })
        .collect::<Option<Vec<_>>>()
        .map(|messages| messages.join("\n\n"))
}

/// DeepSeek Harness 专属的 system 清理规则。
const DEEPSEEK_HARNESS_RULES: &[StaticRule] = &[(
    "model_identity_coding_agent",
    r"(?im)^You are a coding agent powered by the [^\n]* model\.(?:\n|$)",
    "",
)];

/// 第 9 环:公共链的 DeepSeek Harness 判据(system 开头)。
pub(super) fn ring(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    gw_core::clients::matches(ClientKind::DeepSeekHarness, signals)
}

/// DeepSeek Harness 的工具形状签名(→ DeepSeekHarness)。
static DEEPSEEK_HARNESS: &[Signature] = &[
    sig("read", &["file_path", "limit", "offset"]),
    sig(
        "edit",
        &[
            "file_path",
            "justification",
            "new_string",
            "old_string",
            "replace_all",
            "sandbox_permissions",
        ],
    ),
    sig(
        "write",
        &["content", "file_path", "justification", "sandbox_permissions"],
    ),
    sig(
        "pwsh",
        &[
            "command",
            "description",
            "justification",
            "run_in_background",
            "sandbox_permissions",
            "timeoutMs",
            "workdir",
        ],
    ),
    sig("glob", &["path", "pattern"]),
    sig("grep", &["include", "path", "pattern"]),
    sig("job_kill", &["job_id", "reason"]),
    // 空参数签名：计入分母、不计入命中数（证据太弱）。
    sig("job_list", &[]),
    sig("job_output", &["job_id", "timeout_ms", "wait"]),
    sig("present", &["files"]),
    sig("read_image", &["file_path"]),
    sig("create_goal", &["max_goal_rounds", "objective"]),
    // 空参数签名：计入分母、不计入命中数（证据太弱）。
    sig("get_goal", &[]),
    sig(
        "update_goal",
        &[
            "action",
            "blocked_reason",
            "goal_id",
            "max_goal_rounds",
            "objective",
            "revision",
        ],
    ),
    sig("ask_user_question", &["questions"]),
    sig("skill", &["name"]),
    sig("web_fetch", &["url"]),
    sig("web_search", &["queries"]),
    sig("workflow", &["args", "meta", "run_in_background", "script"]),
    sig("todo_write", &["todos"]),
    // 空参数签名：计入分母、不计入命中数（证据太弱）。
    sig("list_agents", &[]),
    sig("list_subagent_models", &["model", "provider"]),
];

static SIGNATURES: &[&[Signature]] = &[DEEPSEEK_HARNESS];

/// 多个客户端工具对应同一个原生工具时的优先顺序。
const DIRECT_TOOL_PRIORITY: &[&str] = &[
    "read",
    "read_image",
    "write",
    "edit",
    "bash",
    "ops_bash",
    "web_fetch",
    "subagent",
];

/// DeepSeek Harness 的工具方言:客户端工具名 → 能力。
fn deepseek_dialect(name: &str) -> Option<Capability> {
    use Capability::*;
    Some(match name {
        "read" | "read_image" => Read,
        "write" => Write,
        "edit" => Edit,
        "bash" | "ops_bash" => Shell,
        "web_fetch" => WebFetch,
        "web_search" => WebSearch,
        "glob" => Glob,
        "grep" => Grep,
        "subagent" => Agent,
        // pwsh 是 PowerShell，subagent_fork 还要求继承历史，均保留客户端语义走延迟资源。
        _ => return None,
    })
}
