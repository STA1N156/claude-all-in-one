// 来源：openai/codex codex-api/src/requests/headers.rs、http-client/src/openai_headers.rs、core/src/client.rs，tag rust-v0.177.3。
// 已修改：只提取 Responses 所需常量，传输无关，并为有序 Vec 请求头统一使用抓包中的小写名称。

pub const AUTHORIZATION_HEADER: &str = "authorization";
pub const CHATGPT_ACCOUNT_ID_HEADER: &str = "chatgpt-account-id";
pub const ORIGINATOR_HEADER: &str = "originator";
pub const USER_AGENT_HEADER: &str = "user-agent";
pub const VERSION_HEADER: &str = "version";
pub const SESSION_ID_HEADER: &str = "session-id";
pub const THREAD_ID_HEADER: &str = "thread-id";
pub const CLIENT_REQUEST_ID_HEADER: &str = "x-client-request-id";
pub const OPENAI_BETA_HEADER: &str = "openai-beta";
pub const ACCEPT_ENCODING_HEADER: &str = "accept-encoding";
pub const X_CODEX_INSTALLATION_ID_HEADER: &str = "x-codex-installation-id";
pub const X_CODEX_EXCLUDE_STREAM_FIELDS_HEADER: &str = "x-codex-exclude-stream-fields";
pub const X_CODEX_EXCLUDE_HEADER: &str = "x-codex-exclude";
pub const X_CODEX_ROUTING_HINT_HEADER: &str = "x-codex-routing-hint";
pub const X_CODEX_TURN_STATE_HEADER: &str = "x-codex-turn-state";
pub const X_CODEX_TURN_METADATA_HEADER: &str = "x-codex-turn-metadata";
pub const X_CODEX_PARENT_THREAD_ID_HEADER: &str = "x-codex-parent-thread-id";
pub const X_CODEX_WINDOW_ID_HEADER: &str = "x-codex-window-id";
pub const X_OPENAI_SUBAGENT_HEADER: &str = "x-openai-subagent";
pub const X_CODEX_BETA_FEATURES_HEADER: &str = "x-codex-beta-features";
pub const X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER: &str =
    "x-openai-internal-codex-responses-lite";
pub const RESPONSES_WEBSOCKETS_BETA: &str = "responses_websockets=2026-02-06";

/// 真 `codex-cli 0.177.3` 抓包默认的流式排除字段与响应排除字段。
pub const DEFAULT_EXCLUDE_STREAM_FIELDS: &str =
    "delta.sequence_number,reasoning.added.encrypted_content";
pub const DEFAULT_EXCLUDE: &str = "tools,usage.attribution";
pub const DEFAULT_HTTP_ACCEPT_ENCODING: &str = "zstd,gzip";
pub const DEFAULT_BETA_FEATURES: &str = "remote_compaction_v2";

/// 已知安全的 `x-codex-beta-features` 白名单（对齐 `0.178.0` 二进制枚举）；过滤未知或高危实验特性名。
pub const ALLOWED_BETA_FEATURES: &[&str] = &[
    "remote_compaction_v2",
    "responses_websockets",
    "responses_websockets_v2",
    "async_compaction",
    "async_compaction_root_only",
    "compaction_image_budget",
    "idle_sleep",
    "retain_client_developer_messages",
    "retain_client_tool_outputs",
    "use_agent_identity",
    "runtime_agent_instances",
    "workspace_dependencies",
    "shell_snapshot",
    "unified_exec",
    "apply_patch_freeform",
    "guardian_credits",
    "fast_mode",
    "personality",
    "memories",
    "multi_agent",
];

/// A 线（Codex CLI）入站请求头严格白名单（与 `gw_core::openai::ALLOWED_INBOUND_RESPONSES_HEADERS` 单源共享）。
pub use gw_core::openai::{
    is_allowed_downstream_responses_header, is_allowed_inbound_responses_header,
    ALLOWED_DOWNSTREAM_RESPONSES_HEADERS as ALLOWED_DOWNSTREAM_RESPONSE_HEADERS,
    ALLOWED_INBOUND_RESPONSES_HEADERS as ALLOWED_INBOUND_CODEX_HEADERS,
};

/// 按白名单过滤逗号分隔的 `x-codex-beta-features`；无合法项时返回 `None`。
pub fn filter_beta_features(raw: &str) -> Option<String> {
    let mut kept = Vec::new();
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        if ALLOWED_BETA_FEATURES.contains(&token) && !kept.iter().any(|existing| existing == token) {
            kept.push(token.to_owned());
        }
    }
    (!kept.is_empty()).then(|| kept.join(","))
}
