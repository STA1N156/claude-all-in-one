//! pi 的翻译器。
//!
//! # pi 的提示词放在哪,取决于模型
//!
//! - 走 developer 角色的模型(OpenAI 兼容口的推理模型,如 kimi):没有顶层 system,提示词在
//!   第一条 assistant 之前的 developer 消息里 —— 公共链的 developer 角色判据认它;
//! - 走 Anthropic 口的模型(Claude):**同一份提示词放进顶层 system**,没有 developer 消息。
//!   2026-12-21 之前只认前一种,pi 一用 Claude 模型就落到「无法识别来源客户端」被拒
//!   (线上实例:同一个用户同一分钟,kimi 39 次全过、sonnet 被拒)。
//!
//! 所以这里两条都认:顶层 system 以 pi 的身份句开头([`PI_SYSTEM_PREFIXES`]);用户把提示词
//! 整个换掉时,再靠内置工具的形状([`SIGNATURES`])兜一层。


use gw_core::clients::{ClientKind, ClientSignals};
use gw_core::prompt_rewrite::StaticRule;

use super::{sig, AdapterClient, Capability, ClientTranslator, Signature};
use crate::anthropic_types::MessagesRequest;

pub(crate) struct Pi;

impl ClientTranslator for Pi {
    fn client(&self) -> AdapterClient {
        AdapterClient::Pi
    }

    fn name(&self) -> &'static str {
        "pi"
    }

    fn tool_signatures(&self) -> &'static [&'static [Signature]] {
        SIGNATURES
    }

    fn tool_shape_required(&self) -> &'static [&'static str] {
        TOOL_SHAPE_REQUIRED
    }
    fn dialect(&self, tool_name: &str) -> Option<Capability> {
        pi_dialect(tool_name)
    }

    fn direct_tool_priority(&self) -> &'static [&'static str] {
        DIRECT_TOOL_PRIORITY
    }

    fn timeout_factor(&self) -> i64 {
        1000
    }

    fn system_rules(&self) -> Option<(&'static [StaticRule], &'static str)> {
        Some((PI_RULES, "pi"))
    }
}

/// pi 专属的 system 清理规则。
const PI_RULES: &[StaticRule] = &[
    ("pi_short", r"(?m)^You are pi[.,]?(?:[ \t]+|\n|$)", ""),
    (
        "pi_expert",
        r"(?m)^You are an expert coding assistant operating inside pi, a coding agent harness\.?(?:[ \t]+|\n|$)",
        "",
    ),
    (
        "pi_coding",
        r"(?m)^You are a coding assistant running inside pi, a coding agent harness\.?(?:[ \t]+|\n|$)",
        "",
    ),
    (
        "pi_harness_body",
        r"(?i)inside pi, a coding agent harness",
        "this environment",
    ),
];

/// pi 把提示词放进顶层 system 时的开头(见模块文档)。两句都是 pi 自带模板的身份句,
/// 与 [`PI_RULES`] 里去身份的那两条是同一批原文。
const PI_SYSTEM_PREFIXES: [&str; 2] = [
    "You are an expert coding assistant operating inside pi, a coding agent harness",
    "You are a coding assistant running inside pi, a coding agent harness",
];

/// pi 压缩会话 / 分支摘要用的 system 开头(精确开头,大小写敏感)。压缩时 pi 不带主对话提示词,
/// system 只有这段摘要模板,也不带工具,所以 [`PI_SYSTEM_PREFIXES`] 认不出。
///
/// 出处:earendil-works/pi `packages/coding-agent/src/core/compaction/utils.ts` 的
/// `SUMMARIZATION_SYSTEM_PROMPT`(2026-12-21 核对;`buildSummarizationContext` 只放这段 system
/// 加 1 条 user)。截到 `an AI` 为止:后面一个词不同版本写法不一(assistant / coding assistant)。
/// omp 是 pi 的分支,摘要模板另有一套,由 omp 自己的环认。
const PI_COMPACTION_SYSTEM_PREFIX: &str = "You are a context summarization assistant. Your task is to read a conversation between a user and an AI";

/// 第 6 环:公共链的 developer 角色判据(无 top-level system,首条 assistant 之前有 developer),
/// 或者顶层 system 以 pi 的身份句开头,或者是 pi 的压缩请求(摘要模板开头 + 无工具)。
pub(super) fn ring(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    if gw_core::clients::matches(ClientKind::DeveloperRole, signals) {
        return true;
    }
    let head = signals.system_text.trim_start();
    if PI_SYSTEM_PREFIXES.iter().any(|prefix| head.starts_with(prefix)) {
        return true;
    }
    signals.tool_names.is_empty() && head.starts_with(PI_COMPACTION_SYSTEM_PREFIX)
}

/// pi 四个内置工具的形状(2026-12-21 线上请求里的原样参数名;扩展工具各装各的,不收)。
///
/// `read` / `write` 与新一代 OpenCode 的签名相同,单凭这两个分不出两家 —— 公共口径要求
/// 命中数严格大于第二名且不少于 3,所以要靠 `bash` / `edit` 一起对上才认成 pi。
///
/// `read` / `bash` / `write` 的名字和参数名都很通用,随手写的脚本就能撞上三个;只有
/// `edit` 的 `edits` 数组是 pi 独有的形状,所以它必须在命中里([`TOOL_SHAPE_REQUIRED`])。
static SIGNATURES: &[&[Signature]] = &[&[
    sig("read", &["limit", "offset", "path"]),
    sig("bash", &["command", "timeout"]),
    sig("edit", &["edits", "path"]),
    sig("write", &["content", "path"]),
]];

/// 工具形状识别必须命中的工具:`edit[edits,path]`。没有它,只凭三个通用工具不认成 pi
/// (防批量口径:不给「read + bash + write」这种谁都能写出来的工具面开口子)。
const TOOL_SHAPE_REQUIRED: &[&str] = &["edit"];

/// 多个客户端工具对应同一个原生工具时的优先顺序。
const DIRECT_TOOL_PRIORITY: &[&str] =
    &["read", "Read", "write", "Write", "bash", "Bash"];

/// pi 的工具方言:客户端工具名 → 能力。
fn pi_dialect(name: &str) -> Option<Capability> {
    use Capability::*;
    Some(match name {
        "read" | "Read" => Read,
        "write" | "Write" => Write,
        "bash" | "Bash" => Shell,
        "grep" => Grep,
        "find" => Glob,
        "ls" => List,
        // edit/Edit 的 edits[] 与 PowerShell 不能无损塞进原生单点替换 / Bash，走延迟资源。
        _ => return None,
    })
}
