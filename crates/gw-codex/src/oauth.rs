//! Codex ChatGPT OAuth 登录授权与换码（对齐 `openai/codex` `rust-v0.178.0` `codex-rs/login`）。
//!
//! 关键不变量：
//! - 授权端点参数顺序、PKCE S256（64B verifier / 32B state）、`scope`、`redirect_uri` 与 `extra_parameters`
//!   严格对齐官方 `codex-rs/login/src/oauth/authorization.rs` 与 `server.rs`。
//! - 换码端点 `POST /oauth/token` 采用 **`application/x-www-form-urlencoded`**（`TokenEncoding::Form`）
//!   且走 `gw-codex` 真实 `rustls` TLS 指纹与选定 HTTP(S) 代理（与后续 refresh / 推理一致）；
//!   无代理时默认 fail-closed 拒绝，仅在显式 `allow_direct: true`（纯刷 RT 不可上号模式）下允许直连。
//! - 所有授权码、PKCE verifier、token 明文与代理凭据绝不写入日志或错误原文回显。

use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::auth::{
    classify_refresh_error_with_headers, format_unix_utc, jwt_chatgpt_account_id,
    jwt_chatgpt_user_id, jwt_email, jwt_expires_at, jwt_plan_type, map_transport_error,
    CODEX_CLIENT_ID,
};
use crate::config::CodexConfig;
use crate::guard::{DriftInspection, ProtocolGuard};
use crate::identity::{CodexClientMode, CodexIdentity, DEFAULT_CODEX_ORIGINATOR};
use crate::quota::plan_display_name;
use crate::transport::{http, HttpTlsProfile};

/// 官方默认 OAuth issuer（`codex-rs/login/src/server.rs:80`）。
pub const DEFAULT_AUTH_BASE_URL: &str = "https://auth.openai.com";

/// 官方 Codex CLI 0.178.0 Hydra allow-list 默认回调地址（`codex-rs/login/src/server.rs:81,234`）。
pub const DEFAULT_REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";

/// 官方 Codex CLI 0.178.0 授权 scope（`codex-rs/login/src/server.rs:697`）。
pub const CODEX_OAUTH_SCOPE: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";

/// 生成 PKCE `(code_verifier, code_challenge)`（64 字节 CSPRNG + S256，对齐 `codex-rs/login/src/oauth/pkce.rs`）。
pub fn gen_pkce() -> (String, String) {
    let mut bytes = [0u8; 64];
    rand::rng().fill_bytes(&mut bytes);
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

/// 生成 32 字节 CSRF `state`（对齐 `codex-rs/login/src/oauth/authorization.rs:44-48`）。
pub fn gen_state() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// 构造官方 Codex CLI 0.178.0 授权 URL（查询参数顺序与 `authorization.rs:27-39` + `server.rs:675-703` 一致）。
pub fn build_authorize_url(
    auth_base_url: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
    originator: Option<&str>,
) -> Result<String, String> {
    let base = auth_base_url.trim().trim_end_matches('/');
    let endpoint = format!("{base}/oauth/authorize");
    let mut url = Url::parse(&endpoint).map_err(|e| format!("Codex OAuth 授权地址无效: {e}"))?;
    let effective_originator = originator
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_CODEX_ORIGINATOR);
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", CODEX_CLIENT_ID);
        query.append_pair("redirect_uri", redirect_uri);
        query.append_pair("code_challenge", code_challenge);
        query.append_pair("code_challenge_method", "S256");
        query.append_pair("state", state);
        query.append_pair("scope", CODEX_OAUTH_SCOPE);
        query.append_pair("id_token_add_organizations", "true");
        query.append_pair("codex_cli_simplified_flow", "true");
        query.append_pair("originator", effective_originator);
    }
    Ok(url.into())
}

/// 生成兼容官方 `~/.codex/auth.json`（`AuthDotJson`）与 `gw_codex::import` 的 JSON 文档。
pub fn build_codex_auth_json(
    id_token: &str,
    access_token: &str,
    refresh_token: &str,
    chatgpt_account_id: Option<&str>,
    last_refresh: &str,
) -> Value {
    let mut tokens = Map::new();
    tokens.insert("id_token".to_owned(), Value::String(id_token.to_owned()));
    tokens.insert(
        "access_token".to_owned(),
        Value::String(access_token.to_owned()),
    );
    tokens.insert(
        "refresh_token".to_owned(),
        Value::String(refresh_token.to_owned()),
    );
    if let Some(aid) = chatgpt_account_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tokens.insert("account_id".to_owned(), Value::String(aid.to_owned()));
    }
    serde_json::json!({
        "auth_mode": "chatgpt",
        "OPENAI_API_KEY": Value::Null,
        "tokens": Value::Object(tokens),
        "last_refresh": last_refresh,
    })
}

/// router → worker `POST /oauth/exchange` 时经 `state` 字段透传的 Codex 换码上下文。
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct CodexExchangeState {
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub originator: Option<String>,
    #[serde(default)]
    pub codex_os_type: Option<String>,
    /// 预先冻结（或原位续签沿用）的 `codex_*` 设备画像字段，保证换码与后续刷新/推理使用同一份 UA 与 OS TLS 指纹。
    #[serde(default)]
    pub codex_identity: Option<Map<String, Value>>,
    /// 仅当操作员明确勾选「直连仅刷 RT（不可直接上号）」时才为 true；默认 false（fail-closed）。
    #[serde(default)]
    pub allow_direct: bool,
}

fn parse_exchange_state(raw: &str) -> CodexExchangeState {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        serde_json::from_str(trimmed).unwrap_or_default()
    } else {
        CodexExchangeState::default()
    }
}

fn scrub_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        let s = secret.trim();
        if s.len() >= 6 {
            out = out.replace(s, "[REDACTED]");
        }
    }
    out
}

/// 执行 Codex `authorization_code` 换码（`POST {auth_base_url}/oauth/token`，`application/x-www-form-urlencoded`）。
///
/// 返回包含 `access_token`、`refresh_token`、`id_token`、`expires_at`、`last_refresh`
/// 以及（若 JWT 中存在）`chatgpt_account_id`、`email`、`plan_type`、`subscription_title` 的 JSON 对象。
pub async fn exchange_authorization_code(
    config: &CodexConfig,
    guard: Option<&ProtocolGuard>,
    proxy: Option<&str>,
    code: &str,
    verifier: &str,
    state_json: &str,
) -> Result<Value, UpstreamError> {
    let code = code.trim();
    let verifier = verifier.trim();
    if code.is_empty() || verifier.is_empty() {
        return Err(
            UpstreamError::bad_request("Codex OAuth 换码缺少 code 或 PKCE verifier")
                .with_delivery(RequestDelivery::NotSubmitted),
        );
    }

    let ctx = parse_exchange_state(state_json);
    let redirect_uri = ctx
        .redirect_uri
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_REDIRECT_URI);

    let normalized_proxy = proxy.map(str::trim).filter(|s| !s.is_empty());
    let validated_proxy = match normalized_proxy {
        Some(p) => {
            let parsed = Url::parse(p).map_err(|e| {
                UpstreamError::bad_request(format!("codex 代理 URL 无效：{e}"))
                    .with_delivery(RequestDelivery::NotSubmitted)
            })?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(UpstreamError::bad_request(
                    "codex 只支持 http/https CONNECT 代理，禁止回退直连",
                )
                .with_delivery(RequestDelivery::NotSubmitted));
            }
            Some(p.to_owned())
        }
        None => {
            if !ctx.allow_direct {
                return Err(UpstreamError::bad_request(
                    "codex OAuth 换码必须配置 http/https 代理（或显式确认直连仅刷 RT）",
                )
                .with_delivery(RequestDelivery::NotSubmitted));
            }
            None
        }
    };

    let account_seed = ctx
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let guard_subject = account_seed.unwrap_or("codex-oauth");
    if let Some(g) = guard {
        g.check_account_before_send(guard_subject)?;
    }

    let seed = account_seed.unwrap_or("codex-oauth-mint");
    let mut identity = match ctx.codex_identity.as_ref() {
        Some(extra_identity) => {
            CodexIdentity::resolve_preserving_with_proxy(extra_identity, seed, validated_proxy.as_deref())
                .0
                .for_client_mode(CodexClientMode::Cli)
        }
        None => {
            if let Some(os_type) = ctx
                .codex_os_type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let mut partial = Map::new();
                partial.insert("codex_os_type".to_owned(), Value::String(os_type.to_owned()));
                CodexIdentity::resolve_preserving_with_proxy(&partial, seed, validated_proxy.as_deref())
                    .0
                    .for_client_mode(CodexClientMode::Cli)
            } else {
                CodexIdentity::generate_for_proxy(seed, validated_proxy.as_deref())
                    .for_client_mode(CodexClientMode::Cli)
            }
        }
    };
    if let Some(orig) = ctx
        .originator
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        identity.originator = orig.to_owned();
    }
    let runtime_os = identity.runtime_os();

    let mut transport = config.transport.clone();
    transport.proxy_url = validated_proxy;
    transport.account_id = account_seed.map(ToOwned::to_owned);
    transport.http_tls_profile = HttpTlsProfile::from_runtime_os(runtime_os);
    // 对齐官方 OAuth 请求超时上界（45s TTFB / 15s body）。
    transport.ttfb_timeout = transport.ttfb_timeout.min(Duration::from_secs(45));
    transport.body_read_timeout = transport.body_read_timeout.min(Duration::from_secs(15));

    // 对齐 `codex-rs/login/src/oauth/client.rs:83-89, 125-131`：form-urlencoded 参数与顺序。
    let form_body = {
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        form.extend_pairs([
            ("grant_type", "authorization_code"),
            ("client_id", CODEX_CLIENT_ID),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
        ]);
        form.finish()
    };

    // 头序对齐官方 Codex 0.178.0 reqwest 客户端（content-type -> originator -> user-agent -> accept -> accept-encoding）。
    let headers = vec![
        (
            "content-type".to_owned(),
            "application/x-www-form-urlencoded".to_owned(),
        ),
        ("originator".to_owned(), identity.originator.clone()),
        ("user-agent".to_owned(), identity.user_agent()),
        ("accept".to_owned(), "*/*".to_owned()),
        ("accept-encoding".to_owned(), "zstd,gzip".to_owned()),
    ];

    let token_url = format!("{}/oauth/token", config.auth_base_url.trim_end_matches('/'));
    tracing::info!(
        has_proxy = transport.proxy_url.is_some(),
        allow_direct = ctx.allow_direct,
        "codex 开始 OAuth authorization_code 换码"
    );

    let response = http::post(&token_url, headers, form_body.into_bytes(), &transport)
        .await
        .map_err(|err| {
            let mut mapped = map_transport_error(err);
            mapped.message = scrub_secrets(&mapped.message, &[code, verifier]);
            mapped
        })?;
    let status = response.status;
    let resp_headers = response.headers.clone();
    let bytes = response.into_bytes().await.map_err(|err| {
        let mut mapped = map_transport_error(err);
        mapped.message = scrub_secrets(&mapped.message, &[code, verifier]);
        mapped
    })?;

    if !(200..300).contains(&status) {
        if let Some(g) = guard {
            match g.inspect_oauth_refresh_error(status, &resp_headers, &bytes, guard_subject) {
                DriftInspection::Tripped(err) => return Err(err),
                DriftInspection::BelowThreshold => {
                    return Err(UpstreamError::new(
                        UpstreamErrorKind::TemporarilyBlocked,
                        format!("Codex OAuth 换码遇到协议漂移信号（http_{status}，待多号确认）"),
                    )
                    .with_status(status));
                }
                DriftInspection::None => {}
            }
        }
        let mut err = classify_refresh_error_with_headers(status, &resp_headers, &bytes);
        err.message = scrub_secrets(&err.message, &[code, verifier]);
        // 换码失败（如授权码已过期/invalid_grant）面向管理员时归为 BadRequest/相应状态，不误触账号禁用逻辑。
        if status == 400 && err.kind == UpstreamErrorKind::TokenInvalid {
            err.kind = UpstreamErrorKind::BadRequest;
        }
        return Err(err);
    }

    let payload: Value = serde_json::from_slice(&bytes).map_err(|e| {
        UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("Codex OAuth 换码响应 JSON 无效：{e}"),
        )
    })?;
    if let Some(g) = guard {
        g.inspect_oauth_token_type(&payload)?;
    }

    let access_token = payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(UpstreamErrorKind::ServerError, "换码响应缺少 access_token")
        })?;
    let refresh_token = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(UpstreamErrorKind::ServerError, "换码响应缺少 refresh_token")
        })?;
    let id_token = payload
        .get("id_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(UpstreamErrorKind::ServerError, "换码响应缺少 id_token")
        })?;

    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let expires_at = jwt_expires_at(access_token).or_else(|| {
        payload
            .get("expires_in")
            .and_then(Value::as_i64)
            .filter(|&secs| secs > 0)
            .map(|secs| format_unix_utc(now_unix.saturating_add(secs)))
    });
    let last_refresh = jiff::Timestamp::now().to_string();

    let chatgpt_account_id = jwt_chatgpt_account_id(id_token)
        .or_else(|| jwt_chatgpt_account_id(access_token));
    let chatgpt_user_id =
        jwt_chatgpt_user_id(id_token).or_else(|| jwt_chatgpt_user_id(access_token));
    let email = jwt_email(id_token).or_else(|| jwt_email(access_token));
    let plan_type = jwt_plan_type(id_token).or_else(|| jwt_plan_type(access_token));

    let mut out = Map::new();
    out.insert(
        "access_token".to_owned(),
        Value::String(access_token.to_owned()),
    );
    out.insert(
        "refresh_token".to_owned(),
        Value::String(refresh_token.to_owned()),
    );
    out.insert("id_token".to_owned(), Value::String(id_token.to_owned()));
    if let Some(exp) = expires_at {
        out.insert("expires_at".to_owned(), Value::String(exp));
    }
    out.insert("last_refresh".to_owned(), Value::String(last_refresh));
    if let Some(aid) = chatgpt_account_id {
        out.insert("chatgpt_account_id".to_owned(), Value::String(aid));
    }
    if let Some(uid) = chatgpt_user_id {
        out.insert("chatgpt_user_id".to_owned(), Value::String(uid));
    }
    if let Some(mail) = email {
        out.insert("email".to_owned(), Value::String(mail));
    }
    if let Some(plan) = plan_type {
        let title = plan_display_name(&plan);
        out.insert("plan_type".to_owned(), Value::String(plan));
        out.insert("subscription_title".to_owned(), Value::String(title));
    }

    tracing::info!("codex OAuth authorization_code 换码成功");
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    fn make_jwt(claims: Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("{header}.{payload}.sig")
    }

    #[test]
    fn pkce_and_state_match_official_01780_format() {
        let (verifier, challenge) = gen_pkce();
        // 64 bytes base64url no-pad = 86 chars
        assert_eq!(verifier.len(), 86);
        // 32 bytes SHA-256 base64url no-pad = 43 chars
        assert_eq!(challenge.len(), 43);
        let recomputed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(challenge, recomputed);

        let state = gen_state();
        assert_eq!(state.len(), 43);
        assert!(state
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')));
    }

    #[test]
    fn build_authorize_url_matches_official_01780_param_order_and_values() {
        let url_str = build_authorize_url(
            DEFAULT_AUTH_BASE_URL,
            DEFAULT_REDIRECT_URI,
            "test-challenge",
            "test-state",
            None,
        )
        .unwrap();
        let parsed = Url::parse(&url_str).unwrap();
        assert_eq!(parsed.scheme(), "https");
        assert_eq!(parsed.host_str(), Some("auth.openai.com"));
        assert_eq!(parsed.path(), "/oauth/authorize");
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("response_type".into(), "code".into()),
                ("client_id".into(), CODEX_CLIENT_ID.into()),
                ("redirect_uri".into(), DEFAULT_REDIRECT_URI.into()),
                ("code_challenge".into(), "test-challenge".into()),
                ("code_challenge_method".into(), "S256".into()),
                ("state".into(), "test-state".into()),
                ("scope".into(), CODEX_OAUTH_SCOPE.into()),
                ("id_token_add_organizations".into(), "true".into()),
                ("codex_cli_simplified_flow".into(), "true".into()),
                ("originator".into(), DEFAULT_CODEX_ORIGINATOR.into()),
            ]
        );
    }

    #[test]
    fn build_codex_auth_json_round_trips_through_codex_import() {
        let id_token = make_jwt(serde_json::json!({
            "email": "alice@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct-ws-001",
                "chatgpt_plan_type": "plus"
            }
        }));
        let access_token = make_jwt(serde_json::json!({
            "exp": 1_900_000_000_i64
        }));
        let doc = build_codex_auth_json(
            &id_token,
            &access_token,
            "rt_test_001",
            Some("acct-ws-001"),
            "2026-12-20T00:00:00Z",
        );
        let raw = serde_json::to_string(&doc).unwrap();
        assert!(crate::import::looks_like_codex_import(&raw));
        let accounts = crate::import::import_accounts(&raw).unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].extra_str("refresh_token"), Some("rt_test_001"));
        assert_eq!(
            accounts[0].extra_str("chatgpt_account_id"),
            Some("acct-ws-001")
        );
        assert_eq!(accounts[0].extra_str("email"), Some("alice@example.com"));
        assert_eq!(accounts[0].extra_str("plan_type"), Some("plus"));
    }

    #[tokio::test]
    async fn exchange_rejects_missing_proxy_unless_allow_direct_is_explicit() {
        let cfg = CodexConfig::default();
        let err = exchange_authorization_code(&cfg, None, None, "code-1", "verifier-1", "{}")
            .await
            .unwrap_err();
        assert_eq!(err.kind, UpstreamErrorKind::BadRequest);
        assert_eq!(err.delivery, RequestDelivery::NotSubmitted);

        let err_socks = exchange_authorization_code(
            &cfg,
            None,
            Some("socks5://127.0.0.1:1080"),
            "code-1",
            "verifier-1",
            r#"{"allow_direct":true}"#,
        )
        .await
        .unwrap_err();
        assert_eq!(err_socks.kind, UpstreamErrorKind::BadRequest);
        assert_eq!(err_socks.delivery, RequestDelivery::NotSubmitted);
    }

    #[tokio::test]
    async fn exchange_sends_official_01780_form_body_and_headers_and_extracts_claims() {
        #[derive(Default)]
        struct Captured {
            method: String,
            path: String,
            headers: Vec<(String, String)>,
            body: String,
        }
        let captured = Arc::new(Mutex::new(Captured::default()));
        let captured_srv = Arc::clone(&captured);

        let id_token = make_jwt(serde_json::json!({
            "https://api.openai.com/profile": { "email": "bob@example.com" },
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "ws-xyz-999",
                "chatgpt_user_id": "user-bob-1",
                "chatgpt_plan_type": "team"
            }
        }));
        let access_token = make_jwt(serde_json::json!({ "exp": 1_850_000_000_i64 }));
        let resp_json = serde_json::json!({
            "access_token": access_token,
            "refresh_token": "rt_fresh_secret_123",
            "id_token": id_token,
            "token_type": "Bearer",
            "expires_in": 3600
        })
        .to_string();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                let cap = Arc::clone(&captured_srv);
                let body_out = resp_json.clone();
                async move {
                    let method = req.method().to_string();
                    let path = req.uri().path().to_string();
                    let headers: Vec<(String, String)> = req
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
                        .collect();
                    let bytes = req.into_body().collect().await.unwrap().to_bytes();
                    {
                        let mut guard = cap.lock().unwrap();
                        guard.method = method;
                        guard.path = path;
                        guard.headers = headers;
                        guard.body = String::from_utf8_lossy(&bytes).into_owned();
                    }
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "application/json")
                            .header("connection", "close")
                            .body(Full::new(Bytes::from(body_out)))
                            .unwrap(),
                    )
                }
            });
            let _ = http1::Builder::new().serve_connection(io, svc).await;
        });

        let mut cfg = CodexConfig::default();
        cfg.auth_base_url = format!("http://{addr}");
        let state_json = serde_json::json!({
            "redirect_uri": DEFAULT_REDIRECT_URI,
            "account_id": "codex-bob",
            "allow_direct": true,
            "codex_identity": {
                "codex_os_type": "Mac OS",
                "codex_os_version": "15.3.1",
                "codex_arch": "arm64",
                "codex_terminal": "iTerm2"
            }
        })
        .to_string();
        let result = exchange_authorization_code(
            &cfg,
            None,
            None,
            "ac_code_abc",
            "pkce_verifier_xyz",
            &state_json,
        )
        .await
        .unwrap();
        server.await.unwrap();

        let cap = captured.lock().unwrap();
        assert_eq!(cap.method, "POST");
        assert_eq!(cap.path, "/oauth/token");
        let form_pairs: Vec<(String, String)> =
            url::form_urlencoded::parse(cap.body.as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
        assert_eq!(
            form_pairs,
            vec![
                ("grant_type".into(), "authorization_code".into()),
                ("client_id".into(), CODEX_CLIENT_ID.into()),
                ("code".into(), "ac_code_abc".into()),
                ("redirect_uri".into(), DEFAULT_REDIRECT_URI.into()),
                ("code_verifier".into(), "pkce_verifier_xyz".into()),
            ]
        );
        let header_names: Vec<&str> = cap
            .headers
            .iter()
            .filter(|(k, _)| k != "host" && k != "content-length")
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(
            header_names,
            vec![
                "content-type",
                "originator",
                "user-agent",
                "accept",
                "accept-encoding",
            ]
        );
        assert_eq!(
            cap.headers
                .iter()
                .find(|(k, _)| k == "content-type")
                .map(|(_, v)| v.as_str()),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(
            cap.headers
                .iter()
                .find(|(k, _)| k == "originator")
                .map(|(_, v)| v.as_str()),
            Some(DEFAULT_CODEX_ORIGINATOR)
        );
        let ua = cap
            .headers
            .iter()
            .find(|(k, _)| k == "user-agent")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        assert!(
            ua.contains("(Mac OS 15.3.1; arm64) iTerm2"),
            "codex_identity 预设的设备画像必须原样体现在换码 User-Agent 中，实际: {ua}"
        );

        assert_eq!(result["refresh_token"], "rt_fresh_secret_123");
        assert_eq!(result["chatgpt_account_id"], "ws-xyz-999");
        assert_eq!(result["chatgpt_user_id"], "user-bob-1");
        assert_eq!(result["email"], "bob@example.com");
        assert_eq!(result["plan_type"], "team");
        assert_eq!(result["subscription_title"], "Team");
        assert!(result["expires_at"].as_str().is_some());
        assert!(result["last_refresh"].as_str().is_some());
    }

    #[tokio::test]
    async fn exchange_scrubs_code_and_verifier_from_upstream_error_and_respects_guard() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let io = TokioIo::new(stream);
            let svc = service_fn(|_req: Request<hyper::body::Incoming>| async move {
                Ok::<_, hyper::Error>(
                    Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .header("content-type", "application/json")
                        .header("connection", "close")
                        .body(Full::new(Bytes::from(
                            r#"{"error":"invalid_grant","error_description":"bad code secret_code_999 and verifier secret_verif_888"}"#,
                        )))
                        .unwrap(),
                )
            });
            let _ = http1::Builder::new().serve_connection(io, svc).await;
        });

        let mut cfg = CodexConfig::default();
        cfg.auth_base_url = format!("http://{addr}");
        let err = exchange_authorization_code(
            &cfg,
            None,
            None,
            "secret_code_999",
            "secret_verif_888",
            r#"{"allow_direct":true}"#,
        )
        .await
        .unwrap_err();
        server.await.unwrap();

        assert_eq!(err.kind, UpstreamErrorKind::BadRequest);
        assert!(!err.message.contains("secret_code_999"));
        assert!(!err.message.contains("secret_verif_888"));
        assert!(err.message.contains("[REDACTED]"));

        // 协议守卫已熔断时在发包前短路返回 NotSubmitted
        let guard = ProtocolGuard::new("0.178.0", true);
        let _ = guard.inspect_headers(
            401,
            &[("www-authenticate".to_owned(), "DPoP realm=\"api\"".to_owned())],
            RequestDelivery::Submitted,
        );
        let guard_err = exchange_authorization_code(
            &cfg,
            Some(&guard),
            None,
            "code-2",
            "verifier-2",
            r#"{"allow_direct":true}"#,
        )
        .await
        .unwrap_err();
        assert_eq!(guard_err.kind, UpstreamErrorKind::GuardBlocked);
        assert_eq!(guard_err.delivery, RequestDelivery::NotSubmitted);
    }
}
