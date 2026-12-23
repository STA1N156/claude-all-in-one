//! OpenCode 的翻译器。

use gw_core::clients::{ClientKind, ClientSignals};

use super::{sig, AdapterClient, Capability, ClientTranslator, Signature, TitleTemplate};
use crate::anthropic_types::MessagesRequest;
use crate::client_adapter::title::{user_texts, TitleOutput};

pub(crate) struct OpenCode;

impl ClientTranslator for OpenCode {
    fn client(&self) -> AdapterClient {
        AdapterClient::OpenCode
    }

    fn name(&self) -> &'static str {
        "opencode"
    }

    fn tool_signatures(&self) -> &'static [&'static [Signature]] {
        SIGNATURES
    }
    fn dialect(&self, tool_name: &str) -> Option<Capability> {
        open_dialect(tool_name)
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

/// OpenCode 新版(12 月)标题提示词的开头。
const OPENCODE_TITLE_SYSTEM: &str =
    "You name conversations so the user can find them later in a list of past sessions.";
/// OpenCode 旧版标题提示词的开头。
const OPENCODE_LEGACY_TITLE_SYSTEM: &str = "You are a title generator";
const MESSAGE_OPEN: &str = "<message>";
const MESSAGE_CLOSE: &str = "</message>";
/// OpenCode 旧版在消息前加的引导语。
const LEGACY_LEAD: &str = "Generate a title for this conversation:";

/// OpenCode 的标题模板:新版在前、旧版在后。
static TITLE_TEMPLATES: &[TitleTemplate] = &[
    TitleTemplate {
        name: "opencode_new",
        detect: detect_new,
        accepts: None,
        first_message: first_message_new,
        output: TitleOutput::Plain,
    },
    TitleTemplate {
        name: "opencode_legacy",
        detect: detect_legacy,
        accepts: None,
        first_message: first_message_legacy,
        output: TitleOutput::Plain,
    },
];

fn detect_new(_req: &MessagesRequest, system: &str) -> bool {
    system.starts_with(OPENCODE_TITLE_SYSTEM)
}

fn detect_legacy(_req: &MessagesRequest, system: &str) -> bool {
    system.starts_with(OPENCODE_LEGACY_TITLE_SYSTEM)
}

fn first_message_new(req: &MessagesRequest) -> Option<String> {
    Some(user_texts(req, unwrap_message_tag))
}

fn first_message_legacy(req: &MessagesRequest) -> Option<String> {
    Some(user_texts(req, strip_legacy_lead))
}

/// 取 `<message>` 与最后一个 `</message>` 之间的正文;没有这对标签就原样返回。
fn unwrap_message_tag(text: &str) -> &str {
    let Some(start) = text.find(MESSAGE_OPEN) else {
        return text;
    };
    let body = &text[start + MESSAGE_OPEN.len()..];
    match body.rfind(MESSAGE_CLOSE) {
        Some(end) => &body[..end],
        None => body,
    }
}

/// 去掉 OpenCode 旧版的引导语;没有就原样返回。
fn strip_legacy_lead(text: &str) -> &str {
    text.trim_start().strip_prefix(LEGACY_LEAD).unwrap_or(text)
}

/// OpenCode 内置子代理的 system 提示词第一整句(精确开头,大小写敏感)。
///
/// 出处:anomalyco/opencode(原 sst/opencode)`packages/opencode/src/agent/prompt/explore.txt`
/// 第一行,自 fed47764(2025-12-15)到 TS 版最后一次提交 fc7e4cf(2026-07-21)未变。
/// 内置子代理只有两个:explore 带自己的提示词;general 没有 `prompt` 字段
/// (`packages/opencode/src/agent/agent.ts`),沿用主对话提示词,已被公共层
/// `OPENCODE_PREFIXES` 识别,这里不重复。隐藏的 primary 代理里,title 走标题模板,
/// compaction 见 [`OPENCODE_COMPACTION_PROMPT_PREFIXES`],summary 尚未接。
pub(crate) const OPENCODE_SUBAGENT_PROMPT_PREFIXES: [&str; 1] = [
    "You are a file search specialist. You excel at thoroughly navigating and exploring codebases.",
];

/// OpenCode 1.x 压缩会话(compaction 代理)的 system 提示词第一整句(精确开头,大小写敏感)。
///
/// 1.x 压缩时不带主对话提示词,system 只有这段模板,tools 为空,所以公共层 `OPENCODE_PREFIXES`
/// 认不出;认不出就被拒,用户的会话到了上下文上限却压不了,等于整条会话不能再用。
/// 出处:anomalyco/opencode `packages/opencode/src/agent/prompt/compaction.txt`。收两代:
/// 1. 574b2c2(2026-04-23)起,到 TS 版最后一次提交 fc7e4cf 与 2.x 早期
///    `packages/core/src/plugin/agent.ts` 的 `PROMPT_COMPACTION`(至 2026-09-02)一致;
/// 2. 1.x 后续发行版在用,主线上已查不到,分支仓库保留的 `compaction.txt` 与 2026-12-21 线上
///    样本逐字节一致(整段 sha256 相同),请求形态是「无工具 + 整段历史压平成 1 条 user」。
///
/// **故意不收**更早的一代(fed4776,2025-12-15 起):开头是
/// `You are a helpful AI assistant tasked with summarizing conversations.`,十个词的通用摘要提示词,
/// 随手写的批量摘要脚本就能撞上,老版 Claude Code 的压缩提示词也是这一句,线上也没见到样本。
///
/// 2.x 自 8fc93e6(2026-09-02)起压缩沿用主对话的 system 和工具,由公共层直接认出,不走这里。
pub(crate) const OPENCODE_COMPACTION_PROMPT_PREFIXES: [&str; 2] = [
    "You are an anchored context summarization assistant for coding sessions.",
    "You are a context summarization agent. You are given a conversation between a user and an agent.",
];

/// OpenCode 内置工具名(大小写敏感)。判据是「tools 非空且每个工具名都在集合内」。
///
/// 出处:anomalyco/opencode `packages/opencode/src/tool/registry.ts`(TS 版,至 fc7e4cf)与
/// `packages/core/src/tool/plugin/*.ts` 的 `export const name`(dev 分支 2.x)。
/// shell / bash:TS 版 `tool/shell/id.ts` 把对外工具名固定为 `bash`(注释写明 2.0 才改名),
/// 2.x `tool/plugin/shell.ts` 已是 `shell`,两个都要认。
const OPENCODE_BUILTIN_TOOL_NAMES: [&str; 29] = [
    // 两代都有的核心工具
    "read",
    "write",
    "edit",
    "glob",
    "grep",
    "webfetch",
    "websearch",
    "skill",
    "question",
    "patch",
    // shell 工具的两代命名
    "bash",
    "shell",
    // TS 版(至 fc7e4cf)
    "task",
    "todowrite",
    "todoread",
    "list",
    "invalid",
    "codesearch",
    "batch",
    "lsp",
    "plan_exit",
    "apply_patch",
    // 2.x(dev)
    "subagent",
    "wait",
    "cancel",
    "classify",
    "generate_image",
    "generate_video",
    "request_secret",
];

/// 第 8 环:公共链的 OpenCode 判据(system 开头)。
pub(super) fn ring_common(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    gw_core::clients::matches(ClientKind::OpenCode, signals)
}

/// OpenCode 内置子代理:system 以某个内置子代理提示词的精确开头起始,且 tools 非空、
/// 每个工具名都是 OpenCode 内置工具名。两条同时满足才认;任何一条不满足维持 Unknown,照旧被拒。
/// 白名单口径不放宽:只多认「精确开头 + 全内置工具面」这一种形态。
pub(super) fn ring_subagent(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    let system = signals.system_text.trim_start();
    if !OPENCODE_SUBAGENT_PROMPT_PREFIXES
        .iter()
        .any(|prefix| system.starts_with(prefix))
    {
        return false;
    }
    !signals.tool_names.is_empty()
        && signals
            .tool_names
            .iter()
            .all(|name| OPENCODE_BUILTIN_TOOL_NAMES.contains(name))
}

/// OpenCode 压缩会话:system 以压缩模板的精确开头起始,且不带任何工具。两条同时满足才认。
/// 白名单口径不放宽:带了工具的、开头差一个词的,维持 Unknown,照旧被拒。
pub(super) fn ring_compaction(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    if !signals.tool_names.is_empty() {
        return false;
    }
    let system = signals.system_text.trim_start();
    OPENCODE_COMPACTION_PROMPT_PREFIXES
        .iter()
        .any(|prefix| system.starts_with(prefix))
}

/// OpenCode 2.x 的工具形状签名(→ OpenCode)。
static OPENCODE_2X: &[Signature] = &[
    sig("edit", &["newString", "oldString", "path", "replaceAll"]),
    sig("glob", &["hidden", "limit", "path", "pattern"]),
    sig(
        "grep",
        &["caseSensitive", "include", "limit", "literal", "path", "pattern"],
    ),
    sig("question", &["questions"]),
    sig("read", &["limit", "offset", "path"]),
    sig("shell", &["background", "command", "timeout", "workdir"]),
    sig("skill", &["id"]),
    sig("webfetch", &["format", "timeout", "url"]),
    sig("websearch", &["query"]),
    sig("write", &["content", "path"]),
    sig("execute", &["code"]),
    sig(
        "subagent",
        &["agent", "description", "model", "prompt", "sessionID"],
    ),
    sig("todowrite", &["todos"]),
];

/// OpenCode 1.x（→ OpenCode）。
/// OpenCode 1.x 的工具形状签名(→ OpenCode)。
static OPENCODE_1X: &[Signature] = &[
    sig("bash", &["command", "timeout", "workdir"]),
    sig("edit", &["filePath", "newString", "oldString", "replaceAll"]),
    sig("read", &["filePath", "limit", "offset"]),
    sig("write", &["content", "filePath"]),
    sig("glob", &["path", "pattern"]),
    sig("grep", &["include", "path", "pattern"]),
    sig("skill", &["name"]),
    sig(
        "task",
        &["command", "description", "prompt", "subagent_type", "task_id"],
    ),
    sig("todowrite", &["todos"]),
    sig("webfetch", &["format", "timeout", "url"]),
    sig("question", &["questions"]),
];

static SIGNATURES: &[&[Signature]] = &[OPENCODE_2X, OPENCODE_1X];

/// 多个客户端工具对应同一个原生工具时的优先顺序。
const DIRECT_TOOL_PRIORITY: &[&str] = &[
    "bash",
    "shell",
    "read",
    "read_file",
    "write",
    "write_file",
    "edit",
    "edit_file",
    "task",
    "agent",
    "webfetch",
    "web_fetch",
];

/// OpenCode 的工具方言:客户端工具名 → 能力。
pub(super) fn open_dialect(name: &str) -> Option<Capability> {
    use Capability::*;
    Some(match name {
        "bash" | "shell" => Shell,
        "read" | "read_file" => Read,
        "write" | "write_file" => Write,
        "edit" | "edit_file" => Edit,
        "multiedit" => MultiEdit,
        "task" | "agent" => Agent,
        "webfetch" | "web_fetch" => WebFetch,
        "websearch" | "web_search" => WebSearch,
        "grep" => Grep,
        "glob" => Glob,
        "list" | "ls" => List,
        "append" => Append,
        "skill" => Skill,
        _ => return None,
    })
}
