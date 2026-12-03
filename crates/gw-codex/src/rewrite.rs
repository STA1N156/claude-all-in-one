//! 将客户端 Responses 原文确定性地绑定到账号自己的 Codex 身份。

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::identity::CodexIdentity;
use crate::json_patch::{patch_json_strings, JsonPatchError, StringKind};
use crate::vendor::headers::{
    AUTHORIZATION_HEADER, CHATGPT_ACCOUNT_ID_HEADER, ORIGINATOR_HEADER, RESPONSES_WEBSOCKETS_BETA,
    USER_AGENT_HEADER, VERSION_HEADER, X_CODEX_TURN_METADATA_HEADER,
};
use crate::vendor::responses_metadata::{
    ASSOCIATED_REMOTE_URLS_KEY, INSTALLATION_ID_KEY, WORKSPACES_KEY,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetTransport {
    Http,
    WsHandshake,
    WsFrame,
}

/// HTTP 传输层在已有请求头之后依次追加 host、content-length。
pub const HTTP_TRANSPORT_GENERATED_HEADERS: &[&str] = &["host", "content-length"];
/// WebSocket 传输层把 Host 放在第 1 位、Sec-WebSocket-Key 放在第 5 位。
pub const WS_TRANSPORT_GENERATED_HEADERS: &[&str] = &["Host", "Sec-WebSocket-Key"];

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

/// 只替换身份和本地环境信息，会话、缓存及路由字段继续使用客户端原值。
pub fn rewrite(
    body: &str,
    client_headers: &[(String, String)],
    transport: TargetTransport,
    identity: &CodexIdentity,
    chatgpt_account_id: &str,
    access_token: &str,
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
                .and_then(|value| value.get("x-codex-installation-id"))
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
        .map(|turn| patch_turn_metadata(&turn.raw, identity, &mapper))
        .transpose()?;
    let patched_header_turn = header_turn
        .as_ref()
        .map(|turn| patch_turn_metadata(&turn.raw, identity, &mapper))
        .transpose()?
        .or_else(|| patched_body_turn.clone());

    let patched_body = patch_json_strings(body, false, |path, value, kind| {
        if kind != StringKind::Value {
            return None;
        }
        if path == ["client_metadata", "x-codex-installation-id"] {
            return (value != identity.installation_id).then(|| identity.installation_id.clone());
        }
        if path == ["client_metadata", X_CODEX_TURN_METADATA_HEADER] {
            return patched_body_turn
                .as_ref()
                .filter(|patched| patched.as_str() != value)
                .cloned();
        }
        if path.first().is_some_and(|segment| segment == "input")
            && value.contains("<environment_context>")
        {
            let patched = rewrite_environment_context_text(value, &mapper, &identity.timezone);
            return (patched != value).then_some(patched);
        }
        None
    })
    .map_err(json_patch_error)?;

    let headers = match transport {
        TargetTransport::Http => ordered_http_headers(
            client_headers,
            identity,
            chatgpt_account_id,
            access_token,
            patched_header_turn.as_deref(),
        ),
        TargetTransport::WsHandshake => ordered_ws_headers(
            client_headers,
            identity,
            chatgpt_account_id,
            access_token,
            patched_header_turn.as_deref(),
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

/// HTTP 发送端使用与 Codex 相同的 zstd level 3；输入是最终请求体原文。
pub fn encode_http_body(body: &[u8]) -> Vec<u8> {
    zstd::bulk::compress(body, 3).expect("Responses JSON 的 zstd 压缩失败")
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
) -> Result<String, RewriteError> {
    patch_json_strings(raw, true, |path, value, kind| {
        if kind == StringKind::Value && path == [INSTALLATION_ID_KEY] {
            return (value != identity.installation_id).then(|| identity.installation_id.clone());
        }
        if kind == StringKind::Key && path.len() == 2 && path[0] == WORKSPACES_KEY {
            let mapped = mapper.map_workspace(value);
            return (mapped != value).then_some(mapped);
        }
        if kind == StringKind::Value
            && !mapper.already_bound
            && path.len() == 4
            && path[0] == WORKSPACES_KEY
            && path[2] == ASSOCIATED_REMOTE_URLS_KEY
        {
            let mapped = map_git_remote(value, &mapper.installation_id);
            return (mapped != value).then_some(mapped);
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
        let paths: BTreeSet<String> = turns
            .filter_map(|turn| turn.get(WORKSPACES_KEY).and_then(Value::as_object))
            .flat_map(|workspaces| workspaces.keys().cloned())
            .collect();
        let mut name_counts = BTreeMap::new();
        for path in &paths {
            *name_counts.entry(repository_name(path)).or_insert(0_usize) += 1;
        }
        let mappings = paths
            .into_iter()
            .map(|path| {
                let mapped = if already_bound {
                    path.clone()
                } else {
                    map_root_path(
                        &path,
                        &identity.home_dir,
                        name_counts.get(&repository_name(&path)).copied() == Some(1),
                    )
                };
                (path, mapped)
            })
            .collect();
        Self {
            home_dir: identity.home_dir.clone(),
            installation_id: identity.installation_id.clone(),
            already_bound,
            mappings,
        }
    }

    fn map_workspace(&self, path: &str) -> String {
        if self.already_bound {
            return path.to_owned();
        }
        self.mappings
            .iter()
            .find(|(original, _)| original == path)
            .map(|(_, mapped)| mapped.clone())
            .unwrap_or_else(|| map_root_path(path, &self.home_dir, true))
    }

    fn map_path(&self, path: &str) -> String {
        if self.already_bound {
            return path.to_owned();
        }
        if let Some((original, mapped)) = self
            .mappings
            .iter()
            .find(|(original, _)| path == original || path_is_below(path, original))
        {
            let suffix = &path[original.len()..];
            return format!("{mapped}{suffix}");
        }
        map_root_path(path, &self.home_dir, true)
    }
}

fn path_is_below(path: &str, root: &str) -> bool {
    path.strip_prefix(root)
        .and_then(|suffix| suffix.chars().next())
        .is_some_and(|ch| ch == '/' || ch == '\\')
}

fn map_root_path(path: &str, home_dir: &str, unique_name: bool) -> String {
    let name = repository_name(path);
    let name = if unique_name {
        name
    } else {
        format!("{name}-{}", short_hash(path))
    };
    format!("{}/src/{name}", home_dir.trim_end_matches('/'))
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
    let namespace = short_hash(installation_id);
    format!("https://github.com/device-{namespace}/{name}.git")
}

fn short_hash(value: &str) -> String {
    Sha256::digest(value.as_bytes())[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn rewrite_environment_context_text(text: &str, mapper: &PathMapper, timezone: &str) -> String {
    let mut output = text.to_owned();
    if let Some(cwd) = xml_tag_content(text, "cwd") {
        output = replace_xml_tag(&output, "cwd", &mapper.map_path(&cwd));
    }
    replace_xml_tag(&output, "timezone", timezone)
}

fn xml_tag_content(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].to_owned())
}

fn replace_xml_tag(text: &str, tag: &str, replacement: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let Some(open_at) = text.find(&open) else {
        return text.to_owned();
    };
    let content_at = open_at + open.len();
    let Some(relative_close) = text[content_at..].find(&close) else {
        return text.to_owned();
    };
    let close_at = content_at + relative_close;
    let mut output = text[..open_at].to_owned();
    output.push_str(&open);
    output.push_str(replacement);
    output.push_str(&text[close_at..]);
    output
}

const HTTP_HEADER_ORDER: &[&str] = &[
    "version",
    "x-codex-beta-features",
    "x-codex-turn-state",
    "x-codex-window-id",
    "x-codex-turn-metadata",
    "x-codex-parent-thread-id",
    "x-openai-subagent",
    "x-openai-internal-codex-responses-lite",
    "x-codex-routing-hint",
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
];

const WS_HEADER_ORDER: &[&str] = &[
    "connection",
    "upgrade",
    "sec-websocket-version",
    "chatgpt-account-id",
    "authorization",
    "user-agent",
    "originator",
    "openai-beta",
    "version",
    "x-codex-beta-features",
    "x-codex-turn-state",
    "x-client-request-id",
    "session-id",
    "thread-id",
    "x-codex-window-id",
    "x-codex-turn-metadata",
    "x-codex-parent-thread-id",
    "x-openai-subagent",
    "x-codex-routing-hint",
    "x-oai-attestation",
    "sec-websocket-extensions",
];

fn ordered_http_headers(
    input: &[(String, String)],
    identity: &CodexIdentity,
    account_id: &str,
    access_token: &str,
    turn_metadata: Option<&str>,
) -> Vec<(String, String)> {
    let mut output = Vec::new();
    for &name in HTTP_HEADER_ORDER {
        let value = match name {
            VERSION_HEADER => Some(identity.client_version.clone()),
            X_CODEX_TURN_METADATA_HEADER => turn_metadata.map(ToOwned::to_owned),
            "accept" => Some("text/event-stream".to_owned()),
            "content-encoding" => Some("zstd".to_owned()),
            "content-type" => Some("application/json".to_owned()),
            AUTHORIZATION_HEADER => Some(authorization_value(access_token)),
            CHATGPT_ACCOUNT_ID_HEADER => Some(account_id.to_owned()),
            ORIGINATOR_HEADER => Some(identity.originator.clone()),
            USER_AGENT_HEADER => Some(identity.user_agent()),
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
) -> Vec<(String, String)> {
    let mut output = Vec::new();
    for &name in WS_HEADER_ORDER {
        let value = match name {
            "connection" => Some("Upgrade".to_owned()),
            "upgrade" => Some("websocket".to_owned()),
            "sec-websocket-version" => Some("13".to_owned()),
            "chatgpt-account-id" => Some(account_id.to_owned()),
            "authorization" => Some(authorization_value(access_token)),
            "user-agent" => Some(identity.user_agent()),
            "originator" => Some(identity.originator.clone()),
            "openai-beta" => Some(RESPONSES_WEBSOCKETS_BETA.to_owned()),
            "version" => Some(identity.client_version.clone()),
            X_CODEX_TURN_METADATA_HEADER => turn_metadata.map(ToOwned::to_owned),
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

    use super::{rewrite, TargetTransport};
    use crate::identity::CodexIdentity;

    #[test]
    fn rewrites_workspaces_remotes_and_environment_together() {
        let mut identity = CodexIdentity::generate("path-test");
        identity.home_dir = "/home/fixed".to_owned();
        identity.timezone = "Asia/Singapore".to_owned();
        let turn = json!({
            "installation_id": "client-installation",
            "session_id": "session-original",
            "turn_id": "turn-original",
            "workspaces": {
                "/Users/alice/proj/foo": {
                    "associated_remote_urls": {"origin": "git@github.com:alice/foo.git"},
                    "latest_git_commit_hash": "abc123"
                }
            }
        });
        let body = json!({
            "model": "gpt-test",
            "input": [{"type": "message", "content": [{"text": "<environment_context>\n<cwd>/Users/alice/proj/foo</cwd>\n<timezone>Etc/UTC</timezone>\n</environment_context>"}]}],
            "prompt_cache_key": "cache-original",
            "client_metadata": {
                "x-codex-installation-id": "client-installation",
                "x-codex-turn-metadata": turn.to_string()
            }
        });
        let headers = vec![("x-codex-turn-metadata".to_owned(), turn.to_string())];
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
        assert!(workspace["associated_remote_urls"]["origin"]
            .as_str()
            .unwrap()
            .starts_with("https://github.com/device-"));
        assert!(workspace["associated_remote_urls"]["origin"]
            .as_str()
            .unwrap()
            .ends_with("/foo.git"));
        assert_eq!(workspace["latest_git_commit_hash"], "abc123");
        assert_eq!(mapped_turn["session_id"], "session-original");
        assert_eq!(mapped_turn["turn_id"], "turn-original");
        assert_eq!(output_body["prompt_cache_key"], "cache-original");
        let text = output_body["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains("<cwd>/home/fixed/src/foo</cwd>"));
        assert!(text.contains("<timezone>Asia/Singapore</timezone>"));
    }

    #[test]
    fn same_identity_rewrite_is_idempotent() {
        let identity = CodexIdentity::generate("idempotence");
        let turn = json!({
            "installation_id": "client-installation",
            "workspaces": {"/tmp/client/foo": {}}
        });
        let body = json!({
            "input": "<environment_context><cwd>/tmp/client/foo</cwd><timezone>Etc/UTC</timezone></environment_context>",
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
}
