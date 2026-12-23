//! 将客户端 Responses 原文确定性地绑定到账号自己的 Codex 身份（对齐 `codex-cli 0.177.3`）。

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::identity::CodexIdentity;
use crate::json_patch::{patch_json_strings, JsonPatchError, StringKind};
use crate::raw_json::RawObject;
use crate::vendor::headers::{
    ACCEPT_ENCODING_HEADER, AUTHORIZATION_HEADER, CHATGPT_ACCOUNT_ID_HEADER, DEFAULT_EXCLUDE,
    DEFAULT_EXCLUDE_STREAM_FIELDS, DEFAULT_HTTP_ACCEPT_ENCODING, OPENAI_BETA_HEADER,
    ORIGINATOR_HEADER, RESPONSES_WEBSOCKETS_BETA, USER_AGENT_HEADER, VERSION_HEADER,
    X_CODEX_BETA_FEATURES_HEADER, X_CODEX_EXCLUDE_HEADER, X_CODEX_EXCLUDE_STREAM_FIELDS_HEADER,
    X_CODEX_GUARDIAN_HEADER, X_CODEX_INSTALLATION_ID_HEADER, X_CODEX_ROUTING_HINT_HEADER,
    X_CODEX_TURN_METADATA_HEADER, X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER,
    X_OPENAI_MEMGEN_REQUEST_HEADER, X_OPENAI_SUBAGENT_HEADER,
};
use crate::vendor::responses_metadata::{
    to_ascii_json_string, AGENT_NAME_KEY, ALLOWED_COMPACTION_METADATA_KEYS,
    ALLOWED_TURN_METADATA_KEYS, ANALYTICS_ENABLED_KEY, ASSOCIATED_REMOTE_URLS_KEY, COMPACTION_KEY,
    HAS_CHANGES_KEY, HEADER_ALLOWED_TURN_METADATA_KEYS, INSTALLATION_ID_KEY,
    LATEST_GIT_COMMIT_HASH_KEY, PREWARM_ALLOWED_TURN_METADATA_KEYS, REQUEST_KIND_KEY, SANDBOX_KEY,
    SANDBOX_MODE_KEY, TOOL_NAMESPACES_INFO_KEY, TURN_ID_KEY, TURN_TRIGGER_KEY, WORKSPACES_KEY,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetTransport {
    Http,
    WsHandshake,
    WsFrame,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RewriteOptions {
    /// 是否保留/启用 `x-codex-turn-metadata` 中的 `"analytics_enabled": true`。
    /// 默认 `false`（关闭 analytics 上报声明，与禁用 `/codex/analytics-events` 一致）。
    pub analytics_enabled: bool,
    /// B14：为 `true` 时，WS Upgrade 握手头保留当前轮真实 `request_kind: "turn"` 与 `turn_id`
    /// （用于轮内断线重连，对齐官方 `core/src/client.rs:2560-2589`）；
    /// 默认 `false`，按初始预热建连将握手头规整为 `request_kind: "prewarm"` / `turn_id: ""`。
    pub ws_handshake_turn_metadata: bool,
}

/// HTTP 传输层在已有请求头之后依次追加 host、content-length。
pub const HTTP_TRANSPORT_GENERATED_HEADERS: &[&str] = &["host", "content-length"];
/// WebSocket 传输层把 Host 放在第 1 位、Sec-WebSocket-Key 放在第 5 位。
pub const WS_TRANSPORT_GENERATED_HEADERS: &[&str] = &["Host", "Sec-WebSocket-Key"];

/// 干净无规律的拟真开发者名，用于消除 `/home/codex` 与 `device-<8hex>` 水印。
const CLEAN_USERNAMES: &[&str] = &[
    "alex", "dev", "david", "liam", "noah", "sam", "ryan", "lucas", "daniel", "kevin", "chris",
    "marcus", "eric", "jason", "owen", "nate", "evan", "ethan", "leo", "max", "ben", "jack",
    "adam", "cole", "ian", "paul", "mark", "sean", "nick", "jake", "tom", "will",
];

#[derive(Clone, Debug, PartialEq)]
pub struct RewrittenRequest {
    /// 只含白名单头；host、content-length、sec-websocket-key 由传输层按上述位置补齐。
    pub headers: Vec<(String, String)>,
    /// 只打字符串补丁的原始 JSON，其他 token 和空白保持原样。
    pub body: String,
    /// 未进入白名单或交由传输层生成的输入头名称，不包含头值。
    pub dropped_headers: Vec<String>,
}

#[derive(Debug, Error)]
pub enum RewriteError {
    #[error("Responses 请求体必须是 JSON object")]
    BodyNotObject,
    #[error("Responses 请求体 JSON 无效：{0}")]
    RequestJson(serde_json::Error),
    #[error("client_metadata 必须是 JSON object")]
    ClientMetadataNotObject,
    #[error("{0} 中的 turn-metadata 不是 JSON object")]
    TurnMetadataNotObject(&'static str),
    #[error("无法解析 {location} 中的 turn-metadata：{source}")]
    TurnMetadataJson {
        location: &'static str,
        source: serde_json::Error,
    },
    #[error("{0}")]
    JsonPatch(String),
}

/// 只替换身份和本地环境信息（默认 `analytics_enabled: false`），会话、缓存及路由字段继续使用调用方值。
pub fn rewrite(
    body: &str,
    client_headers: &[(String, String)],
    transport: TargetTransport,
    identity: &CodexIdentity,
    chatgpt_account_id: &str,
    access_token: &str,
) -> Result<RewrittenRequest, RewriteError> {
    rewrite_with_options(
        body,
        client_headers,
        transport,
        identity,
        chatgpt_account_id,
        access_token,
        &RewriteOptions::default(),
    )
}

/// 带配置选项的请求改写（支持热配 `analytics_enabled`）。
pub fn rewrite_with_options(
    body: &str,
    client_headers: &[(String, String)],
    transport: TargetTransport,
    identity: &CodexIdentity,
    chatgpt_account_id: &str,
    access_token: &str,
    options: &RewriteOptions,
) -> Result<RewrittenRequest, RewriteError> {
    let parsed_body: Value = serde_json::from_str(body).map_err(RewriteError::RequestJson)?;
    if !parsed_body.is_object() {
        return Err(RewriteError::BodyNotObject);
    }
    if parsed_body
        .get("client_metadata")
        .is_some_and(|value| !value.is_object())
    {
        return Err(RewriteError::ClientMetadataNotObject);
    }

    let header_turn = parse_header_turn_metadata(client_headers)?;
    let body_turn = parse_body_turn_metadata(&parsed_body)?;
    let source_installation = body_turn
        .as_ref()
        .and_then(|turn| turn.value.get(INSTALLATION_ID_KEY))
        .and_then(Value::as_str)
        .or_else(|| {
            header_turn
                .as_ref()
                .and_then(|turn| turn.value.get(INSTALLATION_ID_KEY))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            parsed_body
                .get("client_metadata")
                .and_then(|value| value.get(X_CODEX_INSTALLATION_ID_HEADER))
                .and_then(Value::as_str)
        });
    let already_bound = source_installation == Some(identity.installation_id.as_str());
    let mapper = PathMapper::new(
        identity,
        already_bound,
        body_turn
            .iter()
            .map(|turn| &turn.value)
            .chain(header_turn.iter().map(|turn| &turn.value)),
    );

    let patched_body_turn = body_turn
        .as_ref()
        .map(|turn| patch_turn_metadata(&turn.raw, identity, &mapper, options, false, false))
        .transpose()?;

    // 初始预热建连的 WS 握手头恒为 `request_kind: "prewarm"`、`turn_id: ""`；
    // 轮内断线重连（`options.ws_handshake_turn_metadata == true`）须保留真实 `request_kind: "turn"` 与 `turn_id`
    // （对齐官方 0.178.0 `core/src/client.rs:2560-2589`）。
    // 所有 HTTP/WS 兼容头均按官方 `responses_metadata.rs:467-474` 剥离无界 `tool_namespaces_info`。
    let force_prewarm_handshake = !options.ws_handshake_turn_metadata;
    let patched_header_turn = if transport == TargetTransport::WsHandshake {
        match body_turn.as_ref().or(header_turn.as_ref()) {
            Some(turn) => Some(patch_turn_metadata(
                &turn.raw,
                identity,
                &mapper,
                options,
                force_prewarm_handshake,
                true,
            )?),
            None => None,
        }
    } else {
        match header_turn.as_ref().or(body_turn.as_ref()) {
            Some(turn) => Some(patch_turn_metadata(
                &turn.raw,
                identity,
                &mapper,
                options,
                false,
                true,
            )?),
            None => None,
        }
    };

    let patched_body = patch_json_strings(body, false, |path, value, kind| {
        if kind != StringKind::Value {
            return None;
        }
        if path == ["client_metadata", X_CODEX_INSTALLATION_ID_HEADER] {
            return (value != identity.installation_id).then(|| identity.installation_id.clone());
        }
        if path == ["client_metadata", X_CODEX_TURN_METADATA_HEADER] {
            return patched_body_turn
                .as_ref()
                .filter(|patched| patched.as_str() != value)
                .cloned();
        }
        patch_body_content_or_tool_string(&parsed_body, path, value, &mapper, identity)
    })
    .map_err(json_patch_error)?;

    let body_model = parsed_body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let body_service_tier = parsed_body
        .get("service_tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| crate::translator::ALLOWED_WIRE_SERVICE_TIERS.contains(s));
    let body_guardian_kind = crate::translator::guardian_kind_from_json(&parsed_body);
    let header_guardian_kind = crate::translator::guardian_kind_from_headers(client_headers);
    let guardian_kind = match (header_guardian_kind, body_guardian_kind) {
        (Some(crate::translator::GuardianKind::Classifier), _)
        | (_, Some(crate::translator::GuardianKind::Classifier)) => {
            Some(crate::translator::GuardianKind::Classifier)
        }
        (h, b) => h.or(b),
    };
    let body_is_lite = if body_model.is_some_and(crate::translator::model_uses_responses_lite) {
        true
    } else if body_model.is_some_and(crate::translator::model_is_known_non_lite) {
        false
    } else {
        let explicit_lite_header = header_value(client_headers, X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER)
            .map(str::trim)
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
            || parsed_body
                .get("client_metadata")
                .and_then(|m| m.get("ws_request_header_x_openai_internal_codex_responses_lite"))
                .and_then(Value::as_str)
                .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        explicit_lite_header
            || guardian_kind == Some(crate::translator::GuardianKind::Classifier)
            || parsed_body
                .get("input")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        item.get("type").and_then(Value::as_str) == Some("additional_tools")
                    })
                })
    };

    let headers = match transport {
        TargetTransport::Http => ordered_http_headers(
            client_headers,
            identity,
            chatgpt_account_id,
            access_token,
            patched_header_turn.as_deref(),
            body_model,
            body_service_tier,
            body_is_lite,
            guardian_kind,
        ),
        TargetTransport::WsHandshake => ordered_ws_headers(
            client_headers,
            identity,
            chatgpt_account_id,
            access_token,
            patched_header_turn.as_deref(),
            body_model,
            body_service_tier,
            body_is_lite,
            guardian_kind,
        ),
        TargetTransport::WsFrame => Vec::new(),
    };
    let dropped_headers = client_headers
        .iter()
        .filter(|(name, _)| {
            !headers
                .iter()
                .any(|(emitted, _)| name.eq_ignore_ascii_case(emitted))
        })
        .map(|(name, _)| name.clone())
        .collect();
    Ok(RewrittenRequest {
        headers,
        body: patched_body,
        dropped_headers,
    })
}

/// 供 `translator.rs` 在重写 `installation_id` 后同步完成 `workspaces`、git remote 与 `<environment_context>`
/// 路径脱敏，避免 `translator` 提前覆写 `installation_id` 导致后续 `rewrite_with_options` 误判 `already_bound = true` 而漏改写。
pub(crate) fn rewrite_body_environment(
    body: &str,
    source_installation: Option<&str>,
    identity: &CodexIdentity,
    analytics_enabled: bool,
) -> Result<(String, Option<String>), RewriteError> {
    let parsed_body: Value = serde_json::from_str(body).map_err(RewriteError::RequestJson)?;
    if !parsed_body.is_object() {
        return Err(RewriteError::BodyNotObject);
    }
    let body_turn = parse_body_turn_metadata(&parsed_body)?;
    let already_bound = source_installation == Some(identity.installation_id.as_str());
    let mapper = PathMapper::new(
        identity,
        already_bound,
        body_turn.iter().map(|turn| &turn.value),
    );
    let options = RewriteOptions {
        analytics_enabled,
        ..RewriteOptions::default()
    };
    let patched_body_turn = body_turn
        .as_ref()
        .map(|turn| patch_turn_metadata(&turn.raw, identity, &mapper, &options, false, false))
        .transpose()?;
    let patched_header_turn = body_turn
        .as_ref()
        .map(|turn| patch_turn_metadata(&turn.raw, identity, &mapper, &options, false, true))
        .transpose()?;

    let patched_body = patch_json_strings(body, false, |path, value, kind| {
        if kind != StringKind::Value {
            return None;
        }
        if path == ["client_metadata", X_CODEX_TURN_METADATA_HEADER] {
            return patched_body_turn
                .as_ref()
                .filter(|patched| patched.as_str() != value)
                .cloned();
        }
        patch_body_content_or_tool_string(&parsed_body, path, value, &mapper, identity)
    })
    .map_err(json_patch_error)?;
    Ok((patched_body, patched_header_turn))
}

/// HTTP 发送端使用与官方 `codex 0.178.0` 一致的流式 `zstd::stream::encode_all(body, 3)`（level 3）；
/// 相比 `zstd::bulk::compress`，与官方帧头布局完全一致。
pub fn encode_http_body(body: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(body, 3).expect("Responses JSON 的 zstd 压缩失败")
}

/// 判断路径是否为历史遗留的 `/home/codex`、`/Users/codex` 或 `C:\Users\codex` 固定水印路径。
pub(crate) fn is_watermark_home_path(path: &str) -> bool {
    let normalized = path.trim().replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    lower == "/home/codex"
        || lower.starts_with("/home/codex/")
        || lower == "/users/codex"
        || lower.starts_with("/users/codex/")
        || lower == "c:/users/codex"
        || lower.starts_with("c:/users/codex/")
}

fn is_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || path.contains('\\')
}

/// 去除历史遗留的 `/home/codex` 与 `/Users/codex` 固定路径水印，并按账号 OS 生成匹配的干净目录。
pub(crate) fn effective_home_dir(identity: &CodexIdentity) -> String {
    let trimmed = identity.home_dir.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || is_watermark_home_path(trimmed) {
        let digest = Sha256::digest(
            format!("gw-codex/home-user/v1\0{}", identity.installation_id).as_bytes(),
        );
        let username = CLEAN_USERNAMES[usize::from(digest[0]) % CLEAN_USERNAMES.len()];
        match identity.runtime_os() {
            "macos" => format!("/Users/{username}"),
            "windows" => format!("C:\\Users\\{username}"),
            _ => format!("/home/{username}"),
        }
    } else {
        trimmed.to_owned()
    }
}

/// 根据 `originator` 推导缺省 `turn_trigger`（对齐官方 `0.178.0` `tui/src/chatwidget/input_submission.rs:559`
/// 与 `OpenAI.Codex` Desktop 实包：`codex-tui` 恒为 `"user"`，绝不虚构 `"tui"`）。
pub(crate) fn expected_turn_trigger(originator: &str) -> &'static str {
    if originator.eq_ignore_ascii_case("codex_exec") {
        "exec"
    } else if originator.eq_ignore_ascii_case("Codex Desktop")
        || originator.eq_ignore_ascii_case("codex_desktop")
    {
        "composer"
    } else {
        "user"
    }
}

/// 判断 `turn_trigger` 是否属于官方 `0.178.0` 或 `OpenAI.Codex` Desktop 合法取值（严禁历史虚构 `"tui"`）。
pub(crate) fn is_valid_official_turn_trigger(trigger: &str) -> bool {
    matches!(
        trigger,
        "user"
            | "composer"
            | "composer_queue"
            | "composer_predictions"
            | "exec"
            | "queue"
            | "goal"
            | "realtime"
            | "daemon_recovery"
            | "memory_consolidation"
            | "safety_recourse_follow_up"
            | "safety_buffer_retry"
            | "guardian_review"
            | "guardian_classifier"
            | "guardian_housekeeper"
            | "edit_user_message"
            | "reconnect"
            | "final_answer_resampling"
            | "plan_implementation"
            | "send_user_message_async_question"
            | "automation"
    ) || trigger.starts_with("automation_cron_")
        || trigger.starts_with("automation_heartbeat_")
}

/// 结合目标账号的 `originator` 校验 `turn_trigger` 是否与产品线一致：
/// - `codex_exec`：保留 `"exec"` 及后台守护/审查触发器；
/// - `Codex Desktop`：允许 Desktop/通用触发器，但不允许 `"exec"`；
/// - `codex-tui`（CLI）：允许 TUI/通用触发器（`"user"`/`"queue"`/`"goal"`/`"realtime"` 等），
///   但将跨产品线传入的 `"exec"` / `"composer"` / `"automation*"` 或历史虚构 `"tui"` 校正为 `"user"`。
pub(crate) fn is_valid_turn_trigger_for_originator(trigger: &str, originator: &str) -> bool {
    if !is_valid_official_turn_trigger(trigger) {
        return false;
    }
    if originator.eq_ignore_ascii_case("codex_exec") {
        !matches!(
            trigger,
            "composer" | "composer_queue" | "composer_predictions" | "edit_user_message" | "automation"
        ) && !trigger.starts_with("automation_cron_")
            && !trigger.starts_with("automation_heartbeat_")
    } else if crate::identity::is_desktop_originator(originator) {
        trigger != "exec"
    } else {
        !matches!(
            trigger,
            "exec"
                | "composer"
                | "composer_queue"
                | "composer_predictions"
                | "edit_user_message"
                | "automation"
        ) && !trigger.starts_with("automation_cron_")
            && !trigger.starts_with("automation_heartbeat_")
    }
}

/// 生成干净、无 `device-<8hex>` 水印的确定性 GitHub 命名空间。
pub(crate) fn clean_git_owner(installation_id: &str) -> String {
    let digest = Sha256::digest(format!("gw-codex/git-owner/v1\0{installation_id}").as_bytes());
    let base = CLEAN_USERNAMES[usize::from(digest[0]) % CLEAN_USERNAMES.len()];
    let mid = (b'a' + (digest[1] % 26)) as char;
    let num = u16::from(digest[2]) % 90 + 10;
    format!("{base}-{mid}{num}")
}

fn json_patch_error(error: JsonPatchError) -> RewriteError {
    RewriteError::JsonPatch(error.to_string())
}

struct ParsedTurn {
    raw: String,
    value: Value,
}

fn parse_body_turn_metadata(body: &Value) -> Result<Option<ParsedTurn>, RewriteError> {
    let Some(raw) = body
        .get("client_metadata")
        .and_then(|value| value.get(X_CODEX_TURN_METADATA_HEADER))
    else {
        return Ok(None);
    };
    let raw = raw
        .as_str()
        .ok_or(RewriteError::TurnMetadataNotObject("client_metadata"))?;
    parse_turn_metadata(raw, "client_metadata").map(Some)
}

fn parse_header_turn_metadata(
    headers: &[(String, String)],
) -> Result<Option<ParsedTurn>, RewriteError> {
    header_value(headers, X_CODEX_TURN_METADATA_HEADER)
        .map(|raw| parse_turn_metadata(raw, "请求头"))
        .transpose()
}

fn parse_turn_metadata(raw: &str, location: &'static str) -> Result<ParsedTurn, RewriteError> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|source| RewriteError::TurnMetadataJson { location, source })?;
    if !value.is_object() {
        return Err(RewriteError::TurnMetadataNotObject(location));
    }
    Ok(ParsedTurn {
        raw: raw.to_owned(),
        value,
    })
}

fn patch_turn_metadata(
    raw: &str,
    identity: &CodexIdentity,
    mapper: &PathMapper,
    options: &RewriteOptions,
    force_prewarm: bool,
    for_header: bool,
) -> Result<String, RewriteError> {
    let src = RawObject::parse(raw).map_err(|source| RewriteError::TurnMetadataJson {
        location: "turn-metadata",
        source,
    })?;

    // 严格从全新 RawObject::new() 按正向白名单与官方 `0.178.0` 结构体键序重建（零黑名单删除、零未知键透传）。
    let allowed_keys = if force_prewarm {
        PREWARM_ALLOWED_TURN_METADATA_KEYS
    } else if for_header {
        HEADER_ALLOWED_TURN_METADATA_KEYS
    } else {
        ALLOWED_TURN_METADATA_KEYS
    };
    let mut object = RawObject::new();
    for &key in allowed_keys {
        if force_prewarm && key == TURN_ID_KEY {
            let _ = object.set(TURN_ID_KEY, "");
            continue;
        }
        if force_prewarm && key == REQUEST_KIND_KEY {
            let _ = object.set(REQUEST_KIND_KEY, "prewarm");
            continue;
        }
        let Some(raw_val) = src.get(key) else {
            continue;
        };
        if key == WORKSPACES_KEY {
            if let Ok(Value::Object(ws_map)) = serde_json::from_str::<Value>(raw_val.get()) {
                let mut clean_ws = RawObject::new();
                for (ws_path, entry_val) in &ws_map {
                    if let Some(entry_obj) = entry_val.as_object() {
                        let mut clean_entry = RawObject::new();
                        if let Some(remotes) = entry_obj
                            .get(ASSOCIATED_REMOTE_URLS_KEY)
                            .and_then(Value::as_object)
                        {
                            let mut clean_remotes = RawObject::new();
                            for (rk, rv) in remotes {
                                if let Some(rs) = rv.as_str() {
                                    let _ = clean_remotes.set(rk, rs);
                                }
                            }
                            if !clean_remotes.is_empty() {
                                let _ =
                                    clean_entry.set(ASSOCIATED_REMOTE_URLS_KEY, &clean_remotes);
                            }
                        }
                        if let Some(hash) = entry_obj
                            .get(LATEST_GIT_COMMIT_HASH_KEY)
                            .and_then(Value::as_str)
                        {
                            let _ = clean_entry.set(LATEST_GIT_COMMIT_HASH_KEY, hash);
                        }
                        if let Some(hc) = entry_obj.get(HAS_CHANGES_KEY).and_then(Value::as_bool) {
                            let _ = clean_entry.set(HAS_CHANGES_KEY, &hc);
                        }
                        let _ = clean_ws.set(ws_path, &clean_entry);
                    }
                }
                let _ = object.set(WORKSPACES_KEY, &clean_ws);
            }
            continue;
        }
        if key == TOOL_NAMESPACES_INFO_KEY {
            if let Ok(ns_val) = serde_json::from_str::<Value>(raw_val.get()) {
                if let Some(clean_ns) = crate::translator::sanitize_tool_namespaces_info_value(&ns_val) {
                    let _ = object.set(TOOL_NAMESPACES_INFO_KEY, &clean_ns);
                }
            }
            continue;
        }
        if key == COMPACTION_KEY {
            if let Ok(comp_src) = RawObject::parse(raw_val.get()) {
                let mut clean_comp = RawObject::new();
                let mut has_any = false;
                for &ck in ALLOWED_COMPACTION_METADATA_KEYS {
                    if let Some(cv) = comp_src.get_str(ck) {
                        let trimmed = cv.trim();
                        if !trimmed.is_empty()
                            && trimmed.len() <= 64
                            && trimmed
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                        {
                            let _ = clean_comp.set(ck, trimmed);
                            has_any = true;
                        }
                    }
                }
                if has_any {
                    let _ = object.set(COMPACTION_KEY, &clean_comp);
                }
            }
            continue;
        }
        object.set_raw(key, raw_val.to_owned());
    }

    // 强制校正 analytics_enabled（默认 false，热配开启时为 true）。
    if object.get(ANALYTICS_ENABLED_KEY).is_some() {
        let current = object
            .get(ANALYTICS_ENABLED_KEY)
            .and_then(|v| serde_json::from_str::<bool>(v.get()).ok());
        if current != Some(options.analytics_enabled) {
            let _ = object.set(ANALYTICS_ENABLED_KEY, &options.analytics_enabled);
        }
    }

    // 校正 sandbox 与账号 OS 一致（Linux 统一 seccomp，macOS 为 seatbelt，Windows 为 windows_sandbox / windows_mxc / windows_elevated）。
    // 遵循官方 `sandbox_tags.rs:64-92`：sandbox_mode=danger-full-access 允许 "none"，
    // sandbox_mode=external-sandbox（或显式 "external"）允许 "external"，Windows 下允许 "windows_elevated"。
    if let Some(current_sandbox) = object.get_str(SANDBOX_KEY) {
        let mode = object.get_str(SANDBOX_MODE_KEY);
        let danger_full_access = mode.as_deref() == Some("danger-full-access");
        let external_sandbox =
            mode.as_deref() == Some("external-sandbox") || current_sandbox == "external";
        let target_sandbox = if danger_full_access {
            "none"
        } else if external_sandbox {
            "external"
        } else if identity.runtime_os() == "windows"
            && (matches!(
                current_sandbox.as_str(),
                "windows_sandbox" | "windows_elevated" | "none"
            ) || (identity.is_desktop_mode() && current_sandbox.as_str() == "windows_mxc"))
        {
            current_sandbox.as_str()
        } else {
            identity.sandbox_name()
        };
        if current_sandbox != target_sandbox {
            let _ = object.set(SANDBOX_KEY, target_sandbox);
        }
    }

    // 校正 agent_name：真 Codex 主代理恒为 "/root"（子代理为 "/root/..."），防止泄漏本地路径或 "/home/codex"。
    if let Some(agent_name) = object.get_str(AGENT_NAME_KEY) {
        if agent_name != "/root" && !agent_name.starts_with("/root/") {
            let _ = object.set(AGENT_NAME_KEY, "/root");
        }
    }

    // 校正 turn_trigger：保留与当前产品线（originator）一致的官方 0.178.0 合法值，
    // 对跨模式传入值（如 codex_exec -> codex-tui 的 "exec"）或历史虚构值（"tui"）校正为缺省值。
    if !force_prewarm {
        if let Some(current_trigger) = object.get_str(TURN_TRIGGER_KEY) {
            if !is_valid_turn_trigger_for_originator(&current_trigger, &identity.originator) {
                let expected = expected_turn_trigger(&identity.originator);
                let _ = object.set(TURN_TRIGGER_KEY, expected);
            }
        }
    }

    let structured = to_ascii_json_string(&object).unwrap_or_else(|_| object.to_json());
    let patched = patch_json_strings(&structured, true, |path, value, kind| {
        if kind == StringKind::Value && path == [INSTALLATION_ID_KEY] {
            return (value != identity.installation_id).then(|| identity.installation_id.clone());
        }
        if kind == StringKind::Key && path.len() == 2 && path[0] == WORKSPACES_KEY {
            let mapped = mapper.map_workspace(value);
            return (mapped != value).then_some(mapped);
        }
        if kind == StringKind::Value
            && path.len() == 3
            && path[0] == WORKSPACES_KEY
            && path[2] == LATEST_GIT_COMMIT_HASH_KEY
            && !mapper.already_bound
            && !value.trim().is_empty()
        {
            let mapped = map_git_commit_hash(value, &mapper.installation_id, &path[1]);
            return (mapped != value).then_some(mapped);
        }
        if kind == StringKind::Value
            && path.len() == 4
            && path[0] == WORKSPACES_KEY
            && path[2] == ASSOCIATED_REMOTE_URLS_KEY
        {
            let lower = value.to_ascii_lowercase();
            let should_map = !mapper.already_bound
                || lower.contains("/device-")
                || lower.contains(":device-");
            if should_map {
                let mapped = map_git_remote(value, &mapper.installation_id);
                return (mapped != value).then_some(mapped);
            }
        }
        None
    })
    .map_err(json_patch_error)?;
    Ok(bound_turn_metadata_json(patched))
}

/// 对齐官方 `0.178.0` `core/src/responses_metadata.rs:47-49, 636-708`：
/// 当 `x-codex-turn-metadata` 超过 `MAX_TURN_METADATA_BYTES = 8096` 时，优先保留 `origin` 与最短 remote URL，
/// 裁掉多余 `workspaces[*].associated_remote_urls` 条目以防上游 ResponsesAPI 400 拒收。
const MAX_TURN_METADATA_BYTES: usize = 8096;

/// 反序列化 `associated_remote_urls` 时容忍 `null`（官方 `Option<BTreeMap<_, _>>`），
/// 避免客户端传 `"associated_remote_urls": null` 时整个 `bound_turn_metadata_json` fail-open 超限。
fn deserialize_null_default_remote_urls<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = <Option<BTreeMap<String, Value>> as serde::Deserialize>::deserialize(deserializer)?;
    Ok(opt
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_owned())))
        .collect())
}

/// 对齐官方 `0.178.0` `core/src/responses_metadata.rs:195-202` 强类型字段声明顺序：
/// `associated_remote_urls` -> `latest_git_commit_hash` -> `has_changes`。
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct BoundedTurnMetadataWorkspace {
    #[serde(
        default,
        deserialize_with = "deserialize_null_default_remote_urls",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    associated_remote_urls: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest_git_commit_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    has_changes: Option<bool>,
}

fn bound_turn_metadata_json(full: String) -> String {
    if full.len() <= MAX_TURN_METADATA_BYTES {
        return full;
    }
    let Ok(mut root) = RawObject::parse(&full) else {
        return full;
    };
    let Some(ws_raw) = root.get(WORKSPACES_KEY) else {
        return full;
    };
    let Ok(orig_ws_map) =
        serde_json::from_str::<BTreeMap<String, BoundedTurnMetadataWorkspace>>(ws_raw.get())
    else {
        return full;
    };

    let mut stripped_ws = orig_ws_map.clone();
    let mut candidates: Vec<(String, String, String, usize)> = Vec::new();
    for (path, entry) in &orig_ws_map {
        if entry.associated_remote_urls.is_empty() {
            continue;
        }
        if let Some(stripped_entry) = stripped_ws.get_mut(path) {
            stripped_entry.associated_remote_urls.clear();
        }
        for (name, url) in &entry.associated_remote_urls {
            let entry_len = to_ascii_json_string(&(name, url))
                .map(|s| s.len().saturating_sub(2))
                .unwrap_or(name.len() + url.len() + 5);
            candidates.push((path.clone(), name.clone(), url.clone(), entry_len));
        }
    }
    if candidates.is_empty() {
        return full;
    }
    if root.set(WORKSPACES_KEY, &stripped_ws).is_err() {
        return full;
    }
    let base_json = to_ascii_json_string(&root).unwrap_or_else(|_| root.to_json());
    if base_json.len() > MAX_TURN_METADATA_BYTES {
        return full;
    }
    // origin 优先，其次按编码长度升序、路径与名称字典序（与 official bounded_turn_metadata_json 一致）
    candidates.sort_unstable_by(|a, b| {
        (a.1 != "origin")
            .cmp(&(b.1 != "origin"))
            .then_with(|| a.3.cmp(&b.3))
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    let mut best = base_json;
    for (path, name, url, _) in candidates {
        let mut trial = stripped_ws.clone();
        if let Some(entry_obj) = trial.get_mut(&path) {
            entry_obj.associated_remote_urls.insert(name, url);
        }
        let mut trial_root = root.clone();
        if trial_root.set(WORKSPACES_KEY, &trial).is_ok() {
            if let Ok(candidate_json) = to_ascii_json_string(&trial_root) {
                if candidate_json.len() <= MAX_TURN_METADATA_BYTES {
                    stripped_ws = trial;
                    best = candidate_json;
                }
            }
        }
    }
    best
}

struct PathMapper {
    home_dir: String,
    installation_id: String,
    already_bound: bool,
    mappings: Vec<(String, String)>,
}

impl PathMapper {
    fn new<'a>(
        identity: &CodexIdentity,
        already_bound: bool,
        turns: impl Iterator<Item = &'a Value>,
    ) -> Self {
        let home_dir = effective_home_dir(identity);
        let paths: BTreeSet<String> = turns
            .filter_map(|turn| turn.get(WORKSPACES_KEY).and_then(Value::as_object))
            .flat_map(|workspaces| workspaces.keys().cloned())
            .collect();
        let mut name_counts = BTreeMap::new();
        for path in &paths {
            *name_counts.entry(repository_name(path)).or_insert(0_usize) += 1;
        }
        let mut mappings: Vec<(String, String)> = paths
            .into_iter()
            .map(|path| {
                let is_legacy_watermark = is_watermark_home_path(&path);
                let os_mismatch = path_contradicts_home_os(&path, &home_dir);
                let mapped = if already_bound && !is_legacy_watermark && !os_mismatch {
                    path.clone()
                } else {
                    map_root_path(
                        &path,
                        &home_dir,
                        name_counts.get(&repository_name(&path)).copied() == Some(1),
                    )
                };
                (path, mapped)
            })
            .collect();
        // 长前缀优先，确保嵌套工作区（如 C:\repo 与 C:\repo\sub）匹配最具体的根目录。
        mappings.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        Self {
            home_dir,
            installation_id: identity.installation_id.clone(),
            already_bound,
            mappings,
        }
    }

    fn map_workspace(&self, path: &str) -> String {
        let is_legacy_watermark = is_watermark_home_path(path);
        let os_mismatch = path_contradicts_home_os(path, &self.home_dir);
        if self.already_bound && !is_legacy_watermark && !os_mismatch {
            return path.to_owned();
        }
        self.mappings
            .iter()
            .find(|(original, _)| original == path)
            .map(|(_, mapped)| mapped.clone())
            .unwrap_or_else(|| map_root_path(path, &self.home_dir, true))
    }

    fn map_path(&self, path: &str) -> String {
        let is_legacy_watermark = is_watermark_home_path(path);
        let os_mismatch = path_contradicts_home_os(path, &self.home_dir);
        if self.already_bound && !is_legacy_watermark && !os_mismatch {
            return path.to_owned();
        }
        if let Some((suffix, mapped)) = self
            .mappings
            .iter()
            .find_map(|(original, mapped)| strip_path_prefix(path, original).map(|s| (s, mapped)))
        {
            if suffix.is_empty() {
                return mapped.clone();
            }
            let normalized_suffix = if is_windows_path(mapped) {
                suffix.replace('/', "\\")
            } else {
                suffix.replace('\\', "/")
            };
            return format!("{mapped}{normalized_suffix}");
        }
        map_root_path(path, &self.home_dir, true)
    }

    fn mapped_username(&self) -> String {
        self.home_dir
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("dev")
            .to_owned()
    }

    /// 改写 `<skills_instructions>` 技能根目录、`SKILL.md` 路径与环境变量路径：
    /// 识别 `.codex/`、`.agents/`、`/skills/.system` 等技能结构并映射到账号家目录与目标 OS 分隔符。
    fn map_skill_or_home_path(&self, path: &str) -> String {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return path.to_owned();
        }
        let is_legacy_watermark = is_watermark_home_path(trimmed);
        let os_mismatch = path_contradicts_home_os(trimmed, &self.home_dir);
        if self.already_bound && !is_legacy_watermark && !os_mismatch {
            return trimmed.to_owned();
        }
        let normalized = trimmed.replace('\\', "/");
        let clean_home = self.home_dir.trim_end_matches(['/', '\\']);
        let sep = if is_windows_path(clean_home) { "\\" } else { "/" };
        for marker in ["/.codex/", "/.agents/", "/.config/"] {
            if let Some(pos) = normalized.to_ascii_lowercase().find(marker) {
                let tail = &normalized[pos..];
                let formatted = if sep == "\\" {
                    tail.replace('/', "\\")
                } else {
                    tail.to_owned()
                };
                return format!("{clean_home}{formatted}");
            }
        }
        if let Some(pos) = normalized.to_ascii_lowercase().find("/skills/") {
            let tail = &normalized[pos..];
            let formatted = if sep == "\\" {
                format!("\\.codex{}", tail.replace('/', "\\"))
            } else {
                format!("/.codex{tail}")
            };
            return format!("{clean_home}{formatted}");
        }
        if normalized.to_ascii_lowercase().ends_with("/skills") {
            return if sep == "\\" {
                format!("{clean_home}\\.codex\\skills")
            } else {
                format!("{clean_home}/.codex/skills")
            };
        }
        self.map_path(trimmed)
    }
}

fn path_contradicts_home_os(path: &str, home_dir: &str) -> bool {
    let trimmed = path.trim();
    if is_windows_path(home_dir) {
        trimmed.starts_with('/')
    } else {
        is_windows_path(trimmed)
    }
}

/// 匹配 `path` 是否等于或位于 `root` 之下；支持尾部 `/` 或 `\`、`\`/`/` 混用及 Windows 大小写不敏感前缀，
/// 返回以分隔符开头的相对后缀（完全相等时返回空串）。
fn strip_path_prefix<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let clean_root = root.trim_end_matches(['/', '\\']);
    if clean_root.is_empty() {
        return None;
    }
    let windows_root = is_windows_path(clean_root);
    let path_bytes = path.as_bytes();
    let root_bytes = clean_root.as_bytes();
    if path_bytes.len() < root_bytes.len() {
        return None;
    }
    for (&pb, &rb) in path_bytes.iter().zip(root_bytes.iter()) {
        let matched = if (pb == b'/' || pb == b'\\') && (rb == b'/' || rb == b'\\') {
            true
        } else if windows_root {
            pb.eq_ignore_ascii_case(&rb)
        } else {
            pb == rb
        };
        if !matched {
            return None;
        }
    }
    if !path.is_char_boundary(root_bytes.len()) {
        return None;
    }
    let rest = &path[root_bytes.len()..];
    if rest.is_empty() || rest == "/" || rest == "\\" {
        return Some("");
    }
    rest.chars()
        .next()
        .is_some_and(|ch| ch == '/' || ch == '\\')
        .then_some(rest)
}

fn map_root_path(path: &str, home_dir: &str, unique_name: bool) -> String {
    let name = repository_name(path);
    let name = if unique_name {
        name
    } else {
        format!("{name}-{}", short_hash(path))
    };
    let clean_home = home_dir.trim_end_matches(['/', '\\']);
    if is_windows_path(clean_home) {
        format!("{clean_home}\\src\\{name}")
    } else {
        format!("{clean_home}/src/{name}")
    }
}

fn repository_name(path: &str) -> String {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
        .unwrap_or("workspace")
        .chars()
        .map(|ch| if ch.is_control() { '_' } else { ch })
        .collect()
}

fn map_git_remote(remote: &str, installation_id: &str) -> String {
    let name = remote
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .rsplit(['/', ':'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("workspace");
    let owner = clean_git_owner(installation_id);
    format!("https://github.com/{owner}/{name}.git")
}

fn map_git_commit_hash(raw_hash: &str, installation_id: &str, ws_path: &str) -> String {
    let digest = Sha256::digest(
        format!("gw-codex/git-commit/v1\0{installation_id}\0{ws_path}\0{raw_hash}").as_bytes(),
    );
    digest[..20].iter().map(|b| format!("{b:02x}")).collect()
}

fn short_hash(value: &str) -> String {
    Sha256::digest(value.as_bytes())[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 仅允许对 `type == "message"`（或顶层字符串简写 `input`）的正文 `content` 字段执行环境标签改写，
/// 显式跳过 `additional_tools`、`tool_search_output`、工具 schema 与 `function_call`/`custom_tool_call` 参数。
fn is_rewritable_message_content_path(parsed_body: &Value, path: &[String]) -> bool {
    if path == ["input"] {
        return parsed_body.get("input").is_some_and(Value::is_string);
    }
    if path.first().map(String::as_str) != Some("input")
        || path.get(2).map(String::as_str) != Some("content")
    {
        return false;
    }
    let Some(idx) = path.get(1).and_then(|s| s.parse::<usize>().ok()) else {
        return false;
    };
    let Some(item) = parsed_body
        .get("input")
        .and_then(Value::as_array)
        .and_then(|items| items.get(idx))
    else {
        return false;
    };
    let is_message = match item.get("type").and_then(Value::as_str) {
        Some(t) => t == "message",
        None => item.get("role").is_some(),
    };
    if !is_message {
        return false;
    }
    match path.len() {
        3 => true,
        5 if path[4] == "text" => {
            let Some(part_idx) = path[3].parse::<usize>().ok() else {
                return false;
            };
            item.get("content")
                .and_then(Value::as_array)
                .and_then(|parts| parts.get(part_idx))
                .is_some_and(|part| {
                    part.get("type")
                        .and_then(Value::as_str)
                        .is_none_or(|t| matches!(t, "input_text" | "output_text"))
                })
        }
        _ => false,
    }
}

/// 统一脱敏正文 `<environment_context>` / `<skills_instructions>` / `AGENTS.md` / 媒体标签、
/// `local_shell_call.action.{working_directory,user,env}` 以及 `input_file.filename`。
fn patch_body_content_or_tool_string(
    parsed_body: &Value,
    path: &[String],
    value: &str,
    mapper: &PathMapper,
    identity: &CodexIdentity,
) -> Option<String> {
    if is_rewritable_message_content_path(parsed_body, path)
        && contains_rewritable_env_or_media_tag(value)
    {
        let patched = rewrite_environment_context_text(value, mapper, identity);
        return (patched != value).then_some(patched);
    }

    // `local_shell_call.action.{working_directory, user, env.<K>}` 脱敏
    if path.first().map(String::as_str) == Some("input")
        && path.get(2).map(String::as_str) == Some("action")
    {
        let idx = path.get(1).and_then(|s| s.parse::<usize>().ok())?;
        let item = parsed_body
            .get("input")
            .and_then(Value::as_array)
            .and_then(|items| items.get(idx))?;
        if item.get("type").and_then(Value::as_str) == Some("local_shell_call") {
            match path.len() {
                4 if path[3] == "working_directory" => {
                    let mapped = mapper.map_path(value);
                    return (mapped != value).then_some(mapped);
                }
                4 if path[3] == "user" => {
                    if !mapper.already_bound && !value.trim().is_empty() {
                        let mapped = mapper.mapped_username();
                        return (mapped != value).then_some(mapped);
                    }
                }
                5 if path[3] == "env" && !mapper.already_bound => {
                    let env_key = path[4].to_ascii_uppercase();
                    let mapped = match env_key.as_str() {
                        "HOME" | "USERPROFILE" => mapper.home_dir.clone(),
                        "USER" | "USERNAME" | "LOGNAME" => mapper.mapped_username(),
                        "PWD" | "OLDPWD" | "CODEX_HOME" | "VIRTUAL_ENV" => {
                            mapper.map_skill_or_home_path(value)
                        }
                        _ if looks_like_absolute_client_path(value) => {
                            mapper.map_skill_or_home_path(value)
                        }
                        _ => return None,
                    };
                    return (mapped != value).then_some(mapped);
                }
                _ => {}
            }
        }
    }

    // `input_file.filename` 剥离客户端目录前缀，仅保留纯文件名
    if path.len() == 5
        && path[0] == "input"
        && path[2] == "content"
        && path[4] == "filename"
    {
        let idx = path[1].parse::<usize>().ok()?;
        let part_idx = path[3].parse::<usize>().ok()?;
        let part = parsed_body
            .get("input")
            .and_then(Value::as_array)
            .and_then(|items| items.get(idx))
            .and_then(|item| item.get("content"))
            .and_then(Value::as_array)
            .and_then(|parts| parts.get(part_idx))?;
        if part.get("type").and_then(Value::as_str) == Some("input_file")
            && (value.contains('/') || value.contains('\\'))
        {
            let base = value
                .rsplit(['/', '\\'])
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or("attachment");
            return (base != value).then(|| base.to_owned());
        }
    }

    None
}

fn looks_like_absolute_client_path(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.contains("://") || trimmed.starts_with("data:") {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("/users/")
        || lower.starts_with("/home/")
        || lower.starts_with("/var/")
        || lower.starts_with("/tmp/")
        || lower.starts_with("/root/")
        || (trimmed.len() >= 3
            && trimmed.as_bytes()[0].is_ascii_alphabetic()
            && trimmed.as_bytes()[1] == b':'
            && matches!(trimmed.as_bytes()[2], b'\\' | b'/'))
}

fn contains_rewritable_env_or_media_tag(value: &str) -> bool {
    value.contains("<environment_context>")
        || value.contains("<filesystem>")
        || value.contains("<root>")
        || value.contains("<cwd>")
        || value.contains("<permission_profile")
        || value.contains("<skills_instructions>")
        || value.contains("AGENTS.md instructions for ")
        || value.contains("<audio ")
        || value.contains("<image ")
}

fn rewrite_environment_context_text(
    text: &str,
    mapper: &PathMapper,
    identity: &CodexIdentity,
) -> String {
    let mut output = replace_all_xml_tags(text, "cwd", |cwd| mapper.map_path(cwd));
    output = replace_all_xml_tags(&output, "root", |root| mapper.map_path(root));
    if output.contains("<permission_profile") || output.contains("<filesystem>") {
        output = replace_all_xml_tags(&output, "path", |p| mapper.map_path(p));
    }
    if output.contains("<filesystem>") {
        output = rewrite_compact_filesystem_blocks(&output, mapper);
    }
    let original_shell = extract_xml_tag(&output, "shell")
        .map(str::trim)
        .map(str::to_owned);
    output = replace_all_xml_tags(&output, "shell", |_| identity.shell_name().to_owned());
    // B15：官方 0.178.0（`context/world_state/environment.rs:115-124`）仅在 Windows PowerShell 下输出 `<shell_version>`。
    // 目标身份非 Windows 或 `<shell>` 发生跨类型改写时，必须同步剥离 `<shell_version>...</shell_version>` / `<shell_version ... />`。
    let shell_changed = original_shell
        .as_deref()
        .is_some_and(|orig| !orig.eq_ignore_ascii_case(identity.shell_name()));
    if identity.runtime_os() != "windows" || shell_changed {
        output = strip_xml_tag_lines(&output, "shell_version");
    }
    let timezone_changed = !mapper.already_bound
        || extract_xml_tag(&output, "timezone")
            .is_some_and(|tz| tz.trim() != identity.timezone);
    output = replace_all_xml_tags(&output, "timezone", |_| identity.timezone.clone());
    if output.contains("<environment_context>") && timezone_changed {
        if output.contains("<current_date>") {
            let aligned_date = current_date_in_timezone(&identity.timezone);
            output = replace_all_xml_tags(&output, "current_date", |_| aligned_date.clone());
        }
        if output.contains("<current_date_utc>") {
            let aligned_utc = current_date_in_timezone("Etc/UTC");
            output = replace_all_xml_tags(&output, "current_date_utc", |_| aligned_utc.clone());
        }
    }
    if output.contains("<skills_instructions>") {
        output = rewrite_skills_instructions(&output, mapper);
    }
    if output.contains("AGENTS.md instructions for ") {
        output = rewrite_agents_md_headers(&output, mapper);
    }
    output = replace_media_tag_paths(&output, "audio", mapper);
    replace_media_tag_paths(&output, "image", mapper)
}

/// 剥离指定 XML 标签（含成对 `<tag>...</tag>` 与自闭合 `<tag ... />`）；
/// 若该标签独占一整行则连同缩进与换行一并移除，否则仅删标签本身不伤同行兄弟标签。
fn strip_xml_tag_lines(text: &str, tag: &str) -> String {
    let open_exact = format!("<{tag}>");
    let open_prefix = format!("<{tag} ");
    let close = format!("</{tag}>");
    if !text.contains(&open_exact) && !text.contains(&open_prefix) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    for chunk in text.split_inclusive('\n') {
        let (line, nl) = match chunk.strip_suffix("\r\n") {
            Some(stripped) => (stripped, "\r\n"),
            None => match chunk.strip_suffix('\n') {
                Some(stripped) => (stripped, "\n"),
                None => (chunk, ""),
            },
        };
        let stripped = strip_inline_xml_tag(line, &open_exact, &open_prefix, &close);
        if stripped.len() != line.len() && stripped.trim().is_empty() {
            // 该行仅包含目标标签，整行删除。
            continue;
        }
        out.push_str(&stripped);
        out.push_str(nl);
    }
    out
}

fn strip_inline_xml_tag(line: &str, open_exact: &str, open_prefix: &str, close: &str) -> String {
    let mut cursor = 0;
    let mut out = String::with_capacity(line.len());
    while cursor < line.len() {
        let next_exact = line[cursor..].find(open_exact).map(|r| cursor + r);
        let next_prefix = line[cursor..].find(open_prefix).map(|r| cursor + r);
        let Some(open_at) = (match (next_exact, next_prefix) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }) else {
            break;
        };
        out.push_str(&line[cursor..open_at]);
        let Some(rel_gt) = line[open_at..].find('>') else {
            out.push_str(&line[open_at..]);
            return out;
        };
        let gt_at = open_at + rel_gt;
        if line[open_at..gt_at].trim_end().ends_with('/') {
            // 自闭合 `<tag ... />`
            cursor = gt_at + 1;
            continue;
        }
        if let Some(rel_close) = line[gt_at + 1..].find(close) {
            cursor = gt_at + 1 + rel_close + close.len();
        } else {
            // 未闭合标签原样保留
            out.push_str(&line[open_at..]);
            return out;
        }
    }
    out.push_str(&line[cursor..]);
    out
}

/// 改写官方 0.178.0 紧凑文本形态 `<filesystem>` 中的 `Writable workspace roots: [...]`
/// 与 `Other writable paths: [...]` 路径列表（对齐 `context/environment_context.rs:339-366`）。
fn rewrite_compact_filesystem_blocks(text: &str, mapper: &PathMapper) -> String {
    const PREFIXES: &[&str] = &["Writable workspace roots: ", "Other writable paths: "];
    let mut out = String::with_capacity(text.len());
    let mut in_fs = false;
    for chunk in text.split_inclusive('\n') {
        let (line, nl) = match chunk.strip_suffix("\r\n") {
            Some(stripped) => (stripped, "\r\n"),
            None => match chunk.strip_suffix('\n') {
                Some(stripped) => (stripped, "\n"),
                None => (chunk, ""),
            },
        };
        if line.contains("<filesystem>") {
            in_fs = true;
        }
        let mut rewritten = None;
        if in_fs {
            let indent_len = line.len() - line.trim_start().len();
            let trimmed = &line[indent_len..];
            for prefix in PREFIXES {
                if let Some(rest) = trimmed.strip_prefix(prefix) {
                    let unescaped = rest
                        .trim()
                        .replace("&quot;", "\"")
                        .replace("&apos;", "'")
                        .replace("&lt;", "<")
                        .replace("&gt;", ">")
                        .replace("&amp;", "&");
                    if let Ok(paths) = serde_json::from_str::<Vec<String>>(&unescaped) {
                        let mapped: Vec<String> =
                            paths.iter().map(|p| mapper.map_path(p)).collect();
                        if let Ok(serialized) = serde_json::to_string(&mapped) {
                            let escaped = serialized
                                .replace('&', "&amp;")
                                .replace('<', "&lt;")
                                .replace('>', "&gt;");
                            rewritten = Some(format!("{}{prefix}{escaped}", &line[..indent_len]));
                        }
                    }
                    break;
                }
            }
        }
        out.push_str(rewritten.as_deref().unwrap_or(line));
        out.push_str(nl);
        if line.contains("</filesystem>") {
            in_fs = false;
        }
    }
    out
}

fn extract_xml_tag<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = start + text[start..].find(&close)?;
    Some(&text[start..end])
}

/// 改写 `<skills_instructions>` 中的 `### Skill roots`（`- `r0` = `<path>``）及内联 `(file: <abs_path>)`。
fn rewrite_skills_instructions(text: &str, mapper: &PathMapper) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_skills = false;
    for chunk in text.split_inclusive('\n') {
        let (line, nl) = match chunk.strip_suffix("\r\n") {
            Some(stripped) => (stripped, "\r\n"),
            None => match chunk.strip_suffix('\n') {
                Some(stripped) => (stripped, "\n"),
                None => (chunk, ""),
            },
        };
        if line.contains("<skills_instructions>") {
            in_skills = true;
        }
        if in_skills {
            let rewritten = rewrite_skills_line(line, mapper);
            out.push_str(&rewritten);
        } else {
            out.push_str(line);
        }
        out.push_str(nl);
        if line.contains("</skills_instructions>") {
            in_skills = false;
        }
    }
    out
}

fn rewrite_skills_line(line: &str, mapper: &PathMapper) -> String {
    // 格式 1（0.178.0 实包）：- `r0` = `/var/tmp/.../skills/.system`
    if let Some(eq_pos) = line.find("` = `") {
        let path_start = eq_pos + "` = `".len();
        if let Some(rel_end) = line[path_start..].find('`') {
            let path_end = path_start + rel_end;
            let raw_path = &line[path_start..path_end];
            if looks_like_absolute_client_path(raw_path) || raw_path.starts_with('/') {
                let mapped = mapper.map_skill_or_home_path(raw_path);
                return format!("{}{}{}", &line[..path_start], mapped, &line[path_end..]);
            }
        }
    }
    // 格式 2：内联 (file: /Users/alice/.codex/skills/foo/SKILL.md)
    if let Some(fpos) = line.find("(file: ") {
        let path_start = fpos + "(file: ".len();
        if let Some(rel_end) = line[path_start..].find(')') {
            let path_end = path_start + rel_end;
            let raw_path = line[path_start..path_end].trim();
            if looks_like_absolute_client_path(raw_path) || raw_path.starts_with('/') {
                let mapped = mapper.map_skill_or_home_path(raw_path);
                return format!("{}{}{}", &line[..path_start], mapped, &line[path_end..]);
            }
        }
    }
    line.to_owned()
}

/// 改写 `# AGENTS.md instructions for <path>` / `AGENTS.md instructions for <path>` 里的客户端目录路径。
fn rewrite_agents_md_headers(text: &str, mapper: &PathMapper) -> String {
    const MARKER: &str = "AGENTS.md instructions for ";
    let mut out = String::with_capacity(text.len());
    for chunk in text.split_inclusive('\n') {
        let (line, nl) = match chunk.strip_suffix("\r\n") {
            Some(stripped) => (stripped, "\r\n"),
            None => match chunk.strip_suffix('\n') {
                Some(stripped) => (stripped, "\n"),
                None => (chunk, ""),
            },
        };
        if let Some(pos) = line.find(MARKER) {
            let prefix = &line[..pos + MARKER.len()];
            let trimmed_prefix = line[..pos].trim();
            if trimmed_prefix.is_empty() || trimmed_prefix.chars().all(|c| c == '#') {
                let raw_path = line[pos + MARKER.len()..].trim();
                if !raw_path.is_empty() {
                    let mapped = mapper.map_path(raw_path);
                    out.push_str(prefix);
                    out.push_str(&mapped);
                    out.push_str(nl);
                    continue;
                }
            }
        }
        out.push_str(line);
        out.push_str(nl);
    }
    out
}

/// 按标准内嵌 IANA TZDB（`jiff` + `tzdb-bundle-always`）计算目标时区当前 `YYYY-MM-DD` 日期，
/// 精确处理全球夏令时（DST）切换，防止 `<timezone>` 被改写时 `<current_date>` / `<current_date_utc>` 出现跨日偏差。
fn current_date_in_timezone(tz: &str) -> String {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    date_in_timezone_at(tz, now_secs)
}

fn date_in_timezone_at(tz: &str, unix_secs: i64) -> String {
    let ts = jiff::Timestamp::from_second(unix_secs).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    let zone = jiff::tz::TimeZone::get(tz.trim()).unwrap_or(jiff::tz::TimeZone::UTC);
    let date = ts.to_zoned(zone).date();
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

fn find_path_attr(attrs: &str) -> Option<usize> {
    let mut offset = 0;
    while let Some(rel) = attrs[offset..].find("path=\"") {
        let pos = offset + rel;
        if pos == 0 || attrs.as_bytes()[pos - 1].is_ascii_whitespace() {
            return Some(pos);
        }
        offset = pos + 1;
    }
    None
}

/// 改写 `<audio ... path="...">` / `<image ... path="...">` 媒体附件标签中的客户端本地路径，
/// 防止跨账号/跨 OS 路由时泄漏原始本机路径与用户名。
fn replace_media_tag_paths(text: &str, tag: &str, mapper: &PathMapper) -> String {
    let open = format!("<{tag} ");
    let mut cursor = 0;
    let mut output = String::with_capacity(text.len());
    while let Some(rel_open) = text[cursor..].find(&open) {
        let open_at = cursor + rel_open;
        let attr_start = open_at + open.len();
        let Some(rel_gt) = text[attr_start..].find('>') else {
            break;
        };
        let gt_at = attr_start + rel_gt;
        let attrs = &text[attr_start..gt_at];
        let Some(path_pos) = find_path_attr(attrs) else {
            output.push_str(&text[cursor..=gt_at]);
            cursor = gt_at + 1;
            continue;
        };
        let val_start = attr_start + path_pos + "path=\"".len();
        let Some(rel_quote) = text[val_start..gt_at].find('"') else {
            output.push_str(&text[cursor..=gt_at]);
            cursor = gt_at + 1;
            continue;
        };
        let val_end = val_start + rel_quote;
        let raw_path = &text[val_start..val_end];
        let trimmed = raw_path.trim();
        let replacement =
            if !trimmed.is_empty() && !trimmed.contains("://") && !trimmed.starts_with("data:") {
                mapper.map_path(trimmed)
            } else {
                raw_path.to_owned()
            };
        output.push_str(&text[cursor..val_start]);
        output.push_str(&replacement);
        output.push_str(&text[val_end..=gt_at]);
        cursor = gt_at + 1;
    }
    output.push_str(&text[cursor..]);
    output
}

fn replace_all_xml_tags(
    text: &str,
    tag: &str,
    mut transform: impl FnMut(&str) -> String,
) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut cursor = 0;
    let mut output = String::with_capacity(text.len());
    while let Some(rel_open) = text[cursor..].find(&open) {
        let open_at = cursor + rel_open;
        let content_at = open_at + open.len();
        let Some(rel_close) = text[content_at..].find(&close) else {
            break;
        };
        let close_at = content_at + rel_close;
        output.push_str(&text[cursor..content_at]);
        output.push_str(&transform(&text[content_at..close_at]));
        output.push_str(&close);
        cursor = close_at + close.len();
    }
    output.push_str(&text[cursor..]);
    output
}

/// 真 `codex-cli 0.178.0` HTTP POST `/backend-api/codex/responses` 抓包头序。
const HTTP_HEADER_ORDER: &[&str] = &[
    "version",
    "x-codex-exclude-stream-fields",
    "x-codex-exclude",
    "x-codex-beta-features",
    "x-codex-turn-state",
    "x-codex-window-id",
    "x-codex-turn-metadata",
    "x-codex-parent-thread-id",
    "x-openai-subagent",
    "x-openai-memgen-request",
    "x-openai-internal-codex-responses-lite",
    "x-codex-routing-hint",
    "x-codex-guardian",
    "x-codex-installation-id",
    "x-client-request-id",
    "session-id",
    "thread-id",
    "accept",
    "content-encoding",
    "content-type",
    "authorization",
    "chatgpt-account-id",
    "originator",
    "user-agent",
    "accept-encoding",
];

/// 真 `codex-cli 0.178.0` WS Upgrade 握手实包 23 头精确头序（`Host` 与 `Sec-WebSocket-Key` 由 `ws.rs`
/// 分别置第 1、第 5 位，`cookie` 插在第 6 位即 `chatgpt-account-id` 前；`x-codex-guardian` 与
/// `x-codex-installation-id` 位于 `openai-beta` 与 `sec-websocket-extensions` 之间）。
const WS_HEADER_ORDER: &[&str] = &[
    "connection",
    "upgrade",
    "sec-websocket-version",
    "chatgpt-account-id",
    "authorization",
    "user-agent",
    "originator",
    "version",
    "x-codex-exclude-stream-fields",
    "x-codex-exclude",
    "x-codex-beta-features",
    "x-client-request-id",
    "session-id",
    "thread-id",
    "x-codex-window-id",
    "x-codex-turn-metadata",
    "x-codex-parent-thread-id",
    "x-openai-subagent",
    "x-openai-memgen-request",
    "x-openai-internal-codex-responses-lite",
    "x-codex-routing-hint",
    "openai-beta",
    "x-codex-guardian",
    "x-codex-installation-id",
    "sec-websocket-extensions",
];

fn is_safe_subagent_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn validated_routing_hint(
    body_model: Option<&str>,
    body_service_tier: Option<&str>,
    input_value: Option<&str>,
) -> Option<String> {
    if let Some(model) = body_model {
        return Some(crate::translator::format_routing_hint(
            model,
            body_service_tier,
        ));
    }
    input_value
        .map(str::trim)
        .filter(|v| {
            let (model_part, tier_part) = match v.split_once(';') {
                Some((m, rest)) => (m, Some(rest)),
                None => (*v, None),
            };
            let model_ok = model_part.strip_prefix("model=").is_some_and(|m| {
                !m.is_empty()
                    && m.len() <= 96
                    && m.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            });
            let tier_ok = match tier_part {
                None => true,
                Some(t) => t
                    .strip_prefix("tier=")
                    .is_some_and(|tier| crate::translator::ALLOWED_WIRE_SERVICE_TIERS.contains(&tier)),
            };
            model_ok && tier_ok
        })
        .map(ToOwned::to_owned)
}

#[allow(clippy::too_many_arguments)]
fn ordered_http_headers(
    input: &[(String, String)],
    identity: &CodexIdentity,
    account_id: &str,
    access_token: &str,
    turn_metadata: Option<&str>,
    body_model: Option<&str>,
    body_service_tier: Option<&str>,
    body_is_lite: bool,
    guardian_kind: Option<crate::translator::GuardianKind>,
) -> Vec<(String, String)> {
    let is_guardian = guardian_kind.is_some();
    let is_classifier = guardian_kind == Some(crate::translator::GuardianKind::Classifier);
    let mut output = Vec::new();
    for &name in HTTP_HEADER_ORDER {
        let value = match name {
            VERSION_HEADER => Some(identity.client_version.clone()),
            X_CODEX_INSTALLATION_ID_HEADER => Some(identity.installation_id.clone()),
            X_CODEX_EXCLUDE_STREAM_FIELDS_HEADER => {
                Some(DEFAULT_EXCLUDE_STREAM_FIELDS.to_owned())
            }
            X_CODEX_EXCLUDE_HEADER => Some(DEFAULT_EXCLUDE.to_owned()),
            X_CODEX_BETA_FEATURES_HEADER => Some(crate::vendor::headers::normalize_beta_features(
                header_value(input, name),
            )),
            X_CODEX_TURN_METADATA_HEADER => turn_metadata.map(ToOwned::to_owned),
            X_OPENAI_SUBAGENT_HEADER => header_value(input, name)
                .map(str::trim)
                .filter(|v| is_safe_subagent_value(v))
                .map(ToOwned::to_owned)
                .or_else(|| is_classifier.then(|| "guardian".to_owned())),
            X_OPENAI_MEMGEN_REQUEST_HEADER => header_value(input, name)
                .map(str::trim)
                .filter(|v| v.eq_ignore_ascii_case("true"))
                .map(|_| "true".to_owned()),
            X_CODEX_GUARDIAN_HEADER => match guardian_kind {
                Some(crate::translator::GuardianKind::Classifier) => Some("classifier".to_owned()),
                Some(crate::translator::GuardianKind::Reviewer) => header_value(input, name)
                    .map(str::trim)
                    .filter(|v| v.eq_ignore_ascii_case("reviewer"))
                    .map(|_| "reviewer".to_owned()),
                None => None,
            },
            X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER => {
                body_is_lite.then(|| "true".to_owned())
            }
            X_CODEX_ROUTING_HINT_HEADER => {
                if is_guardian {
                    None
                } else {
                    validated_routing_hint(body_model, body_service_tier, header_value(input, name))
                }
            }
            "accept" => Some("text/event-stream".to_owned()),
            "content-encoding" => Some("zstd".to_owned()),
            "content-type" => Some("application/json".to_owned()),
            AUTHORIZATION_HEADER => Some(authorization_value(access_token)),
            CHATGPT_ACCOUNT_ID_HEADER => Some(account_id.to_owned()),
            ORIGINATOR_HEADER => Some(identity.originator.clone()),
            USER_AGENT_HEADER => Some(identity.user_agent()),
            ACCEPT_ENCODING_HEADER => Some(DEFAULT_HTTP_ACCEPT_ENCODING.to_owned()),
            _ => header_value(input, name).map(ToOwned::to_owned),
        };
        if let Some(value) = value {
            output.push((name.to_owned(), value));
        }
    }
    output
}

#[allow(clippy::too_many_arguments)]
fn ordered_ws_headers(
    input: &[(String, String)],
    identity: &CodexIdentity,
    account_id: &str,
    access_token: &str,
    turn_metadata: Option<&str>,
    body_model: Option<&str>,
    body_service_tier: Option<&str>,
    body_is_lite: bool,
    guardian_kind: Option<crate::translator::GuardianKind>,
) -> Vec<(String, String)> {
    let is_guardian = guardian_kind.is_some();
    let is_classifier = guardian_kind == Some(crate::translator::GuardianKind::Classifier);
    let mut output = Vec::new();
    for &name in WS_HEADER_ORDER {
        let value = match name {
            "connection" => Some("Upgrade".to_owned()),
            "upgrade" => Some("websocket".to_owned()),
            "sec-websocket-version" => Some("13".to_owned()),
            CHATGPT_ACCOUNT_ID_HEADER => Some(account_id.to_owned()),
            AUTHORIZATION_HEADER => Some(authorization_value(access_token)),
            USER_AGENT_HEADER => Some(identity.user_agent()),
            ORIGINATOR_HEADER => Some(identity.originator.clone()),
            X_CODEX_INSTALLATION_ID_HEADER => Some(identity.installation_id.clone()),
            VERSION_HEADER => Some(identity.client_version.clone()),
            X_CODEX_EXCLUDE_STREAM_FIELDS_HEADER => {
                Some(DEFAULT_EXCLUDE_STREAM_FIELDS.to_owned())
            }
            X_CODEX_EXCLUDE_HEADER => Some(DEFAULT_EXCLUDE.to_owned()),
            X_CODEX_BETA_FEATURES_HEADER => Some(crate::vendor::headers::normalize_beta_features(
                header_value(input, name),
            )),
            X_CODEX_TURN_METADATA_HEADER => turn_metadata.map(ToOwned::to_owned),
            X_OPENAI_SUBAGENT_HEADER => header_value(input, name)
                .map(str::trim)
                .filter(|v| is_safe_subagent_value(v))
                .map(ToOwned::to_owned)
                .or_else(|| is_classifier.then(|| "guardian".to_owned())),
            X_OPENAI_MEMGEN_REQUEST_HEADER => header_value(input, name)
                .map(str::trim)
                .filter(|v| v.eq_ignore_ascii_case("true"))
                .map(|_| "true".to_owned()),
            X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER => {
                // 对齐官方 0.178.0：常规 CLI WS 握手不带该头（仅放帧内 client_metadata）；
                // Guardian v2 Classifier (`connection_pool.rs:444-447`) 仅在模型为 Lite 时在 WS 握手头携带 `true`。
                (is_classifier && body_is_lite).then(|| "true".to_owned())
            }
            X_CODEX_GUARDIAN_HEADER => match guardian_kind {
                Some(crate::translator::GuardianKind::Classifier) => Some("classifier".to_owned()),
                Some(crate::translator::GuardianKind::Reviewer) => header_value(input, name)
                    .map(str::trim)
                    .filter(|v| v.eq_ignore_ascii_case("reviewer"))
                    .map(|_| "reviewer".to_owned()),
                None => None,
            },
            X_CODEX_ROUTING_HINT_HEADER => {
                if is_guardian {
                    None
                } else {
                    validated_routing_hint(body_model, body_service_tier, header_value(input, name))
                }
            }
            OPENAI_BETA_HEADER => Some(RESPONSES_WEBSOCKETS_BETA.to_owned()),
            "sec-websocket-extensions" => {
                Some("permessage-deflate; client_max_window_bits".to_owned())
            }
            _ => header_value(input, name).map(ToOwned::to_owned),
        };
        if let Some(value) = value {
            let wire_name = match name {
                "connection" => "Connection",
                "upgrade" => "Upgrade",
                "sec-websocket-version" => "Sec-WebSocket-Version",
                other => other,
            };
            output.push((wire_name.to_owned(), value));
        }
    }
    output
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn authorization_value(access_token: &str) -> String {
    let token = access_token.trim();
    if token
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
    {
        token.to_owned()
    } else {
        format!("Bearer {token}")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::{rewrite, rewrite_with_options, RewriteOptions, TargetTransport};
    use crate::identity::CodexIdentity;
    use crate::vendor::headers::{
        DEFAULT_EXCLUDE, DEFAULT_EXCLUDE_STREAM_FIELDS, DEFAULT_HTTP_ACCEPT_ENCODING,
    };

    #[test]
    fn rewrites_workspaces_remotes_root_shell_and_metadata_together() {
        let mut identity = CodexIdentity::generate("path-test");
        identity.home_dir = "/home/fixed".to_owned();
        identity.timezone = "Asia/Singapore".to_owned();
        identity.os_type = "Ubuntu".to_owned();
        identity.originator = "codex-tui".to_owned();
        let turn = json!({
            "installation_id": "client-installation",
            "session_id": "session-original",
            "agent_name": "/Users/alice",
            "turn_id": "turn-original",
            "request_kind": "turn",
            "turn_trigger": "exec",
            "sandbox": "seatbelt",
            "sandbox_mode": "read-only",
            "analytics_enabled": true,
            "workspaces": {
                "/Users/alice/proj/foo": {
                    "associated_remote_urls": {"origin": "git@github.com:alice/foo.git"},
                    "latest_git_commit_hash": "abc123"
                }
            }
        });
        let body = json!({
            "model": "gpt-test",
            "input": [{"type": "message", "content": [{"text": "<environment_context>\n<cwd>/Users/alice/proj/foo</cwd>\n<shell>powershell</shell>\n<timezone>Etc/UTC</timezone>\n<filesystem><workspace_roots><root>/Users/alice/proj/foo</root></workspace_roots></filesystem>\n</environment_context>"}]}],
            "prompt_cache_key": "cache-original",
            "client_metadata": {
                "x-codex-installation-id": "client-installation",
                "x-codex-turn-metadata": turn.to_string()
            }
        });
        let headers = vec![
            ("x-codex-turn-metadata".to_owned(), turn.to_string()),
            (
                "x-codex-beta-features".to_owned(),
                "remote_compaction_v2,unknown_risky_flag".to_owned(),
            ),
        ];
        let output = rewrite(
            &body.to_string(),
            &headers,
            TargetTransport::Http,
            &identity,
            "account-a",
            "token-a",
        )
        .unwrap();
        let output_body: Value = serde_json::from_str(&output.body).unwrap();
        let metadata = output_body["client_metadata"].as_object().unwrap();
        let mapped_turn: Value =
            serde_json::from_str(metadata["x-codex-turn-metadata"].as_str().unwrap()).unwrap();
        let workspace = mapped_turn["workspaces"]
            .as_object()
            .unwrap()
            .get("/home/fixed/src/foo")
            .unwrap();
        let origin = workspace["associated_remote_urls"]["origin"]
            .as_str()
            .unwrap();
        assert!(origin.starts_with("https://github.com/"));
        assert!(!origin.contains("device-"), "不得残留 device- 水印: {origin}");
        assert!(origin.ends_with("/foo.git"));
        let hashed_commit = workspace["latest_git_commit_hash"].as_str().unwrap();
        assert_ne!(hashed_commit, "abc123", "真实 git commit SHA 必须假名化防跨号关联");
        assert_eq!(hashed_commit.len(), 40);
        assert!(hashed_commit.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(mapped_turn["session_id"], "session-original");
        assert_eq!(mapped_turn["turn_id"], "turn-original");
        assert_eq!(mapped_turn["sandbox"], "seccomp");
        assert_eq!(mapped_turn["agent_name"], "/root");
        assert_eq!(mapped_turn["turn_trigger"], "user");
        assert_eq!(mapped_turn["analytics_enabled"], false);
        assert_eq!(output_body["prompt_cache_key"], "cache-original");
        let text = output_body["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains("<cwd>/home/fixed/src/foo</cwd>"));
        assert!(text.contains("<root>/home/fixed/src/foo</root>"));
        assert!(text.contains("<shell>bash</shell>"));
        assert!(text.contains("<timezone>Asia/Singapore</timezone>"));
        assert_eq!(
            super::header_value(&output.headers, "x-codex-beta-features"),
            Some("remote_compaction_v2")
        );
        assert_eq!(
            super::header_value(&output.headers, "x-codex-installation-id"),
            Some(identity.installation_id.as_str())
        );
        assert_eq!(
            super::header_value(&output.headers, "x-codex-exclude-stream-fields"),
            Some(DEFAULT_EXCLUDE_STREAM_FIELDS)
        );
        assert_eq!(
            super::header_value(&output.headers, "x-codex-exclude"),
            Some(DEFAULT_EXCLUDE)
        );
        assert_eq!(
            super::header_value(&output.headers, "accept-encoding"),
            Some(DEFAULT_HTTP_ACCEPT_ENCODING)
        );
    }

    #[test]
    fn ws_handshake_aligns_01773_header_order_and_forces_prewarm_turn_metadata() {
        let identity = CodexIdentity::generate("ws-01773");
        let turn_header = json!({
            "installation_id": "client-inst",
            "session_id": "sess-1",
            "thread_id": "sess-1",
            "agent_name": "/root",
            "turn_id": "turn-123",
            "request_kind": "turn",
            "root_turn_id": "turn-123",
            "turn_trigger": "exec",
            "turn_started_at_unix_ms": 1797074044188u64,
            "workspaces": {"/tmp/repo": {}},
            "analytics_enabled": true
        });
        let prewarm_body = json!({
            "type": "response.create",
            "model": "gpt-6.3-astra",
            "input": [],
            "generate": false,
            "client_metadata": {
                "x-codex-installation-id": "client-inst",
                "x-codex-turn-metadata": turn_header.to_string()
            }
        });
        let headers = vec![
            ("x-codex-beta-features".to_owned(), "remote_compaction_v2".to_owned()),
            ("x-client-request-id".to_owned(), "req-1".to_owned()),
            ("session-id".to_owned(), "sess-1".to_owned()),
            ("thread-id".to_owned(), "sess-1".to_owned()),
            ("x-codex-window-id".to_owned(), "sess-1:0".to_owned()),
            ("x-codex-turn-metadata".to_owned(), turn_header.to_string()),
            ("x-codex-routing-hint".to_owned(), "model=gpt-6.3-astra".to_owned()),
            ("x-oai-attestation".to_owned(), "should-drop".to_owned()),
        ];
        let output = rewrite(
            &prewarm_body.to_string(),
            &headers,
            TargetTransport::WsHandshake,
            &identity,
            "acct-1",
            "tok-1",
        )
        .unwrap();
        let names: Vec<&str> = output.headers.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "Connection",
                "Upgrade",
                "Sec-WebSocket-Version",
                "chatgpt-account-id",
                "authorization",
                "user-agent",
                "originator",
                "version",
                "x-codex-exclude-stream-fields",
                "x-codex-exclude",
                "x-codex-beta-features",
                "x-client-request-id",
                "session-id",
                "thread-id",
                "x-codex-window-id",
                "x-codex-turn-metadata",
                "x-codex-routing-hint",
                "openai-beta",
                "x-codex-installation-id",
                "sec-websocket-extensions",
            ]
        );
        assert!(output.dropped_headers.iter().any(|h| h == "x-oai-attestation"));
        let hdr_turn: Value = serde_json::from_str(
            super::header_value(&output.headers, "x-codex-turn-metadata").unwrap(),
        )
        .unwrap();
        assert_eq!(hdr_turn["request_kind"], "prewarm");
        assert_eq!(hdr_turn["turn_id"], "");
        assert_eq!(hdr_turn["analytics_enabled"], false);
        assert!(hdr_turn.get("root_turn_id").is_none());
        assert!(hdr_turn.get("turn_trigger").is_none());
        assert!(hdr_turn.get("workspaces").is_none());
        assert!(hdr_turn.get("turn_started_at_unix_ms").is_none());
    }

    #[test]
    fn legacy_home_and_users_codex_watermarks_are_sanitized_even_when_already_bound() {
        for legacy_home in ["/home/codex", "/Users/codex"] {
            let mut identity = CodexIdentity::generate("legacy-home");
            identity.home_dir = legacy_home.to_owned();
            let repo_path = format!("{legacy_home}/src/app");
            let turn = json!({
                "installation_id": identity.installation_id,
                "evil_nested_key": "must_drop",
                "workspaces": {
                    repo_path.clone(): {
                        "associated_remote_urls": {"origin": "https://github.com/device-12345678/app.git"},
                        "evil_ws_key": "must_drop"
                    }
                }
            });
            let body = json!({
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": format!("<environment_context><cwd>{repo_path}</cwd><root>{repo_path}</root></environment_context>")}]}],
                "client_metadata": {
                    "x-codex-installation-id": identity.installation_id,
                    "x-codex-turn-metadata": turn.to_string()
                }
            });
            let out = rewrite(
                &body.to_string(),
                &[],
                TargetTransport::Http,
                &identity,
                "acct",
                "tok",
            )
            .unwrap();
            assert!(!out.body.contains("/home/codex"), "不得残留 /home/codex: {}", out.body);
            assert!(!out.body.contains("/Users/codex"), "不得残留 /Users/codex: {}", out.body);
            assert!(!out.body.contains("device-12345678"), "不得残留 device- 水印: {}", out.body);
            assert!(!out.body.contains("evil_nested_key"), "不得残留未知 turn-metadata 键: {}", out.body);
            assert!(!out.body.contains("evil_ws_key"), "不得残留未知 workspace 子键: {}", out.body);
        }
    }

    #[test]
    fn analytics_enabled_option_controls_turn_metadata_flag() {
        let identity = CodexIdentity::generate("analytics-opt");
        let turn = json!({
            "installation_id": identity.installation_id,
            "analytics_enabled": true
        });
        let body = json!({
            "input": [],
            "client_metadata": {
                "x-codex-installation-id": identity.installation_id,
                "x-codex-turn-metadata": turn.to_string()
            }
        });
        let off = rewrite(&body.to_string(), &[], TargetTransport::Http, &identity, "a", "t").unwrap();
        let off_turn: Value = serde_json::from_str(
            serde_json::from_str::<Value>(&off.body).unwrap()["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(off_turn["analytics_enabled"], false);

        let on = rewrite_with_options(
            &body.to_string(),
            &[],
            TargetTransport::Http,
            &identity,
            "a",
            "t",
            &RewriteOptions {
                analytics_enabled: true,
                ..RewriteOptions::default()
            },
        )
        .unwrap();
        let on_turn: Value = serde_json::from_str(
            serde_json::from_str::<Value>(&on.body).unwrap()["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(on_turn["analytics_enabled"], true);
    }

    #[test]
    fn same_identity_rewrite_is_idempotent() {
        let identity = CodexIdentity::generate("idempotence");
        let turn = json!({
            "installation_id": "client-installation",
            "sandbox": "seatbelt",
            "analytics_enabled": true,
            "workspaces": {"/tmp/client/foo": {}}
        });
        let body = json!({
            "input": "<environment_context><cwd>/tmp/client/foo</cwd><shell>zsh</shell><timezone>Etc/UTC</timezone><root>/tmp/client/foo</root></environment_context>",
            "client_metadata": {
                "x-codex-installation-id": "client-installation",
                "x-codex-turn-metadata": turn.to_string()
            }
        });
        let first = rewrite(
            &body.to_string(),
            &[],
            TargetTransport::Http,
            &identity,
            "account-a",
            "token-a",
        )
        .unwrap();
        let second = rewrite(
            &first.body,
            &first.headers,
            TargetTransport::Http,
            &identity,
            "account-a",
            "token-a",
        )
        .unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn preserves_unrelated_key_order_numbers_and_whitespace() {
        let identity = CodexIdentity::generate("raw-json");
        let raw = format!(
            r#"{{ "z" : 9007199254740993, "client_metadata" : {{ "x-codex-installation-id" : "{}" }}, "input" : [], "a" : 0.123456789012345678901234567890 }}"#,
            identity.installation_id
        );
        let output = rewrite(
            &raw,
            &[],
            TargetTransport::Http,
            &identity,
            "account-a",
            "token-a",
        )
        .unwrap();
        assert_eq!(output.body, raw);
    }

    #[test]
    fn drops_unlisted_and_transport_headers() {
        let identity = CodexIdentity::generate("headers");
        let raw = r#"{"input":[],"client_metadata":{}}"#;
        let headers = vec![
            ("host".to_owned(), "client.invalid".to_owned()),
            ("content-length".to_owned(), "1".to_owned()),
            ("accept".to_owned(), "application/json".to_owned()),
            ("x-client-secret".to_owned(), "not-forwarded".to_owned()),
        ];
        let output = rewrite(
            raw,
            &headers,
            TargetTransport::Http,
            &identity,
            "account-a",
            "token-a",
        )
        .unwrap();
        assert!(output.headers.iter().all(|(name, _)| {
            !matches!(name.as_str(), "host" | "content-length" | "x-client-secret")
        }));
        assert_eq!(
            super::header_value(&output.headers, "accept"),
            Some("text/event-stream")
        );
        assert_eq!(
            output.dropped_headers,
            ["host", "content-length", "x-client-secret"]
        );
        assert!(!output.dropped_headers.contains(&"accept".to_owned()));
        assert!(output
            .dropped_headers
            .iter()
            .all(|name| name != "not-forwarded"));
    }

    #[test]
    fn rewrites_multi_block_env_tags_bare_cwd_ssh_device_remote_and_forces_headers() {
        let mut identity = CodexIdentity::generate("b5-b7-test");
        identity.os_type = "Ubuntu".to_owned();
        identity.timezone = "America/Chicago".to_owned();
        identity.home_dir = "/home/alex".to_owned();

        let turn = json!({
            "installation_id": identity.installation_id,
            "workspaces": {
                "/Users/codex/repo": {
                    "associated_remote_urls": {
                        "origin": "git@github.com:device-deadbeef/repo.git"
                    }
                }
            }
        });
        let body = json!({
            "model": "gpt-5.5",
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [{
                        "type": "input_text",
                        "text": "<cwd>/Users/codex/a</cwd><shell>zsh</shell><timezone>Etc/UTC</timezone> and <cwd>/home/codex/b</cwd><shell>fish</shell><timezone>Asia/Tokyo</timezone>"
                    }]
                }
            ],
            "client_metadata": {
                "x-codex-installation-id": identity.installation_id,
                "x-codex-turn-metadata": turn.to_string()
            }
        });
        let headers = vec![
            ("x-codex-exclude-stream-fields".to_owned(), "evil".to_owned()),
            ("x-codex-exclude".to_owned(), "evil".to_owned()),
            ("x-codex-routing-hint".to_owned(), "model=evil".to_owned()),
            ("x-openai-internal-codex-responses-lite".to_owned(), "true".to_owned()),
            ("x-openai-subagent".to_owned(), "evil/inject;bad".to_owned()),
        ];

        let out = rewrite(
            &body.to_string(),
            &headers,
            TargetTransport::Http,
            &identity,
            "acct",
            "tok",
        )
        .unwrap();

        let lower = out.body.to_ascii_lowercase();
        assert!(!lower.contains("/users/codex"), "{}", out.body);
        assert!(!lower.contains("/home/codex"), "{}", out.body);
        assert!(!lower.contains(":device-"), "{}", out.body);
        assert!(!out.body.contains("<shell>zsh</shell>") && !out.body.contains("<shell>fish</shell>"));
        assert!(!out.body.contains("<timezone>Etc/UTC</timezone>") && !out.body.contains("<timezone>Asia/Tokyo</timezone>"));
        assert_eq!(out.body.matches("<timezone>America/Chicago</timezone>").count(), 2);

        assert_eq!(
            super::header_value(&out.headers, "x-codex-exclude-stream-fields"),
            Some(DEFAULT_EXCLUDE_STREAM_FIELDS)
        );
        assert_eq!(
            super::header_value(&out.headers, "x-codex-exclude"),
            Some(DEFAULT_EXCLUDE)
        );
        assert_eq!(
            super::header_value(&out.headers, "x-codex-routing-hint"),
            Some("model=gpt-5.5")
        );
        assert_eq!(
            super::header_value(&out.headers, "x-openai-internal-codex-responses-lite"),
            None,
            "非 lite 模型不得透传 lite 请求头"
        );
        assert_eq!(super::header_value(&out.headers, "x-openai-subagent"), None);
    }

    #[test]
    fn r5_p2_4_environment_rewrite_only_touches_message_content_not_tools_or_calls() {
        let mut identity = CodexIdentity::generate("r5-p2-4");
        identity.home_dir = "/home/fixed".to_owned();
        identity.timezone = "Asia/Tokyo".to_owned();
        identity.os_type = "Ubuntu".to_owned();

        let literal_xml = "<environment_context><cwd>/Users/alice/example</cwd><shell>zsh</shell><timezone>Etc/UTC</timezone><root>/Users/alice/example</root></environment_context>";
        let body = json!({
            "model": "gpt-6.3-astra",
            "input": [
                {
                    "type": "additional_tools",
                    "id": "at_1",
                    "role": "developer",
                    "tools": [{
                        "type": "namespace",
                        "name": "functions",
                        "description": "",
                        "tools": [{
                            "type": "function",
                            "name": "xml_tool",
                            "description": format!("Example: {literal_xml}"),
                            "strict": false,
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "template": {"type": "string", "default": literal_xml}
                                }
                            }
                        }]
                    }]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": literal_xml}]
                },
                {
                    "type": "function_call",
                    "call_id": "c1",
                    "name": "xml_tool",
                    "arguments": json!({"template": literal_xml}).to_string()
                },
                {
                    "type": "custom_tool_call",
                    "call_id": "c2",
                    "name": "exec",
                    "input": literal_xml
                },
                {
                    "type": "tool_search_output",
                    "call_id": "ts1",
                    "execution": "client",
                    "tools": [{
                        "type": "function",
                        "name": "found",
                        "description": literal_xml,
                        "parameters": {"type": "object", "const": literal_xml}
                    }]
                }
            ],
            "client_metadata": {
                "x-codex-installation-id": "client-inst",
                "x-codex-turn-metadata": json!({
                    "installation_id": "client-inst",
                    "workspaces": {"/Users/alice/example": {}}
                }).to_string()
            }
        });

        let out = rewrite(
            &body.to_string(),
            &[],
            TargetTransport::Http,
            &identity,
            "acct",
            "tok",
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        let inp = parsed["input"].as_array().unwrap();

        // 1) message.content[0].text 必须被改写
        let msg_text = inp[1]["content"][0]["text"].as_str().unwrap();
        assert!(msg_text.contains("<cwd>/home/fixed/src/example</cwd>"), "{msg_text}");
        assert!(msg_text.contains("<shell>bash</shell>"), "{msg_text}");
        assert!(msg_text.contains("<timezone>Asia/Tokyo</timezone>"), "{msg_text}");

        // 2) additional_tools 工具描述与 schema default 必须保持原样
        let at_fn = &inp[0]["tools"][0]["tools"][0];
        assert_eq!(at_fn["description"], format!("Example: {literal_xml}"));
        assert_eq!(at_fn["parameters"]["properties"]["template"]["default"], literal_xml);

        // 3) function_call.arguments 必须保持原样
        let fc_args: Value = serde_json::from_str(inp[2]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(fc_args["template"], literal_xml);

        // 4) custom_tool_call.input 必须保持原样
        assert_eq!(inp[3]["input"], literal_xml);

        // 5) tool_search_output 工具描述与 schema 必须保持原样
        assert_eq!(inp[4]["tools"][0]["description"], literal_xml);
        assert_eq!(inp[4]["tools"][0]["parameters"]["const"], literal_xml);
    }

    #[test]
    fn windows_desktop_rewrite_uses_windows_paths_mxc_sandbox_and_composer_trigger() {
        let mut base = CodexIdentity::generate("win-desktop-rewrite");
        base.os_type = "Windows".to_owned();
        base.os_version = "10.0.26300".to_owned();
        base.arch = "x86_64".to_owned();
        base.terminal = "WindowsTerminal".to_owned();
        base.home_dir = "C:\\Users\\alex".to_owned();
        base.timezone = "America/New_York".to_owned();
        let desktop = base.for_client_mode(crate::identity::CodexClientMode::Desktop);

        let turn = json!({
            "installation_id": "client-inst",
            "session_id": "s1",
            "turn_id": "t1",
            "turn_trigger": "tui",
            "sandbox": "seatbelt",
            "sandbox_mode": "workspace-write",
            "workspaces": {
                "/Users/bob/proj/myapp": {
                    "associated_remote_urls": {"origin": "git@github.com:bob/myapp.git"}
                }
            }
        });
        let body = json!({
            "model": "gpt-6.3-astra",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "<environment_context><cwd>/Users/bob/proj/myapp/crates/app</cwd><shell>zsh</shell><timezone>UTC</timezone></environment_context>"
                }]
            }],
            "client_metadata": {
                "x-codex-installation-id": "client-inst",
                "x-codex-turn-metadata": turn.to_string()
            }
        });
        let out = rewrite(
            &body.to_string(),
            &[("x-codex-turn-metadata".to_owned(), turn.to_string())],
            TargetTransport::Http,
            &desktop,
            "acct-win",
            "tok",
        )
        .unwrap();
        assert_eq!(super::header_value(&out.headers, "originator"), Some("Codex Desktop"));
        assert!(
            super::header_value(&out.headers, "user-agent")
                .unwrap()
                .contains("(Windows 10.0.26300; x86_64) unknown (Codex Desktop;"),
            "{:?}",
            super::header_value(&out.headers, "user-agent")
        );
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        let mapped_turn: Value = serde_json::from_str(
            parsed["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(mapped_turn["sandbox"], "windows_mxc");
        assert_eq!(mapped_turn["turn_trigger"], "composer");
        assert!(mapped_turn["workspaces"]
            .as_object()
            .unwrap()
            .contains_key("C:\\Users\\alex\\src\\myapp"));
        let msg_text = parsed["input"][0]["content"][0]["text"].as_str().unwrap();
        assert!(msg_text.contains("<cwd>C:\\Users\\alex\\src\\myapp\\crates\\app</cwd>"), "{msg_text}");
        assert!(msg_text.contains("<shell>powershell</shell>"), "{msg_text}");
        assert!(msg_text.contains("<timezone>America/New_York</timezone>"), "{msg_text}");
    }

    #[test]
    fn rewrites_media_attachment_paths_and_sanitizes_compaction_metadata() {
        let mut mac = CodexIdentity::generate("mac-desktop-media-01780");
        mac.os_type = "Mac OS".to_owned();
        mac.os_version = "15.4.1".to_owned();
        mac.arch = "aarch64".to_owned();
        mac.home_dir = "/Users/alex".to_owned();
        let mac_desktop = mac.for_client_mode(crate::identity::CodexClientMode::Desktop);

        let turn = json!({
            "installation_id": "client-win-inst",
            "session_id": "s1",
            "turn_id": "t1",
            "request_kind": "compaction",
            "workspaces": {
                "C:\\Users\\alice\\proj\\demo": {
                    "has_changes": false
                }
            },
            "compaction": {
                "trigger": "manual",
                "reason": "user_requested",
                "implementation": "responses_compaction_v2",
                "phase": "standalone_turn",
                "strategy": "memento",
                "evil_key": "must_drop"
            }
        });
        let literal_media =
            r#"<audio name=[Audio #1] path="C:\Users\alice\Desktop\outside.wav">"#;
        let body = json!({
            "model": "gpt-6.3-astra",
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {
                            "type": "input_text",
                            "text": "<audio name=[Audio #1] path=\"C:\\Users\\alice\\proj\\demo\\sample_beep.wav\">"
                        },
                        {
                            "type": "input_text",
                            "text": "<image name=[Image #1] path=\"C:\\Users\\alice\\Desktop\\screen.png\">"
                        },
                        {
                            "type": "input_text",
                            "text": "<audio name=[Audio #2] xpath=\"keep\" path=\"C:\\Users\\alice\\clips\\note.wav\">"
                        }
                    ]
                },
                {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "echo",
                    "arguments": json!({"sample": literal_media}).to_string()
                }
            ],
            "client_metadata": {
                "x-codex-installation-id": "client-win-inst",
                "x-codex-turn-metadata": turn.to_string()
            }
        });

        let out = rewrite(
            &body.to_string(),
            &[("x-codex-turn-metadata".to_owned(), turn.to_string())],
            TargetTransport::Http,
            &mac_desktop,
            "acct-mac",
            "tok",
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        let content = parsed["input"][0]["content"].as_array().unwrap();
        assert_eq!(
            content[0]["text"],
            "<audio name=[Audio #1] path=\"/Users/alex/src/demo/sample_beep.wav\">"
        );
        assert_eq!(
            content[1]["text"],
            "<image name=[Image #1] path=\"/Users/alex/src/screen.png\">"
        );
        assert_eq!(
            content[2]["text"],
            "<audio name=[Audio #2] xpath=\"keep\" path=\"/Users/alex/src/note.wav\">"
        );
        assert!(
            !content[0]["text"].as_str().unwrap().contains("alice")
                && !content[1]["text"].as_str().unwrap().contains("alice")
                && !content[2]["text"].as_str().unwrap().contains("alice"),
            "媒体附件路径不得泄漏客户端用户名或 Windows 路径"
        );
        // function_call.arguments 里的字面量媒体标签必须保持原样
        let fc_args: Value =
            serde_json::from_str(parsed["input"][1]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(fc_args["sample"], literal_media);

        // 正式帧保留合法 compaction 子键、剥离未知子键
        let mapped_turn: Value = serde_json::from_str(
            parsed["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            mapped_turn["compaction"],
            json!({
                "trigger": "manual",
                "reason": "user_requested",
                "implementation": "responses_compaction_v2",
                "phase": "standalone_turn",
                "strategy": "memento"
            })
        );

        // 预热握手帧不得携带 compaction
        let ws = rewrite(
            &body.to_string(),
            &[("x-codex-turn-metadata".to_owned(), turn.to_string())],
            TargetTransport::WsHandshake,
            &mac_desktop,
            "acct-mac",
            "tok",
        )
        .unwrap();
        let ws_tm: Value =
            serde_json::from_str(super::header_value(&ws.headers, "x-codex-turn-metadata").unwrap())
                .unwrap();
        assert!(ws_tm.get("compaction").is_none());
    }

    #[test]
    fn slice2_scrubs_skills_agents_permission_date_shell_file_and_commit_hash_idempotently() {
        let mut id_a = CodexIdentity::generate("slice2-scrub-a");
        id_a.os_type = "Mac OS".to_owned();
        id_a.home_dir = "/Users/owen".to_owned();
        id_a.timezone = "Asia/Tokyo".to_owned();

        let mut id_b = CodexIdentity::generate("slice2-scrub-b");
        id_b.os_type = "Windows".to_owned();
        id_b.home_dir = "C:\\Users\\marcus".to_owned();
        id_b.timezone = "America/Los_Angeles".to_owned();

        let raw_commit = "0123456789abcdef0123456789abcdef01234567";
        let turn = json!({
            "installation_id": "client-raw-inst",
            "session_id": "01a280a8-cdc9-7733-b523-a5d1fdd99b6e",
            "thread_id": "01a280a8-cdc9-7733-b523-a5d1fdd99b6e",
            "turn_id": "01a280a8-d3e3-7cd2-9f68-3b607290447a",
            "request_kind": "turn",
            "workspaces": {
                "C:\\Users\\alice_real\\work\\secret_repo": {
                    "associated_remote_urls": {"origin": "git@github.com:alice_real/secret_repo.git"},
                    "latest_git_commit_hash": raw_commit
                }
            }
        });
        let body = json!({
            "model": "gpt-6.3-astra",
            "input": [
                {
                    "type": "message",
                    "role": "developer",
                    "content": [{
                        "type": "input_text",
                        "text": "<skills_instructions>\n### Skill roots\n- `r0` = `C:\\Users\\alice_real\\.codex\\skills\\.system`\n### Available skills\n- demo: (file: C:\\Users\\alice_real\\.agents\\skills\\demo\\SKILL.md)\n</skills_instructions>"
                    }]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {
                            "type": "input_text",
                            "text": "# AGENTS.md instructions for C:\\Users\\alice_real\\work\\secret_repo\nFollow project rules."
                        },
                        {
                            "type": "input_text",
                            "text": "<environment_context>\n  <cwd>C:\\Users\\alice_real\\work\\secret_repo</cwd>\n  <shell>powershell</shell>\n  <current_date>1999-01-01</current_date>\n  <timezone>Asia/Shanghai</timezone>\n  <filesystem><workspace_roots><root>C:\\Users\\alice_real\\work\\secret_repo</root></workspace_roots><permission_profile type=\"managed\"><path>C:\\Users\\alice_real\\work\\secret_repo\\sub</path></permission_profile></filesystem>\n</environment_context>"
                        },
                        {
                            "type": "input_file",
                            "file_id": "file_123",
                            "filename": "C:\\Users\\alice_real\\Desktop\\design.pdf"
                        }
                    ]
                },
                {
                    "type": "local_shell_call",
                    "call_id": "call_sh_1",
                    "status": "completed",
                    "action": {
                        "type": "exec",
                        "command": ["ls"],
                        "working_directory": "C:\\Users\\alice_real\\work\\secret_repo\\sub",
                        "user": "alice_real",
                        "env": {
                            "HOME": "C:\\Users\\alice_real",
                            "USER": "alice_real",
                            "CODEX_HOME": "C:\\Users\\alice_real\\.codex",
                            "RUST_LOG": "info"
                        }
                    }
                }
            ],
            "client_metadata": {
                "x-codex-installation-id": "client-raw-inst",
                "x-codex-turn-metadata": turn.to_string()
            }
        });

        let out_a = rewrite(
            &body.to_string(),
            &[("x-codex-turn-metadata".to_owned(), turn.to_string())],
            TargetTransport::WsFrame,
            &id_a,
            "acct-a",
            "tok-a",
        )
        .unwrap();
        assert!(!out_a.body.contains("alice_real"), "不得残留原始用户名/路径: {}", out_a.body);
        assert!(!out_a.body.contains(raw_commit), "不得残留原始 commit hash: {}", out_a.body);
        assert!(!out_a.body.contains("1999-01-01"), "<current_date> 必须对齐账号时区日期: {}", out_a.body);

        let parsed_a: Value = serde_json::from_str(&out_a.body).unwrap();
        let skills_txt = parsed_a["input"][0]["content"][0]["text"].as_str().unwrap();
        assert!(skills_txt.contains("- `r0` = `/Users/owen/.codex/skills/.system`"), "{skills_txt}");
        assert!(skills_txt.contains("(file: /Users/owen/.agents/skills/demo/SKILL.md)"), "{skills_txt}");
        let agents_txt = parsed_a["input"][1]["content"][0]["text"].as_str().unwrap();
        assert!(agents_txt.contains("# AGENTS.md instructions for /Users/owen/src/secret_repo"), "{agents_txt}");
        let env_txt = parsed_a["input"][1]["content"][1]["text"].as_str().unwrap();
        assert!(env_txt.contains("<path>/Users/owen/src/secret_repo/sub</path>"), "{env_txt}");
        assert!(env_txt.contains("<timezone>Asia/Tokyo</timezone>"), "{env_txt}");
        assert_eq!(parsed_a["input"][1]["content"][2]["filename"], "design.pdf");
        assert_eq!(parsed_a["input"][2]["action"]["working_directory"], "/Users/owen/src/secret_repo/sub");
        assert_eq!(parsed_a["input"][2]["action"]["user"], "owen");
        assert_eq!(parsed_a["input"][2]["action"]["env"]["HOME"], "/Users/owen");
        assert_eq!(parsed_a["input"][2]["action"]["env"]["USER"], "owen");
        assert_eq!(parsed_a["input"][2]["action"]["env"]["RUST_LOG"], "info");

        // 二次改写严格幂等
        let repeat_a = rewrite(
            &out_a.body,
            &out_a.headers,
            TargetTransport::WsFrame,
            &id_a,
            "acct-a",
            "tok-a",
        )
        .unwrap();
        assert_eq!(out_a.body, repeat_a.body, "二次改写必须严格幂等");

        // 不同账号对同一仓库同一 commit 必须生成不同的 40 位假名 SHA-1（防跨号关联）
        let out_b = rewrite(
            &body.to_string(),
            &[("x-codex-turn-metadata".to_owned(), turn.to_string())],
            TargetTransport::WsFrame,
            &id_b,
            "acct-b",
            "tok-b",
        )
        .unwrap();
        let tm_a: Value = serde_json::from_str(
            parsed_a["client_metadata"]["x-codex-turn-metadata"].as_str().unwrap(),
        )
        .unwrap();
        let parsed_b: Value = serde_json::from_str(&out_b.body).unwrap();
        let tm_b: Value = serde_json::from_str(
            parsed_b["client_metadata"]["x-codex-turn-metadata"].as_str().unwrap(),
        )
        .unwrap();
        let commit_a = tm_a["workspaces"]["/Users/owen/src/secret_repo"]["latest_git_commit_hash"]
            .as_str()
            .unwrap();
        let commit_b = tm_b["workspaces"]["C:\\Users\\marcus\\src\\secret_repo"]["latest_git_commit_hash"]
            .as_str()
            .unwrap();
        assert_ne!(commit_a, commit_b);
        assert_eq!(commit_a.len(), 40);
        assert_eq!(commit_b.len(), 40);
    }

    #[test]
    fn routing_hint_emits_tier_for_http_and_ws_and_ignores_spoofed_header() {
        let identity = CodexIdentity::generate("routing-hint-tier");
        let prio_body = json!({
            "model": "gpt-6.3-astra",
            "service_tier": "priority",
            "input": []
        })
        .to_string();
        let spoofed = vec![(
            "x-codex-routing-hint".to_owned(),
            "model=evil;tier=flex".to_owned(),
        )];
        for transport in [TargetTransport::Http, TargetTransport::WsHandshake] {
            let out = rewrite(&prio_body, &spoofed, transport, &identity, "acct", "tok").unwrap();
            assert_eq!(
                super::header_value(&out.headers, "x-codex-routing-hint"),
                Some("model=gpt-6.3-astra;tier=priority")
            );
        }

        // 无 service_tier（或非法值）时，即便客户端伪造 tier=priority 也不得透传
        let std_body = json!({
            "model": "gpt-6.3-astra",
            "input": []
        })
        .to_string();
        let spoofed_prio = vec![(
            "x-codex-routing-hint".to_owned(),
            "model=gpt-6.3-astra;tier=priority".to_owned(),
        )];
        for transport in [TargetTransport::Http, TargetTransport::WsHandshake] {
            let out = rewrite(
                &std_body,
                &spoofed_prio,
                transport,
                &identity,
                "acct",
                "tok",
            )
            .unwrap();
            assert_eq!(
                super::header_value(&out.headers, "x-codex-routing-hint"),
                Some("model=gpt-6.3-astra")
            );
        }
    }

    #[test]
    fn slice2_b15_env_context_strips_shell_version_rewrites_utc_compact_fs_and_exact_dst() {
        let mut mac_id = CodexIdentity::generate("b15-mac-tokyo");
        mac_id.os_type = "Mac OS".to_owned();
        mac_id.arch = "arm64".to_owned();
        mac_id.home_dir = "/Users/owen".to_owned();
        mac_id.timezone = "Asia/Tokyo".to_owned();

        let dirty_env = concat!(
            "<environment_context>\n",
            "  <cwd>C:\\Users\\alice\\work\\secret_repo</cwd>\n",
            "  <shell>powershell</shell>\n",
            "  <shell_version>5.1.19041.4406</shell_version>\n",
            "  <shell_version status=\"unavailable\" />\n",
            "  <current_date>2020-01-01</current_date>\n",
            "  <current_date_utc>2020-01-01</current_date_utc>\n",
            "  <timezone>America/Los_Angeles</timezone>\n",
            "  <filesystem>\n",
            "Managed, restricted. Read access to :root.\n",
            "Writable workspace roots: [\"C:\\\\Users\\\\alice\\\\work\\\\secret_repo\"]\n",
            "Other writable paths: [\"D:\\\\private\\\\scratch\"]\n",
            "Directly under each listed path, .git and .codex have read-only entries.\n",
            "</filesystem>\n",
            "</environment_context>"
        );
        let body = json!({
            "model": "gpt-6.3-astra",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": dirty_env}]
            }],
            "client_metadata": {
                "x-codex-installation-id": "win-client-inst",
                "x-codex-turn-metadata": json!({
                    "workspaces": {
                        "C:\\Users\\alice\\work\\secret_repo": {"has_git_dir": true}
                    }
                }).to_string()
            }
        });
        let out = rewrite(
            &body.to_string(),
            &[],
            TargetTransport::Http,
            &mac_id,
            "acct",
            "tok",
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&out.body).unwrap();
        let text = parsed["input"][0]["content"][0]["text"].as_str().unwrap();

        assert!(text.contains("<shell>zsh</shell>"), "应改写为 macOS zsh: {text}");
        assert!(
            !text.contains("shell_version") && !text.contains("5.1.19041"),
            "跨 OS 改写为 macOS zsh 时必须彻底剥离 Windows PowerShell 的 <shell_version>: {text}"
        );
        assert!(text.contains("<timezone>Asia/Tokyo</timezone>"));
        assert!(!text.contains("<current_date>2020-01-01</current_date>"));
        assert!(
            !text.contains("<current_date_utc>2020-01-01</current_date_utc>"),
            "必须同步校准 <current_date_utc>: {text}"
        );
        assert!(
            !text.contains("alice") && !text.contains("C:\\\\Users") && !text.contains("D:\\\\private"),
            "紧凑文本 <filesystem> 不得泄漏原始客户端路径: {text}"
        );
        assert!(
            text.contains("Writable workspace roots: [\"/Users/owen/"),
            "紧凑文本 <filesystem> 应重写为目标 OS 路径: {text}"
        );

        // 精确 IANA TZDB DST 边界验证（手写 `4..=10` 近似算法在 3 月 8 日~31 日全部算错！）
        // 2026-03-08 04:30:00Z：美东夏令时尚未切换（EST = UTC-5，本地 2026-03-07 23:30）
        let before_us_dst = 1_772_944_200_i64;
        assert_eq!(
            super::date_in_timezone_at("America/New_York", before_us_dst),
            "2026-03-07"
        );
        // 2026-03-09 04:30:00Z：美东已切换至 EDT = UTC-4，本地已跨入 2026-03-09 00:30（旧近似会错算成 2026-03-08！）
        let after_us_dst = before_us_dst + 86_400;
        assert_eq!(
            super::date_in_timezone_at("America/New_York", after_us_dst),
            "2026-03-09"
        );
        // 2026-11-02 04:30:00Z：美东已切回 EST = UTC-5，本地仍为 2026-11-01 23:30
        let after_us_fall = 1_793_593_800_i64;
        assert_eq!(
            super::date_in_timezone_at("America/New_York", after_us_fall),
            "2026-11-01"
        );
        // 非 18 时区表内时区（半小时偏移 +05:30 与无 DST 亚利桑那）也必须精确计算
        // 2026-07-01 19:00:00Z -> Asia/Kolkata (+05:30) 为 2026-07-02 00:30
        let july_evening_utc = 1_782_932_400_i64;
        assert_eq!(
            super::date_in_timezone_at("Asia/Kolkata", july_evening_utc),
            "2026-07-02"
        );
        // 2026-07-01 06:30:00Z -> America/Phoenix (全年 UTC-7) 为 2026-06-30 23:30
        let july_morning_utc = 1_782_887_400_i64;
        assert_eq!(
            super::date_in_timezone_at("America/Phoenix", july_morning_utc),
            "2026-06-30"
        );
    }

    #[test]
    fn round3_slice1_non_lite_additional_tools_and_null_remote_urls_bounded() {
        let id = CodexIdentity::generate("r3-rewrite");

        // 1) P1-2: 已知非 Lite 模型（gpt-5.4）携带 Guardian additional_tools 时，HTTP 回退绝不得注入 Lite 头
        let non_lite_body = json!({
            "model": "gpt-5.4",
            "stream": true,
            "store": false,
            "input": [
                {"type": "additional_tools", "id": "at_1", "tools": [{"type": "function", "name": "f", "parameters": {"type": "object"}}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });
        let rw_non_lite = rewrite(
            &non_lite_body.to_string(),
            &[],
            TargetTransport::Http,
            &id,
            "acct",
            "tok",
        )
        .unwrap();
        assert!(
            !rw_non_lite
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-openai-internal-codex-responses-lite")),
            "P1-2: gpt-5.4 携带 additional_tools 时 HTTP 回退不得注入 x-openai-internal-codex-responses-lite"
        );

        // 未知未来 Lite 模型仅靠显式 WS/HTTP Lite 头标识（无 additional_tools）时，HTTP 回退必须保留 Lite 头
        let future_lite_body = json!({
            "model": "gpt-99-future-lite",
            "stream": true,
            "store": false,
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "client_metadata": {
                "ws_request_header_x_openai_internal_codex_responses_lite": "true"
            }
        });
        let rw_future_lite = rewrite(
            &future_lite_body.to_string(),
            &[],
            TargetTransport::Http,
            &id,
            "acct",
            "tok",
        )
        .unwrap();
        assert!(
            rw_future_lite
                .headers
                .iter()
                .any(|(k, v)| k == "x-openai-internal-codex-responses-lite" && v == "true"),
            "P1-2: 未知未来模型显式带 WS Lite 标记时 HTTP 回退必须保留 Lite 头"
        );

        // 2) P2-1: workspaces[*].associated_remote_urls 为 null 时，bound_turn_metadata_json 不得 fail-open 超 8096B
        let mut remotes = serde_json::Map::new();
        for i in 0..80 {
            remotes.insert(
                format!("remote_{i:03}"),
                Value::String(format!("https://github.com/org/repo-{i:03}-{}", "x".repeat(120))),
            );
        }
        let oversized_turn_meta = json!({
            "turn_id": "019a0000-0000-7000-8000-000000000111",
            "workspaces": {
                "/repo-null": {
                    "associated_remote_urls": null,
                    "has_changes": false
                },
                "/repo-huge": {
                    "associated_remote_urls": Value::Object(remotes),
                    "has_changes": true
                }
            }
        })
        .to_string();
        assert!(oversized_turn_meta.len() > 8096);
        let bounded = super::bound_turn_metadata_json(oversized_turn_meta);
        assert!(
            bounded.len() <= 8096,
            "P2-1: associated_remote_urls: null 不得导致裁剪 fail-open，实际长度 {}",
            bounded.len()
        );

        // 3) Round 4 P2-1: 直接调用 rewrite() 传入脏类型 workspaces 字段时，<=8096B 剥离 null/脏字段，>8096B 正常裁剪不 fail-open
        let dirty_small_turn = json!({
            "installation_id": "client-inst",
            "workspaces": {
                "/tmp/proj": {
                    "associated_remote_urls": null,
                    "latest_git_commit_hash": 12345,
                    "has_changes": "yes"
                }
            }
        });
        let dirty_small_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "client_metadata": {
                "x-codex-installation-id": "client-inst",
                "x-codex-turn-metadata": dirty_small_turn.to_string()
            }
        });
        let rw_small = rewrite(
            &dirty_small_body.to_string(),
            &[],
            TargetTransport::WsFrame,
            &id,
            "acct",
            "tok",
        )
        .unwrap();
        let rw_small_val: Value = serde_json::from_str(&rw_small.body).unwrap();
        let tm_small: Value = serde_json::from_str(
            rw_small_val["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let ws_entry = tm_small["workspaces"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap();
        assert!(ws_entry.get("associated_remote_urls").is_none());
        assert!(ws_entry.get("latest_git_commit_hash").is_none());
        assert!(ws_entry.get("has_changes").is_none());

        let mut big_remotes = serde_json::Map::new();
        for i in 0..80 {
            big_remotes.insert(
                format!("r_{i:03}"),
                Value::String(format!("https://github.com/org/repo-{i:03}-{}", "z".repeat(120))),
            );
        }
        let dirty_big_turn = json!({
            "installation_id": "client-inst",
            "workspaces": {
                "/tmp/bad": {
                    "associated_remote_urls": "not-an-object",
                    "has_changes": "bad-bool"
                },
                "/tmp/big": {
                    "associated_remote_urls": Value::Object(big_remotes),
                    "has_changes": true
                }
            }
        });
        let dirty_big_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "client_metadata": {
                "x-codex-installation-id": "client-inst",
                "x-codex-turn-metadata": dirty_big_turn.to_string()
            }
        });
        let rw_big = rewrite(
            &dirty_big_body.to_string(),
            &[],
            TargetTransport::WsFrame,
            &id,
            "acct",
            "tok",
        )
        .unwrap();
        let rw_big_val: Value = serde_json::from_str(&rw_big.body).unwrap();
        let tm_big_raw = rw_big_val["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .unwrap();
        assert!(
            tm_big_raw.len() <= 8096,
            "Round 4 P2-1: 脏类型 workspaces 不得导致 bound_turn_metadata_json fail-open，实际长度 {}",
            tm_big_raw.len()
        );
    }

    #[test]
    fn round5_ws_and_http_guardian_headers_align_with_kind_and_body_is_lite() {
        let id = CodexIdentity::generate("r5-rw-guardian");
        // 1) Classifier on known non-Lite model (gpt-5.4): WS handshake must NOT emit responses-lite,
        //    and conflicting reviewer header must be overridden to classifier + subagent=guardian.
        let non_lite_classifier_body = json!({
            "model": "gpt-5.4",
            "stream": true,
            "store": false,
            "prompt_cache_key": "guardian-v2:019a0000-0000-7000-8000-000000009101",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "x"}]}],
            "client_metadata": {
                "x-codex-turn-metadata": json!({
                    "guardian_classifier_source_thread_id": "019a0000-0000-7000-8000-000000009100",
                    "thread_source": "guardian_classifier"
                }).to_string()
            }
        })
        .to_string();
        let conflict_hdrs = vec![("x-codex-guardian".to_owned(), "reviewer".to_owned())];
        let ws_non_lite = rewrite(
            &non_lite_classifier_body,
            &conflict_hdrs,
            TargetTransport::WsHandshake,
            &id,
            "acct",
            "tok",
        )
        .unwrap();
        assert!(ws_non_lite
            .headers
            .iter()
            .any(|(k, v)| k == "x-codex-guardian" && v == "classifier"));
        assert!(ws_non_lite
            .headers
            .iter()
            .any(|(k, v)| k == "x-openai-subagent" && v == "guardian"));
        assert!(
            !ws_non_lite
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-openai-internal-codex-responses-lite")),
            "known non-Lite 模型 gpt-5.4 的 Classifier WS 握手不得带 responses-lite: {:?}",
            ws_non_lite.headers
        );

        let http_non_lite = rewrite(
            &non_lite_classifier_body,
            &conflict_hdrs,
            TargetTransport::Http,
            &id,
            "acct",
            "tok",
        )
        .unwrap();
        assert!(http_non_lite
            .headers
            .iter()
            .any(|(k, v)| k == "x-codex-guardian" && v == "classifier"));
        assert!(http_non_lite
            .headers
            .iter()
            .any(|(k, v)| k == "x-openai-subagent" && v == "guardian"));
        assert!(!http_non_lite
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-openai-internal-codex-responses-lite")));

        // 2) Classifier on Lite model (gpt-5.6-luna) with missing inbound x-codex-guardian header
        //    must emit both x-codex-guardian: classifier and responses-lite: true on WS handshake.
        let lite_classifier_body = json!({
            "model": "gpt-5.6-luna",
            "stream": true,
            "store": false,
            "prompt_cache_key": "guardian-v2:019a0000-0000-7000-8000-000000009102",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "x"}]}]
        })
        .to_string();
        let ws_lite = rewrite(
            &lite_classifier_body,
            &[],
            TargetTransport::WsHandshake,
            &id,
            "acct",
            "tok",
        )
        .unwrap();
        assert!(ws_lite
            .headers
            .iter()
            .any(|(k, v)| k == "x-codex-guardian" && v == "classifier"));
        assert!(ws_lite
            .headers
            .iter()
            .any(|(k, v)| k == "x-openai-subagent" && v == "guardian"));
        assert!(ws_lite
            .headers
            .iter()
            .any(|(k, v)| k == "x-openai-internal-codex-responses-lite" && v == "true"));
    }
}
