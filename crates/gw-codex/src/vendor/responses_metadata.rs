// 来源：openai/codex core/src/responses_metadata.rs、core/src/turn_metadata.rs、utils/string/src/json.rs，tag rust-v0.178.0。
// 已修改：保留元数据字段名、workspaces 形态及 ASCII JSON 序列化，生成入口改为改写调用方提供的 Value。

use std::io;

use serde::Serialize;
use serde_json::{Map, Value};

use super::headers::{X_CODEX_INSTALLATION_ID_HEADER, X_CODEX_TURN_METADATA_HEADER};

pub const GUARDIAN_RECORDED_ITEMS_KEY: &str = "guardian_recorded_items";
pub const INSTALLATION_ID_KEY: &str = "installation_id";
pub const SESSION_ID_KEY: &str = "session_id";
pub const THREAD_ID_KEY: &str = "thread_id";
pub const GUARDIAN_CLASSIFIER_SOURCE_THREAD_ID_KEY: &str = "guardian_classifier_source_thread_id";
pub const AGENT_NAME_KEY: &str = "agent_name";
pub const TURN_ID_KEY: &str = "turn_id";
pub const WINDOW_ID_KEY: &str = "window_id";
pub const WINDOW_NUMBER_KEY: &str = "window_number";
pub const CONTEXT_WINDOW_ID_KEY: &str = "context_window_id";
pub const REQUEST_KIND_KEY: &str = "request_kind";
pub const HISTORY_INITIALIZATION_KEY: &str = "history_initialization";
pub const FORKED_FROM_THREAD_ID_KEY: &str = "forked_from_thread_id";
pub const FORKED_FROM_ORDINAL_EXCLUSIVE_KEY: &str = "forked_from_ordinal_exclusive";
pub const PARENT_THREAD_ID_KEY: &str = "parent_thread_id";
pub const PARENT_TURN_ID_KEY: &str = "parent_turn_id";
pub const PARENT_RESPONSE_ID_KEY: &str = "parent_response_id";
pub const ROOT_TURN_ID_KEY: &str = "root_turn_id";
pub const SUBAGENT_KIND_KEY: &str = "subagent_kind";
pub const THREAD_SOURCE_KEY: &str = "thread_source";
pub const TURN_TRIGGER_KEY: &str = "turn_trigger";
pub const WORKSPACES_KEY: &str = "workspaces";
pub const TOOL_NAMESPACES_INFO_KEY: &str = "tool_namespaces_info";
pub const ASSOCIATED_REMOTE_URLS_KEY: &str = "associated_remote_urls";
pub const LATEST_GIT_COMMIT_HASH_KEY: &str = "latest_git_commit_hash";
pub const HAS_CHANGES_KEY: &str = "has_changes";
pub const SANDBOX_KEY: &str = "sandbox";
pub const SANDBOX_MODE_KEY: &str = "sandbox_mode";
pub const AUTO_REVIEW_ENABLED_KEY: &str = "auto_review_enabled";
pub const NODE_REPL_AUTO_REVIEW_REQUIRED_KEY: &str = "node_repl_auto_review_required";
pub const NODE_REPL_DISABLED_KEY: &str = "node_repl_disabled";
pub const TURN_STARTED_AT_UNIX_MS_KEY: &str = "turn_started_at_unix_ms";
pub const HISTORY_INGEST_REQUESTED_KEY: &str = "history_ingest_requested";
pub const ANALYTICS_ENABLED_KEY: &str = "analytics_enabled";
pub const COMPACTION_KEY: &str = "compaction";
pub const MODEL_KEY: &str = "model";
pub const REASONING_EFFORT_KEY: &str = "reasoning_effort";
pub const WORKSPACE_KIND_KEY: &str = "workspace_kind";
pub const GUARDIAN_CREDITS_REQUESTED_KEY: &str = "guardian_credits_requested";
pub const WS_STREAM_START_MS_KEY: &str = "x-codex-ws-stream-request-start-ms";
pub const WS_LITE_HEADER_KEY: &str = "ws_request_header_x_openai_internal_codex_responses_lite";
pub const X_OPENAI_SUBAGENT_KEY: &str = "x-openai-subagent";
pub const X_CODEX_PARENT_THREAD_ID_KEY: &str = "x-codex-parent-thread-id";
pub const WS_CLIENT_SESSION_KEY: &str = "ws_request_header_oai_client_session";
pub const WS_TRACEPARENT_KEY: &str = "ws_request_header_traceparent";
pub const WS_TRACESTATE_KEY: &str = "ws_request_header_tracestate";

/// 官方 `codex-cli 0.178.0` WS 正式帧 `client_metadata` 严格键白名单（禁止任何未知键与历史废弃 `mcp_attribution` 透传）。
pub const ALLOWED_CLIENT_METADATA_KEYS: &[&str] = &[
    "x-codex-installation-id",
    "x-codex-window-id",
    "session_id",
    "thread_id",
    "turn_id",
    "x-openai-subagent",
    "x-codex-parent-thread-id",
    "parent_turn_id",
    "parent_response_id",
    "root_turn_id",
    "x-codex-turn-metadata",
    "x-codex-turn-state",
    "x-codex-ws-stream-request-start-ms",
    "ws_request_header_x_openai_internal_codex_responses_lite",
    "ws_request_header_oai_client_session",
    "ws_request_header_traceparent",
    "ws_request_header_tracestate",
    "guardian_credits_requested",
];

/// 官方 `codex-cli 0.178.0` WS 预热帧 `client_metadata` 正向白名单（不含正式轮专属 `root_turn_id` 与 `parent_response_id`）。
pub const PREWARM_ALLOWED_CLIENT_METADATA_KEYS: &[&str] = &[
    "x-codex-installation-id",
    "x-codex-window-id",
    "session_id",
    "thread_id",
    "turn_id",
    "x-openai-subagent",
    "x-codex-parent-thread-id",
    "parent_turn_id",
    "x-codex-turn-metadata",
    "x-codex-turn-state",
    "x-codex-ws-stream-request-start-ms",
    "ws_request_header_x_openai_internal_codex_responses_lite",
    "ws_request_header_oai_client_session",
    "ws_request_header_traceparent",
    "ws_request_header_tracestate",
    "guardian_credits_requested",
];

/// 官方 `codex-cli 0.178.0` HTTP POST `/backend-api/codex/responses` `client_metadata` 正向白名单：
/// 严格不含 WS 专属键（`x-codex-turn-state`、`x-codex-ws-stream-request-start-ms`、`ws_request_header_*`）。
pub const HTTP_ALLOWED_CLIENT_METADATA_KEYS: &[&str] = &[
    "x-codex-installation-id",
    "x-codex-window-id",
    "session_id",
    "thread_id",
    "turn_id",
    "x-openai-subagent",
    "x-codex-parent-thread-id",
    "parent_turn_id",
    "parent_response_id",
    "root_turn_id",
    "x-codex-turn-metadata",
    "guardian_credits_requested",
];

/// 官方 `codex-cli 0.178.0` `CodexTurnMetadataPayload`（`core/src/responses_metadata.rs:711-774`）
/// 精确字段顺序与正向白名单：`compaction` 严格位于扁平化 `extra`（`model`/`reasoning_effort`/`workspace_kind`）之前。
pub const ALLOWED_TURN_METADATA_KEYS: &[&str] = &[
    "guardian_recorded_items",
    "installation_id",
    "session_id",
    "thread_id",
    "guardian_classifier_source_thread_id",
    "agent_name",
    "turn_id",
    "window_id",
    "window_number",
    "context_window_id",
    "request_kind",
    "history_initialization",
    "forked_from_thread_id",
    "forked_from_ordinal_exclusive",
    "parent_thread_id",
    "parent_turn_id",
    "root_turn_id",
    "subagent_kind",
    "thread_source",
    "turn_trigger",
    "sandbox",
    "sandbox_mode",
    "auto_review_enabled",
    "node_repl_auto_review_required",
    "node_repl_disabled",
    "workspaces",
    "tool_namespaces_info",
    "turn_started_at_unix_ms",
    "history_ingest_requested",
    "analytics_enabled",
    "compaction",
    "model",
    "reasoning_effort",
    "workspace_kind",
];

/// 官方 `codex-cli 0.178.0` HTTP/WS 请求头 `x-codex-turn-metadata` 兼容头白名单
/// （对齐 `responses_metadata.rs:467-474`：请求头剥离无界 `tool_namespaces_info`，仅保留在 body `client_metadata` 中）。
pub const HEADER_ALLOWED_TURN_METADATA_KEYS: &[&str] = &[
    "guardian_recorded_items",
    "installation_id",
    "session_id",
    "thread_id",
    "guardian_classifier_source_thread_id",
    "agent_name",
    "turn_id",
    "window_id",
    "window_number",
    "context_window_id",
    "request_kind",
    "history_initialization",
    "forked_from_thread_id",
    "forked_from_ordinal_exclusive",
    "parent_thread_id",
    "parent_turn_id",
    "root_turn_id",
    "subagent_kind",
    "thread_source",
    "turn_trigger",
    "sandbox",
    "sandbox_mode",
    "auto_review_enabled",
    "node_repl_auto_review_required",
    "node_repl_disabled",
    "workspaces",
    "turn_started_at_unix_ms",
    "history_ingest_requested",
    "analytics_enabled",
    "compaction",
    "model",
    "reasoning_effort",
    "workspace_kind",
];

/// 官方 `codex-cli 0.178.0` 预热阶段（WS 握手与 prewarm 帧）`TurnMetadata` 正向白名单
/// （不含正式轮专属的 `root_turn_id`、`turn_trigger`、`workspaces`、`tool_namespaces_info`、`turn_started_at_unix_ms`、`compaction`）。
pub const PREWARM_ALLOWED_TURN_METADATA_KEYS: &[&str] = &[
    "guardian_recorded_items",
    "installation_id",
    "session_id",
    "thread_id",
    "guardian_classifier_source_thread_id",
    "agent_name",
    "turn_id",
    "window_id",
    "window_number",
    "context_window_id",
    "request_kind",
    "history_initialization",
    "forked_from_thread_id",
    "forked_from_ordinal_exclusive",
    "parent_thread_id",
    "parent_turn_id",
    "subagent_kind",
    "thread_source",
    "sandbox",
    "sandbox_mode",
    "auto_review_enabled",
    "node_repl_auto_review_required",
    "node_repl_disabled",
    "history_ingest_requested",
    "analytics_enabled",
    "model",
    "reasoning_effort",
    "workspace_kind",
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

    fn write_raw_fragment<W>(&mut self, writer: &mut W, fragment: &str) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        // RFC 8259 合法 JSON 片段中非 ASCII 字符只可能出现在字符串字面量内，
        // 统一复用 write_string_fragment 将嵌套 Box<RawValue> / RawObject 中的非 ASCII 强制转义为 \uXXXX。
        self.write_string_fragment(writer, fragment)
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
        // 回归(Round2 P0-1)：RawObject / Box<RawValue> 也必须经 write_raw_fragment 强制转义非 ASCII，绝不泄漏原始 UTF-8。
        let raw_obj = crate::raw_json::RawObject::parse(
            r#"{"installation_id":"id-1","workspaces":{"C:\\Users\\中文\\repo":{"associated_remote_urls":{"远程":"https://example.com/🚀"}}}}"#,
        )
        .unwrap();
        let encoded = to_ascii_json_string(&raw_obj).unwrap();
        assert!(encoded.is_ascii(), "RawObject 输出必须纯 ASCII: {encoded}");
        assert!(encoded.contains(r"\u4e2d\u6587"));
        assert!(encoded.contains(r"\u8fdc\u7a0b"));
        assert!(encoded.contains(r"\ud83d\ude80"));
    }
}
