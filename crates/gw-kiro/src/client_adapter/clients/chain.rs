//! 识别链:有序的环,第一环认领即停。
//!
//! 顺序逐条保持改动前 `recognize_by_system` 的现状:
//! 1. Agent SDK 开头(两种撇号) → ClaudeAgentSdk
//! 2. `You are an agent for Claude Code.` 开头 → ClaudeCode
//! 3. TraeCode 两种开头 → TraeCode
//! 4. `You are ZCode` 开头 → ZCode
//! 5. 公共链 `is_claude_code` → ClaudeCode
//! 6. 公共链 `is_developer_role` → Pi
//! 7. 公共链 `is_grok_build` → GrokBuild
//! 8. 公共链 `is_opencode` → OpenCode
//! 9. 公共链 `is_deepseek_harness` → DeepSeekHarness
//! 10. 公共链 `is_copilot` → **认出但不支持,到此为止**(后面的环不再问)
//! 11. 公共链 `is_omp` → Omp
//! 12. Chatbox 判据 → Chatbox
//! 13. OpenCode 内置子代理判据 → OpenCode
//! 14. OpenCode 压缩会话判据(压缩模板开头 + 无工具) → OpenCode
//! 15. 都不认 → Unknown
//!
//! 第 5~11 环逐个问公共链的判据([`gw_core::clients::matches`]),公共链本身的顺序与
//! `recognize` 的行为一个字没动。

use gw_core::clients::{ClientKind, ClientSignals};

use super::{
    chatbox, claude_agent_sdk, claude_code, deepseek_harness, grok_build, omp, opencode, pi,
    traecode, zcode, AdapterClient,
};
use crate::anthropic_types::MessagesRequest;

/// 一环认领之后的结果。
#[derive(Debug, Clone, Copy)]
pub(crate) enum Claim {
    /// 认领为这家客户端。
    Client(AdapterClient),
    /// 认出但不支持,到此为止(后面的环不再问)。
    Stop,
}

/// 链上的一环:判据 + 认领结果。判据函数定义在那家自己的文件里。
pub(crate) struct Ring {
    pub(crate) matches: fn(&MessagesRequest, &ClientSignals) -> bool,
    pub(crate) claim: Claim,
}

/// 第 10 环:VS Code Copilot Chat —— 认出但不支持,到此为止。
fn is_copilot(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
    gw_core::clients::matches(ClientKind::Copilot, signals)
}

/// 识别链:顺序即优先级,第一环认领即停。
pub(crate) static CHAIN: &[Ring] = &[
    Ring {
        matches: claude_agent_sdk::ring,
        claim: Claim::Client(AdapterClient::ClaudeAgentSdk),
    },
    Ring {
        matches: claude_code::ring_agent_for_claude_code,
        claim: Claim::Client(AdapterClient::ClaudeCode),
    },
    Ring {
        matches: traecode::ring,
        claim: Claim::Client(AdapterClient::TraeCode),
    },
    Ring {
        matches: zcode::ring,
        claim: Claim::Client(AdapterClient::ZCode),
    },
    Ring {
        matches: claude_code::ring_common,
        claim: Claim::Client(AdapterClient::ClaudeCode),
    },
    Ring {
        matches: pi::ring,
        claim: Claim::Client(AdapterClient::Pi),
    },
    Ring {
        matches: grok_build::ring,
        claim: Claim::Client(AdapterClient::GrokBuild),
    },
    Ring {
        matches: opencode::ring_common,
        claim: Claim::Client(AdapterClient::OpenCode),
    },
    Ring {
        matches: deepseek_harness::ring,
        claim: Claim::Client(AdapterClient::DeepSeekHarness),
    },
    Ring {
        matches: is_copilot,
        claim: Claim::Stop,
    },
    Ring {
        matches: omp::ring,
        claim: Claim::Client(AdapterClient::Omp),
    },
    Ring {
        matches: chatbox::ring,
        claim: Claim::Client(AdapterClient::Chatbox),
    },
    Ring {
        matches: opencode::ring_subagent,
        claim: Claim::Client(AdapterClient::OpenCode),
    },
    Ring {
        matches: opencode::ring_compaction,
        claim: Claim::Client(AdapterClient::OpenCode),
    },
];

/// 沿链问「是不是你家的」,第一环认领即停;都不认是 `Unknown`。
pub(crate) fn recognize(req: &MessagesRequest, signals: &ClientSignals) -> AdapterClient {
    for ring in CHAIN {
        if (ring.matches)(req, signals) {
            return match ring.claim {
                Claim::Client(client) => client,
                Claim::Stop => AdapterClient::Unknown,
            };
        }
    }
    AdapterClient::Unknown
}
