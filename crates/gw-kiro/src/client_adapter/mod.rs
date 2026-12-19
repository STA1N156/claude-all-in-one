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
pub(crate) mod title;
mod tool_shape;
#[cfg(test)]
mod tool_shape_tests;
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
/// Chatbox 的两种非标题辅助请求:不带工具、只认这两个精确开头,认出来按 Chatbox 放行,不改写。
const CHATBOX_AGENT_MODE_AUX_PREFIX: &str =
    "Decide whether this first user message should be answered in Agent Mode.";
const CHATBOX_WEB_SEARCH_AUX_PREFIX: &str =
    "You are deciding whether a web search would help answer the user's query.";
const CHATBOX_SIGNATURE_TOOLS: [&str; 5] = [
    "knowledge_base",
    "parse_link",
    "search_conversation_history",
    "create_download",
    "chatbox_cli",
];

/// OpenCode 内置子代理的 system 提示词第一整句(精确开头,大小写敏感)。
///
/// 出处:anomalyco/opencode(原 sst/opencode)`packages/opencode/src/agent/prompt/explore.txt`
/// 第一行,自 fed47764(2025-12-15)到 TS 版最后一次提交 fc7e4cf(2026-07-21)未变。
/// 内置子代理只有两个:explore 带自己的提示词;general 没有 `prompt` 字段
/// (`packages/opencode/src/agent/agent.ts`),沿用主对话提示词,已被公共层
/// `OPENCODE_PREFIXES` 识别,这里不重复。compaction / title / summary 是隐藏的 primary 代理,
/// 不在本次范围。
const OPENCODE_SUBAGENT_PROMPT_PREFIXES: [&str; 1] = [
    "You are a file search specialist. You excel at thoroughly navigating and exploring codebases.",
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
        let mode = KiroSystemMode::for_account(account);
        let (client, recognized_by) = recognize_client_with_source(req);
        authorize(account, mode, client, req)?;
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
                "Kiro 工具形状识别 client={} hits={}/{}",
                matched.client.as_str(),
                matched.hits,
                matched.total
            );
            (matched.client, RecognizedBy::ToolShape)
        }
        (recognized, Some(matched)) => {
            // Agent SDK 与 Claude Code 工具完全相同、方言表共用,两者之间不算分歧。
            let same_family = |client: AdapterClient| match client {
                AdapterClient::ClaudeAgentSdk => AdapterClient::ClaudeCode,
                other => other,
            };
            if same_family(recognized) != same_family(matched.client) {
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

/// 原有的识别判据：适配层前缀 + 公共责任链 + Chatbox / OpenCode 子代理的工具面判据。
fn recognize_by_system(req: &MessagesRequest, system_text: String) -> AdapterClient {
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
        ClientKind::Fallback if is_chatbox(req, &signals) => AdapterClient::Chatbox,
        ClientKind::Fallback if is_opencode_subagent(req, &signals) => AdapterClient::OpenCode,
        _ => AdapterClient::Unknown,
    }
}

fn is_chatbox(req: &MessagesRequest, signals: &ClientSignals) -> bool {
    let system = signals.system_text.trim_start();
    // 辅助请求的 system 可能在顶层,也可能放在 messages[0] 的 role=system 里。
    let leading_system = req
        .messages
        .first()
        .filter(|message| message.role == "system")
        .map(|message| leading_system_text(&message.content))
        .unwrap_or_default();
    let leading_system = leading_system.trim_start();
    if system.starts_with(CHATBOX_AGENT_PREFIX)
        || signals.system_text.contains(CHATBOX_RUNTIME_MARKER)
        || system.starts_with(CHATBOX_AGENT_MODE_AUX_PREFIX)
        || system.starts_with(CHATBOX_WEB_SEARCH_AUX_PREFIX)
        || leading_system.starts_with(CHATBOX_AGENT_MODE_AUX_PREFIX)
        || leading_system.starts_with(CHATBOX_WEB_SEARCH_AUX_PREFIX)
    {
        return true;
    }
    CHATBOX_SIGNATURE_TOOLS
        .iter()
        .filter(|name| signals.tool_names.iter().any(|tool| tool == *name))
        .count()
        >= 2
}

/// OpenCode 内置子代理:system 以某个内置子代理提示词的精确开头起始,且 tools 非空、
/// 每个工具名都是 OpenCode 内置工具名。两条同时满足才认;任何一条不满足维持 Unknown,照旧被拒。
/// 白名单口径不放宽:只多认「精确开头 + 全内置工具面」这一种形态。
fn is_opencode_subagent(_req: &MessagesRequest, signals: &ClientSignals) -> bool {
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

/// messages[0] 的 role=system 文本(字符串或 text 块数组)。
fn leading_system_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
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
    // 只放行「无工具且无 system」的纯对话。认不出的客户端带 system 的无工具请求正是批量脚本的形态,
    // 必须拒(防批量)。已知客户端的起标题请求在进来之前已被 `title::rewrite_third_party_title`
    // 改写成无 system 的 Kiro 原生标题请求,走这条放行。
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
        let read_tool: crate::anthropic_types::Tool = serde_json::from_value(
            json!({"name": "read", "description": "r", "input_schema": {"type": "object"}}),
        )
        .unwrap();
        let unknown = AdapterContext::for_account(
            &account,
            &json!({}),
            &request(Some("An unrecognized custom client prompt"), Some(vec![read_tool.clone()])),
        );
        assert!(unknown.unwrap_err().contains("无法识别"));
        // 不带工具但带 system 的未知客户端同样拒(批量脚本形态,防批量)。
        assert!(AdapterContext::for_account(
            &account,
            &json!({}),
            &request(Some("An unrecognized custom client prompt"), None),
        )
        .unwrap_err()
        .contains("无法识别"));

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
    fn chatbox两种辅助请求识别为chatbox而相似开头仍被拒() {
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
            let context = AdapterContext::for_account(&account, &body, &req)
                .expect("辅助请求应按 Chatbox 放行");
            assert_eq!(context.client, AdapterClient::Chatbox);
            // 辅助请求不是标题请求,不改写。
            assert!(crate::client_adapter::title::rewrite_third_party_title(&req).is_none());
        }

        // 开头相似但不是这两个精确开头的未知请求仍然拒。
        for system in [
            "Decide whether this first user message should be answered in Agent mode.",
            "You are deciding whether a web search would help answer the user query.",
        ] {
            let req = request(Some(system), None);
            assert_eq!(recognize_client(&req), AdapterClient::Unknown, "{system}");
            assert!(AdapterContext::for_account(&account, &json!({}), &req)
                .unwrap_err()
                .contains("无法识别"));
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
        let unknown = request(Some("You are a helpful assistant."), None);
        assert_eq!(recognize_client(&unknown), AdapterClient::Unknown);
        assert!(
            AdapterContext::for_account(&account("kiro_ide"), &json!({}), &unknown)
                .unwrap_err()
                .contains("无法识别")
        );
        let tool: crate::anthropic_types::Tool = serde_json::from_value(
            json!({"name": "shell", "description": "s", "input_schema": {"type": "object"}}),
        )
        .unwrap();
        let unknown_with_tools = request(Some("You are a helpful assistant."), Some(vec![tool]));
        assert!(
            AdapterContext::for_account(&account("kiro_ide"), &json!({}), &unknown_with_tools)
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
    fn opencode子代理判据不放宽其余形态仍被拒() {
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
            let error = AdapterContext::for_account(&account, &body, &req).unwrap_err();
            assert!(error.contains("无法识别"), "{system} -> {error}");
        }

        // 开头精确但不带工具:带 system 的无工具请求仍拒(防批量)。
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
            let error = AdapterContext::for_account(&account, &body, &req).unwrap_err();
            assert!(error.contains("无法识别"), "{error}");
        }
    }
}
