// 来源：openai/codex codex-api/src/requests/headers.rs、http-client/src/openai_headers.rs、core/src/client.rs，tag rust-v0.170.0。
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
pub const X_CODEX_INSTALLATION_ID_HEADER: &str = "x-codex-installation-id";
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
