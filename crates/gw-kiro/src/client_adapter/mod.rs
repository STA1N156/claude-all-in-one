//! Kiro 目标客户端适配层：账号模式、来源客户端识别、白名单与双向工具翻译。
//!
//! `legacy` 完全不进入本模块的改写路径；`kiro_ide` / `kiro_cli` 共用账号开关
//! `extra.kiro_system_mode`，只替换发给上游的画像，原始请求仍负责会话身份与亲和计算。
//! 合法 `ksk_` 凭据强制进入独立 CLI 3.9.0 API Key 画像，旧 mode 标签只告警不生效。

mod clients;

pub(crate) use clients::{translator_of, SystemHandling};
#[cfg(test)]
mod golden_tests;
#[cfg(test)]
mod integration_tests;
pub(crate) mod loaded_cache;
#[cfg(test)]
mod omp_tests;
#[cfg(test)]
mod opencode_compaction_tests;
#[cfg(test)]
mod pi_tests;
mod profile;
pub(crate) mod title;
mod tool_shape;
#[cfg(test)]
mod tool_shape_tests;
mod tools;
#[cfg(test)]
mod workspace_tests;

pub use profile::{
    rewrite_client_system_for_client, sanitize_tool_description_for_client,
    sanitize_tool_schema_descriptions_for_client, sanitize_user_reminders_for_client,
    text_user_turn_count, user_turn_count, IdeVersion, ProfileOptions, ProfileRender,
};
pub use tools::{DeferredResource, NativeToolAction, ToolRestorer, ToolTranslator};

use gw_core::account::Account;
use gw_core::clients::ClientSignals;
use serde_json::Value;

use crate::anthropic_types::MessagesRequest;

/// 明确不在白名单的客户端：system（trim_start 后）以这些开头之一起始时，一律不走工具形状识别，
/// 维持 Unknown。Kilo 是 OpenCode 衍生版，工具形状与 OpenCode 1.x 几乎相同；Cursor / Codex /
/// Copilot 的工具面同样与白名单客户端高度重合，靠工具形状会把它们误放进来。
const TOOL_SHAPE_EXCLUDED_SYSTEM_PREFIXES: [&str; 4] = [
    "You are Kilo",
    "You are Codex",
    // Cursor
    "You are an AI coding assistant, powered by",
    // VS Code Copilot Chat（与 gw-core clients.rs 的 COPILOT_PREFIX 同源）
    "You are an expert AI programming assistant, working with a user in the VS Code editor",
];

/// 目标客户端档案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KiroSystemMode {
    KiroIde,
    KiroCliApiKey,
}

impl KiroSystemMode {
    /// ksk_ 号 → `KiroCliApiKey`;其余一律 `KiroIde`。
    ///
    /// `extra.kiro_system_mode` 不再被读取:值为 `legacy` / `kiro_cli` 时每个号只打一条
    /// warn(该取值已不再支持),仍按 `kiro_ide` 处理。
    pub fn for_account(account: &Account) -> Self {
        if crate::machine_id::is_api_key_credential(account) {
            crate::cli_api_key::warn_system_mode_conflict(account);
            return Self::KiroCliApiKey;
        }
        if let Some(mode) = account.extra_str("kiro_system_mode").map(str::trim) {
            if mode.eq_ignore_ascii_case("legacy") || mode.eq_ignore_ascii_case("kiro_cli") {
                warn_unsupported_system_mode_once(&account.account_id, mode);
            }
        }
        Self::KiroIde
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::KiroIde => "kiro_ide",
            Self::KiroCliApiKey => "kiro_cli_api_key",
        }
    }

    pub fn origin(self) -> &'static str {
        match self {
            Self::KiroCliApiKey => "KIRO_CLI",
            Self::KiroIde => "AI_EDITOR",
        }
    }

    pub fn is_cli_api_key(self) -> bool {
        self == Self::KiroCliApiKey
    }
}

/// 每个账号第一次写了已不再支持的 kiro_system_mode 时告警一次(不逐请求刷屏)。
fn warn_unsupported_system_mode_once(account_id: &str, value: &str) {
    static SEEN: std::sync::OnceLock<parking_lot::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock();
    if seen.contains(account_id) || seen.len() >= 4096 {
        return;
    }
    seen.insert(account_id.to_string());
    tracing::warn!(
        account = %account_id,
        value,
        "extra.kiro_system_mode 该取值已不再支持,按 kiro_ide 处理"
    );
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
    Omp,
    Unknown,
}

impl AdapterClient {
    /// 日志名；`Unknown` 是 `fallback`。名字由各家翻译器提供。
    pub fn as_str(self) -> &'static str {
        clients::translator_of(self).map_or("fallback", |translator| translator.name())
    }

    fn from_name(name: &str) -> Option<Self> {
        clients::client_of_name(name)
    }
}

/// 默认白名单：全部翻译器的名字；账号可用 `kiro_client_allowlist` 缩减或恢复其中的项目。
pub fn supported_clients() -> Vec<&'static str> {
    clients::supported_client_names()
}
pub const CLIENT_ALLOWLIST_KEY: &str = "kiro_client_allowlist";
pub const ALLOW_PLAIN_CHAT_KEY: &str = "kiro_allow_plain_chat";
pub const DROP_SYSTEM_ON_IDENTITY_LEAK_KEY: &str = "kiro_drop_system_on_identity_leak";
const UNKNOWN_CLIENT_REJECTION: &str =
    "当前Claude客户端限制已开启，且您当前请求客户端非Harness环境/代码用途，为保护站内账户安全，当前请求已被阻止，请切换其他模型";

/// 一次转换所需的账号画像与来源客户端。识别只读原始 `MessagesRequest`。
#[derive(Debug, Clone)]
pub struct AdapterContext {
    pub client: AdapterClient,
    pub profile: ProfileOptions,
    /// 这次识别是靠哪一层认出来的（见 [`RecognizedBy`]）。
    /// 只用于日志与以后评估，**不参与**放行、工具翻译、会话身份与客户端 system 的去留判断。
    pub recognized_by: RecognizedBy,
    record_session_context: bool,
}

impl AdapterContext {
    pub fn for_account(
        account: &Account,
        body: &Value,
        req: &MessagesRequest,
    ) -> Result<Self, String> {
        Self::for_account_with_title_client(account, body, req, None)
    }

    pub(crate) fn for_account_with_title_client(
        account: &Account,
        body: &Value,
        req: &MessagesRequest,
        title_client: Option<AdapterClient>,
    ) -> Result<Self, String> {
        let mode = KiroSystemMode::for_account(account);
        let (client, recognized_by) = recognize_client_with_source(req);
        authorize(account, mode, title_client.unwrap_or(client), body, req)?;
        let profile = ProfileOptions::for_account(account, body, mode);
        Ok(Self {
            client,
            profile,
            recognized_by,
            record_session_context: true,
        })
    }

    /// 测试用:与 [`for_account`] 同口径,但「认不出的客户端拒不拒」由调用方显式传入
    /// (进程级开关的用例互不污染)。
    #[cfg(test)]
    pub(crate) fn for_account_with_unknown_policy(
        account: &Account,
        body: &Value,
        req: &MessagesRequest,
        unknown_policy: gw_core::clients::UnknownClientPolicy,
    ) -> Result<Self, String> {
        let mode = KiroSystemMode::for_account(account);
        let (client, recognized_by) = recognize_client_with_source(req);
        authorize_with_unknown_policy(account, mode, client, body, req, unknown_policy)?;
        let profile = ProfileOptions::for_account(account, body, mode);
        Ok(Self {
            client,
            profile,
            recognized_by,
            record_session_context: true,
        })
    }

    /// 转换器单测用的构造:与 [`for_account`] 同口径，但不经过账号白名单放行
    /// (单测只关心转换本身，认不出的客户端也照常转换)。
    #[cfg(test)]
    pub(crate) fn for_test(account: &Account, body: &Value, req: &MessagesRequest) -> Self {
        let mode = KiroSystemMode::for_account(account);
        let (client, recognized_by) = recognize_client_with_source(req);
        Self {
            client,
            profile: ProfileOptions::for_account(account, body, mode),
            recognized_by,
            record_session_context: false,
        }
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
///
/// 第二层：system 认不出（Unknown）时按「工具形状」再认一次（见 [`tool_shape`]）。
/// system 已认出时结果不变，只在两者不一致时打一条观测日志。
pub fn recognize_client(req: &MessagesRequest) -> AdapterClient {
    recognize_client_with_source(req).0
}

/// 这次识别是靠哪一层认出来的。
///
/// 只用于观测日志与以后评估，不参与任何放行或 system 去留判断（2026-12-19 第 3 轮起）：
/// 工具形状认出的请求照常放行、照常按认出的客户端方言翻译工具；客户端 system 的去留只看
/// 认出的客户端本身（DeepSeek Harness 一律丢，其余按原有策略）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecognizedBy {
    /// system（适配层前缀 / 公共责任链 / Chatbox 与 OpenCode 子代理判据）认出。
    System,
    /// system 认不出、靠工具形状认出（见 [`tool_shape`]）。
    ToolShape,
    /// 两层都没认出来。
    None,
}

/// 同 [`recognize_client`]，额外带回识别来源。
pub fn recognize_client_with_source(req: &MessagesRequest) -> (AdapterClient, RecognizedBy) {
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
    let excluded = TOOL_SHAPE_EXCLUDED_SYSTEM_PREFIXES
        .iter()
        .any(|prefix| system_text.trim_start().starts_with(prefix));
    let by_system = recognize_by_system(req, system_text);
    let shape = if excluded {
        None
    } else {
        tool_shape::score_by_tool_shape(req.tools.as_deref().unwrap_or_default())
    };
    match (by_system, shape) {
        (AdapterClient::Unknown, Some(matched)) => {
            tracing::info!(
                "Kiro 工具形状识别 client={} hits={}/{} strong={}",
                matched.client.as_str(),
                matched.hits,
                matched.total,
                matched.strong_hits
            );
            (matched.client, RecognizedBy::ToolShape)
        }
        (recognized, Some(matched)) => {
            // 同一族(工具面相同、方言共用,例如 Agent SDK 与 Claude Code)之间不算分歧;
            // 族的判据在各家翻译器里。
            if clients::family_of(recognized) != clients::family_of(matched.client) {
                tracing::info!(
                    "Kiro 识别分歧 system={} tool_shape={}",
                    recognized.as_str(),
                    matched.client.as_str()
                );
            }
            (recognized, RecognizedBy::System)
        }
        (AdapterClient::Unknown, None) => (AdapterClient::Unknown, RecognizedBy::None),
        (recognized, None) => (recognized, RecognizedBy::System),
    }
}

/// 走识别链(clients/chain):适配层前缀 + 公共链逐环 + Chatbox / OpenCode 子代理判据。
fn recognize_by_system(req: &MessagesRequest, system_text: String) -> AdapterClient {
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
    clients::chain::recognize(req, &signals)
}

fn authorize(
    account: &Account,
    mode: KiroSystemMode,
    client: AdapterClient,
    body: &Value,
    req: &MessagesRequest,
) -> Result<(), String> {
    authorize_with_unknown_policy(
        account,
        mode,
        client,
        body,
        req,
        gw_core::clients::UnknownClientPolicy::current(),
    )
}

/// 与 [`authorize`] 同口径,「认不出的客户端拒不拒」由调用方传入:线上读全局设定的当前值,
/// 测试显式传策略,进程级开关的用例互不污染。
fn authorize_with_unknown_policy(
    account: &Account,
    mode: KiroSystemMode,
    client: AdapterClient,
    body: &Value,
    req: &MessagesRequest,
    unknown_policy: gw_core::clients::UnknownClientPolicy,
) -> Result<(), String> {
    if client == AdapterClient::Chatbox {
        return Err(UNKNOWN_CLIENT_REJECTION.into());
    }
    if client == AdapterClient::Unknown
        && unknown_policy == gw_core::clients::UnknownClientPolicy::Reject
    {
        return if is_new_api_channel_test(body, req) {
            Ok(())
        } else {
            Err(UNKNOWN_CLIENT_REJECTION.into())
        };
    }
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
    if client == AdapterClient::Unknown && allow_plain && !account.extra.contains_key(CLIENT_ALLOWLIST_KEY) {
        return Ok(());
    }
    if !allowed_clients(account).contains(&client.as_str()) {
        return Err(rejection(mode, client, "不在账号白名单内"));
    }
    Ok(())
}

/// New API 的渠道测试是一条固定问候。兼容 Claude 直传和自动转换的默认思考参数。
fn is_new_api_channel_test(body: &Value, req: &MessagesRequest) -> bool {
    let [message] = req.messages.as_slice() else {
        return false;
    };
    let text_only = match &message.content {
        Value::String(text) => text == "hi",
        Value::Array(blocks) => matches!(blocks.as_slice(), [block]
            if block.as_object().is_some_and(|fields| fields.len() == 2)
                && block["type"] == "text" && block["text"] == "hi"),
        _ => false,
    };
    message.role == "user"
        && matches!(req.max_tokens, 16 | 8192)
        && text_only
        && body["messages"][0].as_object().is_some_and(|fields| fields.len() == 2)
        && body.as_object().is_some_and(|object| {
            object.iter().all(|(key, value)| match key.as_str() {
                "model" | "max_tokens" | "messages" | "stream" => true,
                "system" | "tools" => value.is_null()
                    || value.as_array().is_some_and(Vec::is_empty)
                    || (key == "system" && value.as_str() == Some("")),
                "thinking" if req.max_tokens == 8192 => {
                    value == &serde_json::json!({"type": "enabled", "budget_tokens": 6553})
                        || value == &serde_json::json!({"type": "adaptive", "display": "summarized"})
                }
                "output_config" => value == &serde_json::json!({"effort": "high"}),
                "temperature" => value.as_f64() == Some(1.0),
                _ => false,
            })
        })
}

fn rejection(mode: KiroSystemMode, client: AdapterClient, reason: &str) -> String {
    format!(
        "Kiro 客户端适配模式 {} 拒绝请求：{}（识别结果 {}）。支持列表为 {}；可调整账号 extra.{}",
        mode.as_str(),
        reason,
        client.as_str(),
        supported_clients().join("、"),
        CLIENT_ALLOWLIST_KEY,
    )
}

/// 读取账号覆盖。缺省是 [`supported_clients`]；JSON 数组或逗号分隔字符串均可。
/// 未识别名称会忽略，空数组会关闭依赖白名单的访问。
fn allowed_clients(account: &Account) -> Vec<&'static str> {
    let Some(raw) = account.extra.get(CLIENT_ALLOWLIST_KEY) else {
        return supported_clients();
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
        .filter(|name| *name != AdapterClient::Chatbox.as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::clients::chatbox::{
        CHATBOX_AGENT_MODE_AUX_PREFIX, CHATBOX_AGENT_PREFIX, CHATBOX_RUNTIME_MARKER,
        CHATBOX_WEB_SEARCH_AUX_PREFIX,
    };
    use super::clients::opencode::OPENCODE_SUBAGENT_PROMPT_PREFIXES;
    use super::*;
    use crate::anthropic_types::{Message, SystemMessage};
    use gw_core::clients::{recognize, ClientKind};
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
    fn 默认放行未知客户端且遵守账号白名单() {
        let mut account = account("kiro_ide");
        let read_tool: crate::anthropic_types::Tool = serde_json::from_value(
            json!({"name": "read", "description": "r", "input_schema": {"type": "object"}}),
        )
        .unwrap();
        let unknown = request(
            Some("An unrecognized custom client prompt"),
            Some(vec![read_tool]),
        );
        let context = AdapterContext::for_account(&account, &json!({}), &unknown).unwrap();
        assert_eq!(context.client, AdapterClient::Unknown);

        account
            .extra
            .insert(CLIENT_ALLOWLIST_KEY.into(), json!(["claude_code"]));
        assert!(AdapterContext::for_account(&account, &json!({}), &unknown).is_err());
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
    fn 支持的客户端可用账号白名单独立关闭() {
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
    }

    #[test]
    fn chatbox不在白名单且账号配置不能放行() {
        let mut plain: Value =
            serde_json::from_str(include_str!("data/client_chatbox.json")).unwrap();
        plain.as_object_mut().unwrap().remove("tools");
        plain["messages"] = json!([{"role":"user","content":"hello"}]);
        let req: MessagesRequest = serde_json::from_value(plain.clone()).unwrap();
        assert_eq!(recognize_client(&req), AdapterClient::Chatbox);
        assert!(!supported_clients().contains(&"chatbox"));
        let mut acct = account("kiro_ide");
        acct.extra.insert(CLIENT_ALLOWLIST_KEY.into(), json!(["chatbox"]));
        assert_eq!(
            AdapterContext::for_account(&acct, &plain, &req).unwrap_err(),
            UNKNOWN_CLIENT_REJECTION,
        );
    }

    #[test]
    fn chatbox两种辅助请求识别为chatbox而相似开头走通用适配() {
        let account = account("kiro_ide");
        let bodies = [
            json!({
                "model": "claude-opus-5-5", "max_tokens": 128,
                "system": format!("{CHATBOX_AGENT_MODE_AUX_PREFIX}\nReply with JSON."),
                "messages": [{"role": "user", "content": "User message:\n帮我看看这个报错"}]
            }),
            json!({
                "model": "claude-opus-5-5", "max_tokens": 128,
                "system": format!("{CHATBOX_WEB_SEARCH_AUX_PREFIX}\nReply with JSON."),
                "messages": [{"role": "user", "content": "今天的汇率是多少"}]
            }),
            json!({
                "model": "claude-opus-5-5", "max_tokens": 128,
                "messages": [
                    {"role": "system", "content": format!("{CHATBOX_WEB_SEARCH_AUX_PREFIX}\nReply with JSON.")},
                    {"role": "user", "content": "今天的汇率是多少"}
                ]
            }),
        ];
        for body in bodies {
            let req: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
            assert_eq!(recognize_client(&req), AdapterClient::Chatbox);
            assert_eq!(
                AdapterContext::for_account(&account, &body, &req).unwrap_err(),
                UNKNOWN_CLIENT_REJECTION,
            );
            // 辅助请求不是标题请求,不改写。
            assert!(crate::client_adapter::title::rewrite_third_party_title(&req).is_none());
        }

        for system in [
            "Decide whether this first user message should be answered in Agent mode.",
            "You are deciding whether a web search would help answer the user query.",
        ] {
            let req = request(Some(system), None);
            assert_eq!(recognize_client(&req), AdapterClient::Unknown, "{system}");
            let context = AdapterContext::for_account(&account, &json!({}), &req).unwrap();
            assert_eq!(context.client, AdapterClient::Unknown);
        }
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

    /// 线上 explore 子代理的工具面(全小写)。
    const EXPLORE_TOOLS: [&str; 6] = ["glob", "grep", "read", "shell", "webfetch", "websearch"];

    fn subagent_body(system: &str, tool_names: &[&str]) -> (Value, MessagesRequest) {
        let tools: Vec<Value> = tool_names
            .iter()
            .map(|name| json!({"name": name, "description": "d", "input_schema": {"type": "object"}}))
            .collect();
        let body = json!({
            "model": "claude-opus-5-5",
            "max_tokens": 128,
            "system": system,
            "messages": [{"role": "user", "content": "帮我找一下测试文件"}],
            "tools": tools,
        });
        let req: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
        (body, req)
    }

    #[test]
    fn opencode内置子代理精确开头加全内置工具面才认成opencode() {
        let account = account("kiro_ide");
        // 正例:每个内置子代理开头各一条(目前只有 explore)。
        for prefix in OPENCODE_SUBAGENT_PROMPT_PREFIXES {
            let system = format!(
                "{prefix}\n\nYour strengths:\n- Rapidly finding files using glob patterns\n\n\
                 You are powered by the model named claude-opus-5-5.\n\
                 <user-instructions>因人而异的内容</user-instructions>"
            );
            let (body, req) = subagent_body(&system, &EXPLORE_TOOLS);
            assert_eq!(recognize_client(&req), AdapterClient::OpenCode, "{prefix}");
            let context = AdapterContext::for_account(&account, &body, &req)
                .expect("内置子代理应按 OpenCode 放行");
            assert_eq!(context.client, AdapterClient::OpenCode);

            // 公共层默认 DropUnknown 不得把子代理的 system 丢掉;
            // kiro_ide 模式下客户端 system 进首条用户消息。
            let conversion = crate::converter::convert_request_for_upstream_adapted(
                &req,
                &account.account_id,
                crate::converter::ConvertWire::KiroRuntime,
                Some("claude-opus-5.5"),
                gw_core::clients::ClientSystemPolicy::DropUnknown,
                &context,
            )
            .expect("转换应成功");
            let content = &conversion
                .conversation_state
                .current_message
                .user_input_message
                .content;
            assert!(
                content.contains(prefix),
                "上行报文应保留子代理提示词首句: {content}"
            );
        }

        // TS 时代的 bash 命名同样属于内置工具面。
        let prefix = OPENCODE_SUBAGENT_PROMPT_PREFIXES[0];
        let (body, req) = subagent_body(prefix, &["glob", "grep", "read", "bash", "webfetch"]);
        assert_eq!(recognize_client(&req), AdapterClient::OpenCode);
        assert!(AdapterContext::for_account(&account, &body, &req).is_ok());
    }

    #[test]
    fn opencode子代理判据之外的形态走通用适配() {
        let account = account("kiro_ide");
        let prefix = OPENCODE_SUBAGENT_PROMPT_PREFIXES[0];
        let mut cases: Vec<(String, Vec<&str>)> = Vec::new();
        // 开头只差一个词。
        cases.push((
            "You are a file search specialist. You excel at thoroughly navigating and exploring a codebase."
                .into(),
            EXPLORE_TOOLS.to_vec(),
        ));
        cases.push((
            "You are a file search expert. You excel at thoroughly navigating and exploring codebases."
                .into(),
            EXPLORE_TOOLS.to_vec(),
        ));
        // 开头大小写不同。
        cases.push((
            "you are a file search specialist. You excel at thoroughly navigating and exploring codebases."
                .into(),
            EXPLORE_TOOLS.to_vec(),
        ));
        cases.push((
            "You are a File Search Specialist. You excel at thoroughly navigating and exploring codebases."
                .into(),
            EXPLORE_TOOLS.to_vec(),
        ));
        // 开头精确,但混入一个非 OpenCode 工具名。
        let mut with_custom = EXPLORE_TOOLS.to_vec();
        with_custom.push("custom_tool");
        cases.push((prefix.into(), with_custom));
        // 开头精确,但工具名大小写不对。
        cases.push((
            prefix.into(),
            vec!["glob", "grep", "Read", "shell", "webfetch", "websearch"],
        ));
        cases.push((
            prefix.into(),
            vec!["glob", "grep", "read", "Bash", "webfetch", "websearch"],
        ));
        // 开头精确,但工具名带前后缀。
        cases.push((
            prefix.into(),
            vec!["glob", "grep", "read", "shell_exec", "webfetch", "websearch"],
        ));

        for (system, tools) in cases {
            let (body, req) = subagent_body(&system, &tools);
            assert_eq!(recognize_client(&req), AdapterClient::Unknown, "{system}");
            let context = AdapterContext::for_account(&account, &body, &req).unwrap();
            assert_eq!(context.client, AdapterClient::Unknown, "{system}");
        }

        // 工具字段缺失或为空时，都按通用客户端处理。
        for body in [
            json!({
                "model": "claude-opus-5-5", "max_tokens": 128,
                "system": prefix,
                "messages": [{"role": "user", "content": "hi"}]
            }),
            json!({
                "model": "claude-opus-5-5", "max_tokens": 128,
                "system": prefix,
                "messages": [{"role": "user", "content": "hi"}],
                "tools": []
            }),
        ] {
            let req: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
            assert_eq!(recognize_client(&req), AdapterClient::Unknown);
            let context = AdapterContext::for_account(&account, &body, &req).unwrap();
            assert_eq!(context.client, AdapterClient::Unknown);
        }
    }

    /// 第 0 步钉行为:识别链 13 条先后的对照表。
    ///
    /// 期望值取自改动前的实现;后面每一步「搬家」之后,这张表必须一个字不改就过。
    #[test]
    fn 识别链先后顺序对照表() {
        fn req_of(system: Option<&str>, tools: &[Value], messages: Value) -> MessagesRequest {
            let mut body = json!({
                "model": "claude-opus-5-5",
                "max_tokens": 128,
                "messages": messages,
            });
            if let Some(system) = system {
                body["system"] = json!(system);
            }
            if !tools.is_empty() {
                body["tools"] = json!(tools);
            }
            serde_json::from_value(body).unwrap()
        }

        fn tool_of(name: &str, params: &[&str]) -> Value {
            let properties: serde_json::Map<String, Value> = params
                .iter()
                .map(|param| ((*param).to_string(), json!({"type": "string"})))
                .collect();
            json!({
                "name": name,
                "description": "d",
                "input_schema": {"type": "object", "properties": properties},
            })
        }

        let plain_tool = |name: &str| tool_of(name, &[]);
        let user_only = json!([{"role": "user", "content": "hi"}]);
        let pi_messages = json!([
            {"role": "user", "content": "..."},
            {"role": "developer", "content": "系统提示"},
            {"role": "user", "content": "首句"}
        ]);
        let copilot_system = "You are an expert AI programming assistant, working with a user in the VS Code editor.\nWhen asked for your name, you must respond with \"GitHub Copilot\".";
        let subagent_prefix = OPENCODE_SUBAGENT_PROMPT_PREFIXES[0];
        // OpenCode 2.x 的工具形状(参数名与 tool_shape 的签名一致):排除前缀不生效时会被第二层认出。
        let opencode_2x_tools = vec![
            tool_of("read", &["limit", "offset", "path"]),
            tool_of("glob", &["hidden", "limit", "path", "pattern"]),
            tool_of("shell", &["background", "command", "timeout", "workdir"]),
            tool_of("edit", &["newString", "oldString", "path", "replaceAll"]),
        ];
        let chatbox_tools = vec![plain_tool("knowledge_base"), plain_tool("parse_link")];
        let grok_tools = vec![
            plain_tool("spawn_subagent"),
            plain_tool("kill_command_or_subagent"),
        ];
        let builtin_tools = vec![
            plain_tool("glob"),
            plain_tool("grep"),
            plain_tool("read"),
            plain_tool("shell"),
            plain_tool("webfetch"),
            plain_tool("websearch"),
        ];
        let chatbox_marked_subagent = format!(
            "{subagent_prefix}\n\nYour strengths:\n- Rapidly finding files\n\n{CHATBOX_RUNTIME_MARKER}"
        );

        let cases: Vec<(&str, MessagesRequest, AdapterClient)> = vec![
            // —— 每家各一条正例(按 13 条先后的顺序)——
            (
                "1 sdk 直撇号",
                req_of(
                    Some("You are a Claude agent, built on Anthropic's Claude Agent SDK."),
                    &[],
                    user_only.clone(),
                ),
                AdapterClient::ClaudeAgentSdk,
            ),
            (
                "1 sdk 弯撇号",
                req_of(
                    Some("You are a Claude agent, built on Anthropic’s Claude Agent SDK."),
                    &[],
                    user_only.clone(),
                ),
                AdapterClient::ClaudeAgentSdk,
            ),
            (
                "2 agent for claude code",
                req_of(Some("You are an agent for Claude Code."), &[], user_only.clone()),
                AdapterClient::ClaudeCode,
            ),
            (
                "3 traecode 长开头",
                req_of(
                    Some("You are an interactive agent in TraeCode, a coding assistant."),
                    &[],
                    user_only.clone(),
                ),
                AdapterClient::TraeCode,
            ),
            (
                "3 traecode 短开头",
                req_of(Some("You are TraeCode, an agent."), &[], user_only.clone()),
                AdapterClient::TraeCode,
            ),
            (
                "4 zcode",
                req_of(Some("You are ZCode, an interactive coding agent"), &[], user_only.clone()),
                AdapterClient::ZCode,
            ),
            (
                "5 公共链 计费头",
                req_of(Some("x-anthropic-billing-header: cc_version=2.1;"), &[], user_only.clone()),
                AdapterClient::ClaudeCode,
            ),
            (
                "5 公共链 cc 身份行",
                req_of(
                    Some("You are Claude Code, Anthropic's official CLI for Claude."),
                    &[],
                    user_only.clone(),
                ),
                AdapterClient::ClaudeCode,
            ),
            (
                "6 developer 角色",
                req_of(None, &[], pi_messages.clone()),
                AdapterClient::Pi,
            ),
            (
                "7 grok 开头",
                req_of(Some("You are Grok released by xAI"), &[], user_only.clone()),
                AdapterClient::GrokBuild,
            ),
            (
                "8 opencode 开头",
                req_of(Some("You are OpenCode, an interactive CLI"), &[], user_only.clone()),
                AdapterClient::OpenCode,
            ),
            (
                "9 deepseek 开头",
                req_of(
                    Some("You are an AI agent powered by DeepSeek Harness."),
                    &[],
                    user_only.clone(),
                ),
                AdapterClient::DeepSeekHarness,
            ),
            (
                "10 copilot 到此为止",
                req_of(Some(copilot_system), &[], user_only.clone()),
                AdapterClient::Unknown,
            ),
            (
                "11 chatbox agent 开头",
                req_of(Some(CHATBOX_AGENT_PREFIX), &[], user_only.clone()),
                AdapterClient::Chatbox,
            ),
            (
                "11 chatbox 签名工具",
                req_of(Some("You are a helpful assistant."), &chatbox_tools, user_only.clone()),
                AdapterClient::Chatbox,
            ),
            (
                "12 opencode 内置子代理",
                req_of(Some(subagent_prefix), &builtin_tools, user_only.clone()),
                AdapterClient::OpenCode,
            ),
            (
                "13 opencode 压缩会话",
                req_of(
                    Some("You are a context summarization agent. You are given a conversation between a user and an agent. Your goal"),
                    &[],
                    user_only.clone(),
                ),
                AdapterClient::OpenCode,
            ),
            (
                "13 都不认",
                req_of(Some("An unrecognized custom client prompt"), &[], user_only.clone()),
                AdapterClient::Unknown,
            ),
            // —— 容易串的组合(把先后顺序锁死)——
            (
                "trae 开头 + cc 身份行",
                req_of(
                    Some(
                        "You are an interactive agent in TraeCode, a coding assistant.\n                         You are Claude Code, Anthropic's official CLI for Claude.",
                    ),
                    &[],
                    user_only.clone(),
                ),
                AdapterClient::TraeCode,
            ),
            (
                "zcode 开头 + 计费头",
                req_of(
                    Some(
                        "You are ZCode, an interactive coding agent\n                         x-anthropic-billing-header: cc_version=2.1;",
                    ),
                    &[],
                    user_only.clone(),
                ),
                AdapterClient::ZCode,
            ),
            (
                "copilot 开头 + chatbox 签名工具",
                req_of(Some(copilot_system), &chatbox_tools, user_only.clone()),
                AdapterClient::Unknown,
            ),
            (
                "copilot 开头 + opencode 内置工具",
                req_of(Some(copilot_system), &opencode_2x_tools, user_only.clone()),
                AdapterClient::Unknown,
            ),
            (
                "chatbox 运行时标记 + opencode 子代理开头",
                req_of(Some(&chatbox_marked_subagent), &builtin_tools, user_only.clone()),
                AdapterClient::Chatbox,
            ),
            (
                "developer 角色 + grok 签名工具",
                req_of(None, &grok_tools, pi_messages.clone()),
                AdapterClient::Pi,
            ),
        ];

        for (label, req, expected) in cases {
            assert_eq!(recognize_client(&req), expected, "{label}");
        }
    }
}
