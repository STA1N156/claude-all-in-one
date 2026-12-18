//! Kiro 目标客户端适配层：账号模式、来源客户端识别、白名单与双向工具翻译。
//!
//! `legacy` 完全不进入本模块的改写路径；`kiro_ide` / `kiro_cli` 共用账号开关
//! `extra.kiro_system_mode`，只替换发给上游的画像，原始请求仍负责会话身份与亲和计算。
//! 合法 `ksk_` 凭据强制进入独立 CLI 3.9.0 API Key 画像，旧 mode 标签只告警不生效。

#[cfg(test)]
mod golden_tests;
#[cfg(test)]
mod integration_tests;
pub(crate) mod loaded_cache;
mod profile;
mod tools;

pub use profile::{
    rewrite_client_system_for_client, sanitize_tool_description_for_client,
    sanitize_tool_schema_descriptions_for_client, sanitize_user_reminders_for_client,
    text_user_turn_count, user_turn_count, IdeVersion, ProfileOptions, ProfileRender,
};
pub use tools::{DeferredResource, NativeToolAction, ToolRestorer, ToolTranslator};

use gw_core::account::Account;
use gw_core::clients::{recognize, ClientKind, ClientSignals};
use serde_json::Value;

use crate::anthropic_types::MessagesRequest;

const CHATBOX_AGENT_PREFIX: &str = "You are Chatbox agent, running inside the Chatbox client.";
const CHATBOX_RUNTIME_MARKER: &str = "out-of-band runtime metadata from Chatbox";
const CHATBOX_SIGNATURE_TOOLS: [&str; 5] = [
    "knowledge_base",
    "parse_link",
    "search_conversation_history",
    "create_download",
    "chatbox_cli",
];

/// 目标客户端档案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KiroSystemMode {
    Legacy,
    KiroIde,
    KiroCli,
    KiroCliApiKey,
}

impl KiroSystemMode {
    /// 现代协议端点（`auto` / `generate` / `responses`）缺省默认开启 `kiro_ide`；
    /// 老端点（缺省 `runtime` / `q` / `q-rest`）缺省保持 `legacy`；显式配置优先。
    pub fn for_account(account: &Account) -> Self {
        if crate::machine_id::is_api_key_credential(account) {
            crate::cli_api_key::warn_system_mode_conflict(account);
            return Self::KiroCliApiKey;
        }
        match account.extra_str("kiro_system_mode").map(str::trim) {
            Some("kiro_ide") => Self::KiroIde,
            Some("kiro_cli") => Self::KiroCli,
            Some("legacy") => Self::Legacy,
            _ => {
                if crate::endpoint::feature_endpoint(account).is_some() {
                    Self::KiroIde
                } else {
                    Self::Legacy
                }
            }
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::KiroIde => "kiro_ide",
            Self::KiroCli => "kiro_cli",
            Self::KiroCliApiKey => "kiro_cli_api_key",
        }
    }

    pub fn origin(self) -> &'static str {
        match self {
            Self::KiroCli | Self::KiroCliApiKey => "KIRO_CLI",
            Self::Legacy | Self::KiroIde => "AI_EDITOR",
        }
    }

    pub fn is_cli_api_key(self) -> bool {
        self == Self::KiroCliApiKey
    }
}

/// 适配层支持的来源客户端。与公共识别层分开，是因为公共层把 Claude Code 与 Agent SDK
/// 合并统计，而工具方言和白名单需要把二者分开；TraeCode、ZCode 则尚未进入公共识别链。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdapterClient {
    ClaudeCode,
    ClaudeAgentSdk,
    OpenCode,
    TraeCode,
    ZCode,
    GrokBuild,
    Pi,
    DeepSeekHarness,
    Chatbox,
    Unknown,
}

impl AdapterClient {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::ClaudeAgentSdk => "claude_agent_sdk",
            Self::OpenCode => "opencode",
            Self::TraeCode => "traecode",
            Self::ZCode => "zcode",
            Self::GrokBuild => "grok_build",
            Self::Pi => "pi",
            Self::DeepSeekHarness => "deepseek_harness",
            Self::Chatbox => "chatbox",
            Self::Unknown => "fallback",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "claude_code" => Some(Self::ClaudeCode),
            "claude_agent_sdk" => Some(Self::ClaudeAgentSdk),
            "opencode" => Some(Self::OpenCode),
            "traecode" => Some(Self::TraeCode),
            "zcode" => Some(Self::ZCode),
            "grok_build" => Some(Self::GrokBuild),
            "pi" => Some(Self::Pi),
            "deepseek_harness" => Some(Self::DeepSeekHarness),
            "chatbox" => Some(Self::Chatbox),
            _ => None,
        }
    }
}

/// 默认白名单常量；账号可用 `kiro_client_allowlist` 缩减或恢复其中的项目。
pub const SUPPORTED_CLIENTS: &[&str] = &[
    "claude_code",
    "claude_agent_sdk",
    "opencode",
    "traecode",
    "zcode",
    "grok_build",
    "pi",
    "deepseek_harness",
    "chatbox",
];
pub const CLIENT_ALLOWLIST_KEY: &str = "kiro_client_allowlist";
pub const ALLOW_PLAIN_CHAT_KEY: &str = "kiro_allow_plain_chat";
pub const DROP_SYSTEM_ON_IDENTITY_LEAK_KEY: &str = "kiro_drop_system_on_identity_leak";

/// 一次转换所需的账号画像与来源客户端。识别只读原始 `MessagesRequest`。
#[derive(Debug, Clone)]
pub struct AdapterContext {
    pub client: AdapterClient,
    pub profile: Option<ProfileOptions>,
    record_session_context: bool,
}

impl AdapterContext {
    pub fn for_account(
        account: &Account,
        body: &Value,
        req: &MessagesRequest,
    ) -> Result<Self, String> {
        let mode = KiroSystemMode::for_account(account);
        let client = recognize_client(req);
        if mode != KiroSystemMode::Legacy {
            authorize(account, mode, client, req)?;
        }
        let profile = (mode != KiroSystemMode::Legacy)
            .then(|| ProfileOptions::for_account(account, body, mode));
        Ok(Self {
            client,
            profile,
            record_session_context: true,
        })
    }

    /// 请求日志副本复用已记录的模型轮次，但不改变实际会话状态。
    pub fn read_only(mut self) -> Self {
        self.record_session_context = false;
        self
    }

    pub fn records_session_context(&self) -> bool {
        self.record_session_context
    }
}

/// 识别原始客户端，优先复用公共责任链；新增判据只在本适配层生效。
pub fn recognize_client(req: &MessagesRequest) -> AdapterClient {
    let system_text = req
        .system
        .as_ref()
        .map(|blocks| {
            blocks
                .iter()
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let trimmed = system_text.trim_start();
    if trimmed.starts_with("You are a Claude agent, built on Anthropic's Claude Agent SDK.")
        || trimmed.starts_with("You are a Claude agent, built on Anthropic’s Claude Agent SDK.")
    {
        return AdapterClient::ClaudeAgentSdk;
    }
    if trimmed.starts_with("You are an agent for Claude Code.") {
        return AdapterClient::ClaudeCode;
    }
    if trimmed.starts_with("You are an interactive agent in TraeCode")
        || trimmed.starts_with("You are TraeCode")
    {
        return AdapterClient::TraeCode;
    }
    if trimmed.starts_with("You are ZCode") {
        return AdapterClient::ZCode;
    }
    let signals = ClientSignals {
        system_text,
        tool_names: req
            .tools
            .iter()
            .flatten()
            .map(|t| t.name.as_str())
            .collect(),
        developer_before_first_assistant: req
            .messages
            .iter()
            .take_while(|m| m.role != "assistant")
            .any(|m| m.role == "developer"),
    };
    match recognize(&signals) {
        ClientKind::ClaudeCode => AdapterClient::ClaudeCode,
        ClientKind::OpenCode => AdapterClient::OpenCode,
        ClientKind::GrokBuild => AdapterClient::GrokBuild,
        ClientKind::DeveloperRole => AdapterClient::Pi,
        ClientKind::DeepSeekHarness => AdapterClient::DeepSeekHarness,
        ClientKind::Fallback if is_chatbox(&signals) => AdapterClient::Chatbox,
        _ => AdapterClient::Unknown,
    }
}

fn is_chatbox(signals: &ClientSignals) -> bool {
    if signals
        .system_text
        .trim_start()
        .starts_with(CHATBOX_AGENT_PREFIX)
        || signals.system_text.contains(CHATBOX_RUNTIME_MARKER)
    {
        return true;
    }
    CHATBOX_SIGNATURE_TOOLS
        .iter()
        .filter(|name| signals.tool_names.iter().any(|tool| tool == *name))
        .count()
        >= 2
}

fn authorize(
    account: &Account,
    mode: KiroSystemMode,
    client: AdapterClient,
    req: &MessagesRequest,
) -> Result<(), String> {
    let no_tools = req.tools.as_ref().is_none_or(|tools| tools.is_empty());
    let no_system = req
        .system
        .as_ref()
        .is_none_or(|blocks| blocks.iter().all(|block| block.text.trim().is_empty()));
    let allow_plain = account
        .extra
        .get(ALLOW_PLAIN_CHAT_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if no_tools && no_system && allow_plain {
        return Ok(());
    }
    if client == AdapterClient::Unknown {
        return Err(rejection(mode, client, "无法识别来源客户端"));
    }
    if !allowed_clients(account).contains(&client.as_str()) {
        return Err(rejection(mode, client, "不在账号白名单内"));
    }
    Ok(())
}

fn rejection(mode: KiroSystemMode, client: AdapterClient, reason: &str) -> String {
    format!(
        "Kiro 客户端适配模式 {} 拒绝请求：{}（识别结果 {}）。支持列表为 {}；可调整账号 extra.{}，或改回 legacy",
        mode.as_str(),
        reason,
        client.as_str(),
        SUPPORTED_CLIENTS.join("、"),
        CLIENT_ALLOWLIST_KEY,
    )
}

/// 读取账号覆盖。缺省是 [`SUPPORTED_CLIENTS`]；JSON 数组或逗号分隔字符串均可。
/// 未识别名称会忽略，空数组因此表示「全部拒绝」；`fallback` 永远不能绕过识别要求。
fn allowed_clients(account: &Account) -> Vec<&'static str> {
    let Some(raw) = account.extra.get(CLIENT_ALLOWLIST_KEY) else {
        return SUPPORTED_CLIENTS.to_vec();
    };
    let names: Vec<String> = match raw {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        Value::String(text) => text
            .split([',', ';', ' ', '\n', '\t'])
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    names
        .iter()
        .filter_map(|name| AdapterClient::from_name(name).map(|client| client.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic_types::{Message, SystemMessage};
    use serde_json::json;

    fn request(
        system: Option<&str>,
        tools: Option<Vec<crate::anthropic_types::Tool>>,
    ) -> MessagesRequest {
        MessagesRequest {
            model: "claude-opus-5-5".into(),
            max_tokens: 128,
            messages: vec![Message {
                role: "user".into(),
                content: json!("hi"),
            }],
            stream: false,
            system: system.map(|text| vec![SystemMessage { text: text.into() }]),
            tools,
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: None,
            context_management: None,
        }
    }

    fn account(mode: &str) -> Account {
        Account {
            account_id: "a".into(),
            provider: "kiro".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: json!({"kiro_system_mode": mode})
                .as_object()
                .unwrap()
                .clone()
                .into_iter()
                .collect(),
        }
    }

    #[test]
    fn 识别五类来源并保留公共claude判据() {
        let cases = [
            (
                "You are Claude Code, Anthropic's official CLI for Claude.",
                AdapterClient::ClaudeCode,
            ),
            (
                "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
                AdapterClient::ClaudeAgentSdk,
            ),
            (
                "You are OpenCode, an interactive CLI",
                AdapterClient::OpenCode,
            ),
            (
                "You are an interactive agent in TraeCode, a coding assistant.",
                AdapterClient::TraeCode,
            ),
            (
                "You are ZCode, an interactive coding agent",
                AdapterClient::ZCode,
            ),
        ];
        for (system, expected) in cases {
            assert_eq!(
                recognize_client(&request(Some(system), None)),
                expected,
                "{system}"
            );
        }
        assert_eq!(
            recognize_client(&request(Some("You are ZCode."), None)),
            AdapterClient::ZCode
        );
        assert_eq!(
            recognize_client(&request(Some("You are Grok released by xAI"), None)),
            AdapterClient::GrokBuild
        );
    }

    #[test]
    fn 白名单拒绝未知和被账号排除的客户端() {
        let mut account = account("kiro_ide");
        let unknown = AdapterContext::for_account(
            &account,
            &json!({}),
            &request(Some("An unrecognized custom client prompt"), None),
        );
        assert!(unknown.unwrap_err().contains("无法识别"));

        account
            .extra
            .insert(CLIENT_ALLOWLIST_KEY.into(), json!(["claude_code"]));
        let excluded = AdapterContext::for_account(
            &account,
            &json!({}),
            &request(Some("You are ZCode, an interactive agent"), None),
        );
        assert!(excluded.unwrap_err().contains("不在账号白名单"));
        assert!(AdapterContext::for_account(
            &account,
            &json!({}),
            &request(
                Some("You are Claude Code, Anthropic's official CLI for Claude."),
                None
            ),
        )
        .is_ok());
    }

    #[test]
    fn 新增四类真实布局均可识别且账号白名单可独立关闭() {
        let cases = [
            (
                include_str!("data/client_grok_build.json"),
                AdapterClient::GrokBuild,
            ),
            (include_str!("data/client_pi.json"), AdapterClient::Pi),
            (
                include_str!("data/client_deepseek_harness.json"),
                AdapterClient::DeepSeekHarness,
            ),
            (
                include_str!("data/client_chatbox.json"),
                AdapterClient::Chatbox,
            ),
        ];
        for (raw, expected) in cases {
            let body: Value = serde_json::from_str(raw).unwrap();
            let req: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
            assert_eq!(recognize_client(&req), expected, "{}", expected.as_str());
            let account = account("kiro_ide");
            assert!(
                AdapterContext::for_account(&account, &body, &req).is_ok(),
                "默认白名单应放行 {}",
                expected.as_str()
            );

            let mut excluded = account;
            excluded
                .extra
                .insert(CLIENT_ALLOWLIST_KEY.into(), json!(["claude_code"]));
            let error = AdapterContext::for_account(&excluded, &body, &req).unwrap_err();
            assert!(error.contains("不在账号白名单"), "{error}");
            assert!(error.contains(expected.as_str()), "{error}");
        }

        let mut plain: Value =
            serde_json::from_str(include_str!("data/client_chatbox.json")).unwrap();
        plain.as_object_mut().unwrap().remove("tools");
        plain["messages"] = json!([{"role":"user","content":"hello"}]);
        let req: MessagesRequest = serde_json::from_value(plain.clone()).unwrap();
        assert_eq!(recognize_client(&req), AdapterClient::Chatbox);
        assert!(AdapterContext::for_account(&account("kiro_ide"), &plain, &req).is_ok());
    }

    #[test]
    fn chatbox判据仅属kiro适配层且工具组合至少两个独有名() {
        let from_tools = |names: &[&str]| {
            let tools: Vec<Value> = names
                .iter()
                .map(|name| json!({"name":name,"description":"","input_schema":{"type":"object"}}))
                .collect();
            let body = json!({"model":"claude-opus-5-5","max_tokens":128,"messages":[{"role":"user","content":"hi"}],"tools":tools});
            assert_eq!(
                recognize(&ClientSignals::from_body(&body)),
                ClientKind::Fallback,
                "公共识别链不得识别 Chatbox"
            );
            let req: MessagesRequest = serde_json::from_value(body).unwrap();
            recognize_client(&req)
        };
        assert_eq!(
            from_tools(&["knowledge_base", "parse_link"]),
            AdapterClient::Chatbox
        );
        assert_eq!(
            from_tools(&[
                "tool_search",
                "tool_inspect",
                "tool_invoke",
                "knowledge_base",
                "browser",
                "web_search",
            ]),
            AdapterClient::Unknown
        );
        assert_eq!(
            from_tools(&[
                "tool_search",
                "tool_inspect",
                "tool_invoke",
                "knowledge_base",
                "create_download",
            ]),
            AdapterClient::Chatbox
        );

        for system in [CHATBOX_AGENT_PREFIX, CHATBOX_RUNTIME_MARKER] {
            let req = request(Some(system), None);
            assert_eq!(recognize_client(&req), AdapterClient::Chatbox);
            let body = json!({"system":system,"messages":[]});
            assert_eq!(
                recognize(&ClientSignals::from_body(&body)),
                ClientKind::Fallback
            );
        }
        let unknown = request(Some("You are a helpful assistant."), None);
        assert_eq!(recognize_client(&unknown), AdapterClient::Unknown);
        assert!(
            AdapterContext::for_account(&account("kiro_ide"), &json!({}), &unknown,)
                .unwrap_err()
                .contains("无法识别")
        );
    }

    #[test]
    fn 纯对话默认放行且可用账号开关拒绝() {
        let mut acct = account("kiro_cli");
        let req = request(None, None);
        assert!(AdapterContext::for_account(&acct, &json!({}), &req).is_ok());
        acct.extra.insert(ALLOW_PLAIN_CHAT_KEY.into(), json!(false));
        assert!(AdapterContext::for_account(&acct, &json!({}), &req).is_err());

        let with_system = request(
            Some("You are Claude Code, Anthropic's official CLI for Claude."),
            None,
        );
        let legacy = account("legacy");
        assert!(AdapterContext::for_account(&legacy, &json!({}), &with_system).is_ok());
    }
}
