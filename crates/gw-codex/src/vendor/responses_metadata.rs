// 来源：openai/codex core/src/responses_metadata.rs、core/src/turn_metadata.rs、utils/string/src/json.rs，tag rust-v0.177.3。
// 已修改：保留元数据字段名、workspaces 形态及 ASCII JSON 序列化，生成入口改为改写调用方提供的 Value。

use std::io;

use serde::Serialize;
use serde_json::{Map, Value};

use super::headers::{X_CODEX_INSTALLATION_ID_HEADER, X_CODEX_TURN_METADATA_HEADER};

pub const INSTALLATION_ID_KEY: &str = "installation_id";
pub const SESSION_ID_KEY: &str = "session_id";
pub const THREAD_ID_KEY: &str = "thread_id";
pub const AGENT_NAME_KEY: &str = "agent_name";
pub const TURN_ID_KEY: &str = "turn_id";
pub const WINDOW_ID_KEY: &str = "window_id";
pub const WINDOW_NUMBER_KEY: &str = "window_number";
pub const CONTEXT_WINDOW_ID_KEY: &str = "context_window_id";
pub const REQUEST_KIND_KEY: &str = "request_kind";
pub const HISTORY_INITIALIZATION_KEY: &str = "history_initialization";
pub const ROOT_TURN_ID_KEY: &str = "root_turn_id";
pub const THREAD_SOURCE_KEY: &str = "thread_source";
pub const TURN_TRIGGER_KEY: &str = "turn_trigger";
pub const WORKSPACES_KEY: &str = "workspaces";
pub const ASSOCIATED_REMOTE_URLS_KEY: &str = "associated_remote_urls";
pub const LATEST_GIT_COMMIT_HASH_KEY: &str = "latest_git_commit_hash";
pub const HAS_CHANGES_KEY: &str = "has_changes";
pub const SANDBOX_KEY: &str = "sandbox";
pub const SANDBOX_MODE_KEY: &str = "sandbox_mode";
pub const AUTO_REVIEW_ENABLED_KEY: &str = "auto_review_enabled";
pub const NODE_REPL_AUTO_REVIEW_REQUIRED_KEY: &str = "node_repl_auto_review_required";
pub const NODE_REPL_DISABLED_KEY: &str = "node_repl_disabled";
pub const TURN_STARTED_AT_UNIX_MS_KEY: &str = "turn_started_at_unix_ms";
pub const ANALYTICS_ENABLED_KEY: &str = "analytics_enabled";
pub const MODEL_KEY: &str = "model";
pub const REASONING_EFFORT_KEY: &str = "reasoning_effort";
pub const COMPACTION_KEY: &str = "compaction";
pub const GUARDIAN_CREDITS_REQUESTED_KEY: &str = "guardian_credits_requested";
pub const WS_STREAM_START_MS_KEY: &str = "x-codex-ws-stream-request-start-ms";
pub const WS_LITE_HEADER_KEY: &str = "ws_request_header_x_openai_internal_codex_responses_lite";
pub const MCP_ATTRIBUTION_KEY: &str = "mcp_attribution";

/// 官方 `codex-cli 0.177.3` `client_metadata` 严格键白名单（禁止任何未知键透传）。
pub const ALLOWED_CLIENT_METADATA_KEYS: &[&str] = &[
    "x-codex-installation-id",
    "x-codex-window-id",
    "session_id",
    "thread_id",
    "turn_id",
    "root_turn_id",
    "x-codex-turn-metadata",
    "x-codex-turn-state",
    "x-codex-ws-stream-request-start-ms",
    "ws_request_header_x_openai_internal_codex_responses_lite",
    "guardian_credits_requested",
    "mcp_attribution",
];

/// 官方 `codex-cli 0.178.0` WS 预热帧 `client_metadata` 正向白名单（不含正式轮专属 `root_turn_id`）。
pub const PREWARM_ALLOWED_CLIENT_METADATA_KEYS: &[&str] = &[
    "x-codex-installation-id",
    "x-codex-window-id",
    "session_id",
    "thread_id",
    "turn_id",
    "x-codex-turn-metadata",
    "x-codex-turn-state",
    "x-codex-ws-stream-request-start-ms",
    "ws_request_header_x_openai_internal_codex_responses_lite",
    "guardian_credits_requested",
    "mcp_attribution",
];

/// 官方 `codex-cli 0.178.0` HTTP POST `/backend-api/codex/responses` `client_metadata` 正向白名单：
/// 严格不含 WS 专属键 `x-codex-ws-stream-request-start-ms` 与 `ws_request_header_x_openai_internal_codex_responses_lite`
/// （HTTP 模式下 responses-lite 仅通过 HTTP 请求头 `x-openai-internal-codex-responses-lite: true` 传递）。
pub const HTTP_ALLOWED_CLIENT_METADATA_KEYS: &[&str] = &[
    "x-codex-installation-id",
    "x-codex-window-id",
    "session_id",
    "thread_id",
    "turn_id",
    "root_turn_id",
    "x-codex-turn-metadata",
    "x-codex-turn-state",
    "guardian_credits_requested",
    "mcp_attribution",
];

/// 官方 `codex-cli 0.178.0` `TurnMetadata`（`x-codex-turn-metadata` JSON）严格键白名单。
pub const ALLOWED_TURN_METADATA_KEYS: &[&str] = &[
    "installation_id",
    "session_id",
    "thread_id",
    "agent_name",
    "turn_id",
    "window_id",
    "window_number",
    "context_window_id",
    "request_kind",
    "history_initialization",
    "root_turn_id",
    "thread_source",
    "turn_trigger",
    "sandbox",
    "sandbox_mode",
    "auto_review_enabled",
    "node_repl_auto_review_required",
    "node_repl_disabled",
    "workspaces",
    "turn_started_at_unix_ms",
    "analytics_enabled",
    "model",
    "reasoning_effort",
    "compaction",
];

/// 官方 `codex-cli 0.177.3` 预热阶段（WS 握手与 prewarm 帧）`TurnMetadata` 正向白名单
/// （不含正式轮专属的 `root_turn_id`、`turn_trigger`、`workspaces`、`turn_started_at_unix_ms`）。
pub const PREWARM_ALLOWED_TURN_METADATA_KEYS: &[&str] = &[
    "installation_id",
    "session_id",
    "thread_id",
    "agent_name",
    "turn_id",
    "window_id",
    "window_number",
    "context_window_id",
    "request_kind",
    "history_initialization",
    "thread_source",
    "sandbox",
    "sandbox_mode",
    "auto_review_enabled",
    "node_repl_auto_review_required",
    "node_repl_disabled",
    "analytics_enabled",
    "model",
    "reasoning_effort",
];

/// `x-codex-turn-metadata.workspaces.<path>` 官方子键白名单。
pub const ALLOWED_WORKSPACE_ENTRY_KEYS: &[&str] = &[
    ASSOCIATED_REMOTE_URLS_KEY,
    LATEST_GIT_COMMIT_HASH_KEY,
    HAS_CHANGES_KEY,
];

/// `x-codex-turn-metadata.compaction` 官方子键白名单（`0.178.0` `remote_compaction_v2` 实包顺序）。
pub const ALLOWED_COMPACTION_METADATA_KEYS: &[&str] = &[
    "trigger",
    "reason",
    "implementation",
    "phase",
    "strategy",
];

/// 将身份投影到 flat client_metadata，同时保持已有键的位置。
pub fn apply_client_metadata_identity(
    metadata: &mut Map<String, Value>,
    installation_id: &str,
    turn_metadata_json: Option<&str>,
) {
    metadata.insert(
        X_CODEX_INSTALLATION_ID_HEADER.to_owned(),
        Value::String(installation_id.to_owned()),
    );
    if let Some(turn_metadata_json) = turn_metadata_json {
        metadata.insert(
            X_CODEX_TURN_METADATA_HEADER.to_owned(),
            Value::String(turn_metadata_json.to_owned()),
        );
    }
}

struct AsciiJsonFormatter;

impl serde_json::ser::Formatter for AsciiJsonFormatter {
    fn write_string_fragment<W>(&mut self, writer: &mut W, fragment: &str) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        let mut start = 0;
        for (index, ch) in fragment.char_indices() {
            if ch.is_ascii() {
                continue;
            }
            if start < index {
                writer.write_all(&fragment.as_bytes()[start..index])?;
            }
            let mut utf16 = [0; 2];
            for code_unit in ch.encode_utf16(&mut utf16) {
                write!(writer, "\\u{code_unit:04x}")?;
            }
            start = index + ch.len_utf8();
        }
        if start < fragment.len() {
            writer.write_all(&fragment.as_bytes()[start..])?;
        }
        Ok(())
    }
}

/// turn-metadata 进入请求头和 client_metadata 字符串前使用纯 ASCII JSON。
pub fn to_ascii_json_string<T>(value: &T) -> serde_json::Result<String>
where
    T: Serialize + ?Sized,
{
    let mut bytes = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut bytes, AsciiJsonFormatter);
    value.serialize(&mut serializer)?;
    String::from_utf8(bytes)
        .map_err(|error| serde_json::Error::io(io::Error::new(io::ErrorKind::InvalidData, error)))
}

#[cfg(test)]
mod tests {
    use super::to_ascii_json_string;
    use serde_json::json;

    #[test]
    fn turn_metadata_uses_ascii_and_preserves_field_order() {
        let value = json!({"installation_id": "东京", "workspaces": {"🚀": {}}});
        assert_eq!(
            to_ascii_json_string(&value).unwrap(),
            r#"{"installation_id":"\u4e1c\u4eac","workspaces":{"\ud83d\ude80":{}}}"#
        );
    }
}
