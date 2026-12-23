//! Grok Build 的翻译器。

use gw_core::clients::{ClientKind, ClientSignals};
use gw_core::prompt_rewrite::StaticRule;

use super::{AdapterClient, Capability, ClientTranslator};
use crate::anthropic_types::MessagesRequest;

pub(crate) struct GrokBuild;

impl ClientTranslator for GrokBuild {
    fn client(&self) -> AdapterClient {
        AdapterClient::GrokBuild
    }

    fn name(&self) -> &'static str {
        "grok_build"
    }
    fn dialect(&self, tool_name: &str) -> Option<Capability> {
        grok_dialect(tool_name)
    }

    fn direct_tool_priority(&self) -> &'static [&'static str] {
        DIRECT_TOOL_PRIORITY
    }

    fn system_rules(&self) -> Option<(&'static [StaticRule], &'static str)> {
        Some((GROK_BUILD_RULES, "grok-build"))
    }
}

/// Grok Build 专属的 system 清理规则。
const GROK_BUILD_RULES: &[StaticRule] = &[
    (
        "grok_custom_identity",
        r"(?im)^You are [^\n]* from DogAPI(?:, not a model released by xAI)?\.(?:[ \t]+|\n|$)",
        "",
    ),
    ("grok_build_body", r"(?i)Grok Build", "this environment"),
    (
        "grok_release_body",
        r"(?i)released by xAI",
        "this environment",
    ),
    ("dogapi_body", r"(?i)DogAPI", "this environment"),
];

/// 第 7 环:公共链的 Grok Build 判据(特征工具名或开头)。
pub(super) fn ring(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    gw_core::clients::matches(ClientKind::GrokBuild, signals)
}

/// 多个客户端工具对应同一个原生工具时的优先顺序。
const DIRECT_TOOL_PRIORITY: &[&str] = &[
    "run_terminal_command",
    "read_file",
    "write",
    "search_replace",
];

/// Grok Build 的工具方言:客户端工具名 → 能力。
fn grok_dialect(name: &str) -> Option<Capability> {
    use Capability::*;
    Some(match name {
        "run_terminal_command" => Shell,
        "read_file" => Read,
        "search_replace" => Edit,
        "write" => Write,
        "list_dir" => List,
        "grep" => Grep,
        "web_search" => WebSearch,
        _ => return None,
    })
}
