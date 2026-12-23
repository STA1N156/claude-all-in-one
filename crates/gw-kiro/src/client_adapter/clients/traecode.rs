//! TraeCode 的翻译器。

use gw_core::clients::ClientSignals;

use super::{AdapterClient, Capability, ClientTranslator};
use crate::anthropic_types::MessagesRequest;

pub(crate) struct TraeCode;

impl ClientTranslator for TraeCode {
    fn client(&self) -> AdapterClient {
        AdapterClient::TraeCode
    }

    fn name(&self) -> &'static str {
        "traecode"
    }
    fn dialect(&self, tool_name: &str) -> Option<Capability> {
        trae_dialect(tool_name)
    }

    fn direct_tool_priority(&self) -> &'static [&'static str] {
        DIRECT_TOOL_PRIORITY
    }
}

/// 第 3 环:system 以 TraeCode 的两种开头之一起始。
pub(super) fn ring(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    let system = signals.system_text.trim_start();
    system.starts_with("You are an interactive agent in TraeCode")
        || system.starts_with("You are TraeCode")
}

/// 多个客户端工具对应同一个原生工具时的优先顺序。
const DIRECT_TOOL_PRIORITY: &[&str] = &[
    "Bash",
    "bash",
    "run_command",
    "execute_command",
    "Read",
    "read_file",
    "Write",
    "write_file",
    "Edit",
    "edit_file",
    "Agent",
    "Task",
    "WebFetch",
    "web_fetch",
];

/// TraeCode 的工具方言:Claude Code 的名字优先,再认它自己那套小写工具名。
fn trae_dialect(name: &str) -> Option<Capability> {
    super::claude_code::claude_dialect(name).or(match name {
        "run_command" | "execute_command" | "bash" => Some(Capability::Shell),
        "read_file" => Some(Capability::Read),
        "write_file" => Some(Capability::Write),
        "edit_file" => Some(Capability::Edit),
        "web_fetch" => Some(Capability::WebFetch),
        "web_search" => Some(Capability::WebSearch),
        _ => None,
    })
}
