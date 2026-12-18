//! 将客户端 Responses 原文确定性地绑定到账号自己的 Codex 身份（对齐 `codex-cli 0.177.3`）。

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::identity::CodexIdentity;
use crate::json_patch::{patch_json_strings, JsonPatchError, StringKind};
use crate::raw_json::RawObject;
use crate::vendor::headers::{
    filter_beta_features, ACCEPT_ENCODING_HEADER, AUTHORIZATION_HEADER, CHATGPT_ACCOUNT_ID_HEADER,
    DEFAULT_EXCLUDE, DEFAULT_EXCLUDE_STREAM_FIELDS, DEFAULT_HTTP_ACCEPT_ENCODING,
    OPENAI_BETA_HEADER, ORIGINATOR_HEADER, RESPONSES_WEBSOCKETS_BETA, USER_AGENT_HEADER,
    VERSION_HEADER, X_CODEX_BETA_FEATURES_HEADER, X_CODEX_EXCLUDE_HEADER,
    X_CODEX_EXCLUDE_STREAM_FIELDS_HEADER, X_CODEX_INSTALLATION_ID_HEADER,
    X_CODEX_ROUTING_HINT_HEADER, X_CODEX_TURN_METADATA_HEADER,
    X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER, X_OPENAI_SUBAGENT_HEADER,
};
use crate::vendor::responses_metadata::{
    AGENT_NAME_KEY, ALLOWED_COMPACTION_METADATA_KEYS, ALLOWED_TURN_METADATA_KEYS,
    ALLOWED_WORKSPACE_ENTRY_KEYS, ANALYTICS_ENABLED_KEY, ASSOCIATED_REMOTE_URLS_KEY,
    COMPACTION_KEY, INSTALLATION_ID_KEY, LATEST_GIT_COMMIT_HASH_KEY,
    PREWARM_ALLOWED_TURN_METADATA_KEYS, REQUEST_KIND_KEY, SANDBOX_KEY, SANDBOX_MODE_KEY,
    TURN_ID_KEY, TURN_TRIGGER_KEY, WORKSPACES_KEY,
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
        .map(|turn| patch_turn_metadata(&turn.raw, identity, &mapper, options, false))
        .transpose()?;

    // WS 握手头的 `x-codex-turn-metadata` 恒为 `request_kind: "prewarm"`、`turn_id: ""`，
    // 优先取预热帧体内的 metadata，并强制规整为 prewarm 形态，防止下游正式轮头覆盖握手头。
    let patched_header_turn = if transport == TargetTransport::WsHandshake {
        match body_turn.as_ref().or(header_turn.as_ref()) {
            Some(turn) => Some(patch_turn_metadata(
                &turn.raw,
                identity,
                &mapper,
                options,
                true,
            )?),
            None => None,
        }
    } else {
        header_turn
            .as_ref()
            .map(|turn| patch_turn_metadata(&turn.raw, identity, &mapper, options, false))
            .transpose()?
            .or_else(|| patched_body_turn.clone())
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
    let body_is_lite = parsed_body
        .get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("additional_tools"))
        })
        || body_model.is_some_and(crate::translator::model_uses_responses_lite);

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
        ),
        TargetTransport::WsHandshake => ordered_ws_headers(
            client_headers,
            identity,
            chatgpt_account_id,
            access_token,
            patched_header_turn.as_deref(),
            body_model,
            body_service_tier,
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
    let options = RewriteOptions { analytics_enabled };
    let patched_body_turn = body_turn
        .as_ref()
        .map(|turn| patch_turn_metadata(&turn.raw, identity, &mapper, &options, false))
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
    Ok((patched_body, patched_body_turn))
}

/// HTTP 发送端使用与 Codex 相同的 zstd level 3；输入是最终请求体原文。
pub fn encode_http_body(body: &[u8]) -> Vec<u8> {
    zstd::bulk::compress(body, 3).expect("Responses JSON 的 zstd 压缩失败")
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

/// 根据 `originator` 推导一致的 `turn_trigger`。
pub(crate) fn expected_turn_trigger(originator: &str) -> &'static str {
    if originator.eq_ignore_ascii_case("codex_exec") {
        "exec"
    } else if originator.eq_ignore_ascii_case("codex_desktop") {
        "composer"
    } else {
        "tui"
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
) -> Result<String, RewriteError> {
    let src = RawObject::parse(raw).map_err(|source| RewriteError::TurnMetadataJson {
        location: "turn-metadata",
        source,
    })?;

    // 严格从全新 RawObject::new() 按正向白名单与官方 `0.178.0` 结构体键序重建（零黑名单删除、零未知键透传）。
    let allowed_keys = if force_prewarm {
        PREWARM_ALLOWED_TURN_METADATA_KEYS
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
            if let Ok(ws_src) = RawObject::parse(raw_val.get()) {
                let mut clean_ws = RawObject::new();
                for (ws_path, entry_raw) in ws_src.iter() {
                    if let Ok(entry_src) = RawObject::parse(entry_raw.get()) {
                        let mut clean_entry = RawObject::new();
                        for &ek in ALLOWED_WORKSPACE_ENTRY_KEYS {
                            if let Some(ev) = entry_src.get(ek) {
                                clean_entry.set_raw(ek, ev.to_owned());
                            }
                        }
                        let _ = clean_ws.set(ws_path, &clean_entry);
                    }
                }
                let _ = object.set(WORKSPACES_KEY, &clean_ws);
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

    // 校正 sandbox 与账号 OS 一致（Linux 统一 seccomp，macOS 为 seatbelt，Windows 为 windows_sandbox / windows_mxc）。
    // 仅当 sandbox_mode 显式为 danger-full-access 时允许 "none"。
    if let Some(current_sandbox) = object.get_str(SANDBOX_KEY) {
        let danger_full_access = object
            .get_str(SANDBOX_MODE_KEY)
            .is_some_and(|mode| mode == "danger-full-access");
        let target_sandbox = if danger_full_access {
            "none"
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

    // 校正 turn_trigger 与 identity.originator 一致。
    if !force_prewarm {
        if let Some(current_trigger) = object.get_str(TURN_TRIGGER_KEY) {
            let expected = expected_turn_trigger(&identity.originator);
            if current_trigger != expected {
                let _ = object.set(TURN_TRIGGER_KEY, expected);
            }
        }
    }

    let structured = object.to_json();
    patch_json_strings(&structured, true, |path, value, kind| {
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
    .map_err(json_patch_error)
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
    if output.contains("<permission_profile") {
        output = replace_all_xml_tags(&output, "path", |p| mapper.map_path(p));
    }
    output = replace_all_xml_tags(&output, "shell", |_| identity.shell_name().to_owned());
    let timezone_changed = !mapper.already_bound
        || extract_xml_tag(&output, "timezone")
            .is_some_and(|tz| tz.trim() != identity.timezone);
    output = replace_all_xml_tags(&output, "timezone", |_| identity.timezone.clone());
    if output.contains("<environment_context>")
        && output.contains("<current_date>")
        && timezone_changed
    {
        let aligned_date = current_date_in_timezone(&identity.timezone);
        output = replace_all_xml_tags(&output, "current_date", |_| aligned_date.clone());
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

/// 按目标 IANA 时区计算当前 `YYYY-MM-DD` 日期（纯标准库实现，无外部依赖），
/// 防止 `<timezone>` 被改写为美区/日区时 `<current_date>` 仍残留客户端本地跨日日期。
fn current_date_in_timezone(tz: &str) -> String {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let offset_secs = iana_standard_offset_secs(tz, now_secs);
    let local_days = (now_secs + offset_secs).div_euclid(86_400);
    let (year, month, day) = civil_from_days(local_days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Howard Hinnant civil_from_days 算法：Unix 天数（1970-01-01 = 0）→ 公历 (year, month, day)。
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

/// 常用 IANA 时区的 UTC 偏移秒数（含北美/欧洲夏令时近似），覆盖 `identity.rs` 全部代理地域时区。
fn iana_standard_offset_secs(tz: &str, utc_secs: i64) -> i64 {
    let (_, month, _) = civil_from_days(utc_secs.div_euclid(86_400));
    let north_dst = (4..=10).contains(&month);
    let south_dst = !(4..=9).contains(&month);
    let hours: i64 = match tz.trim() {
        "Etc/UTC" | "UTC" => 0,
        "America/New_York" | "America/Toronto" => if north_dst { -4 } else { -5 },
        "America/Chicago" => if north_dst { -5 } else { -6 },
        "America/Denver" => if north_dst { -6 } else { -7 },
        "America/Los_Angeles" | "America/Vancouver" => if north_dst { -7 } else { -8 },
        "Europe/London" => if north_dst { 1 } else { 0 },
        "Europe/Berlin" | "Europe/Amsterdam" | "Europe/Paris" => if north_dst { 2 } else { 1 },
        "Asia/Tokyo" | "Asia/Seoul" => 9,
        "Asia/Singapore" | "Asia/Hong_Kong" | "Asia/Taipei" | "Asia/Shanghai" => 8,
        "Australia/Sydney" => if south_dst { 11 } else { 10 },
        _ => 0,
    };
    hours * 3600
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

/// 真 `codex-cli 0.177.3` HTTP POST `/backend-api/codex/responses` 抓包头序。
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
    "x-openai-internal-codex-responses-lite",
    "x-codex-routing-hint",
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
/// 分别置第 1、第 5 位，`cookie` 插在第 6 位即 `chatgpt-account-id` 前；`x-codex-installation-id` 位于
/// `openai-beta` 与 `sec-websocket-extensions` 之间）。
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
    "x-codex-routing-hint",
    "x-codex-turn-state",
    "openai-beta",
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

fn ordered_http_headers(
    input: &[(String, String)],
    identity: &CodexIdentity,
    account_id: &str,
    access_token: &str,
    turn_metadata: Option<&str>,
    body_model: Option<&str>,
    body_service_tier: Option<&str>,
    body_is_lite: bool,
) -> Vec<(String, String)> {
    let mut output = Vec::new();
    for &name in HTTP_HEADER_ORDER {
        let value = match name {
            VERSION_HEADER => Some(identity.client_version.clone()),
            X_CODEX_INSTALLATION_ID_HEADER => Some(identity.installation_id.clone()),
            X_CODEX_EXCLUDE_STREAM_FIELDS_HEADER => {
                Some(DEFAULT_EXCLUDE_STREAM_FIELDS.to_owned())
            }
            X_CODEX_EXCLUDE_HEADER => Some(DEFAULT_EXCLUDE.to_owned()),
            X_CODEX_BETA_FEATURES_HEADER => {
                header_value(input, name).and_then(filter_beta_features)
            }
            X_CODEX_TURN_METADATA_HEADER => turn_metadata.map(ToOwned::to_owned),
            X_OPENAI_SUBAGENT_HEADER => header_value(input, name)
                .map(str::trim)
                .filter(|v| is_safe_subagent_value(v))
                .map(ToOwned::to_owned),
            X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER => {
                body_is_lite.then(|| "true".to_owned())
            }
            X_CODEX_ROUTING_HINT_HEADER => {
                validated_routing_hint(body_model, body_service_tier, header_value(input, name))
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

fn ordered_ws_headers(
    input: &[(String, String)],
    identity: &CodexIdentity,
    account_id: &str,
    access_token: &str,
    turn_metadata: Option<&str>,
    body_model: Option<&str>,
    body_service_tier: Option<&str>,
) -> Vec<(String, String)> {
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
            X_CODEX_BETA_FEATURES_HEADER => {
                header_value(input, name).and_then(filter_beta_features)
            }
            X_CODEX_TURN_METADATA_HEADER => turn_metadata.map(ToOwned::to_owned),
            X_OPENAI_SUBAGENT_HEADER => header_value(input, name)
                .map(str::trim)
                .filter(|v| is_safe_subagent_value(v))
                .map(ToOwned::to_owned),
            X_CODEX_ROUTING_HINT_HEADER => {
                validated_routing_hint(body_model, body_service_tier, header_value(input, name))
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
        assert_eq!(mapped_turn["turn_trigger"], "tui");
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
            &RewriteOptions { analytics_enabled: true },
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
        assert_eq!(super::header_value(&out.headers, "originator"), Some("codex_desktop"));
        assert!(
            super::header_value(&out.headers, "user-agent")
                .unwrap()
                .contains("(Windows 10.0.26300; x86_64) dumb (codex_desktop;"),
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
}
