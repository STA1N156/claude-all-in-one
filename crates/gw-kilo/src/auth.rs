//! Kilo UTS OAuth2（Device Code + ES256 DPoP + 多受众短期 JWT）与 Profile 认证客户端。
//!
//! 严格对齐 2026-12-21 全量 Brotli 解压抓包基线：
//! - `POST uts.kiloapps.io/device_authorization`（无 `DPoP`，固定 15 scope + `client_id=kilo-cli`）
//! - `POST uts.kiloapps.io/token`（必带 ES256 `DPoP`；自动兼容 `400 use_dpop_nonce` + `DPoP-Nonce` 重试一次）
//!   - 首次换码：`grant_type=urn:ietf:params:oauth:grant-type:device_code`，返回 `refresh_token` (`kilo_rt_*`, 30d 不轮换)
//!   - 受众刷新：`grant_type=refresh_token`，不轮换 RT，按 `resource` + `scope` 签发 600s EdDSA `at+jwt`：
//!     - `urn:kilo:service:kilo-gateway` / `kilo-gateway:inference` -> 落库到账号 `access_token` / `expires_at`
//!     - `urn:kilo:service:kilo-api` / `kilo-api:profile.read` -> 仅内存临时使用，绝不覆写 gateway AT！
//! - `POST uts.kiloapps.io/introspect`（带 `DPoP`）
//! - `GET app.kilo.ai/api/profile?client_context=v1`（仅 `Bearer <kilo-api>`，无 `DPoP`）
//! - `POST uts.kiloapps.io/revoke`（无 `DPoP`）

use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use gw_core::account::Account;
use gw_core::error::{
    AccountIssue, RequestDelivery, UpstreamError, UpstreamErrorKind,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::dpop::DpopKey;
use crate::identity::{
    build_profile_client_context_headers, build_profile_headers, build_uts_headers,
    KILO_UTS_CLIENT_ID,
};
use crate::transport::{self, TransportConfig, TransportError};

pub const DEFAULT_UTS_BASE_URL: &str = "https://uts.kiloapps.io";
pub const DEFAULT_PROFILE_URL: &str = "https://app.kilo.ai/api/profile";

pub const RESOURCE_KILO_GATEWAY: &str = "urn:kilo:service:kilo-gateway";
pub const SCOPE_KILO_GATEWAY: &str = "kilo-gateway:inference";

pub const RESOURCE_KILO_API: &str = "urn:kilo:service:kilo-api";
pub const SCOPE_KILO_API: &str = "kilo-api:profile.read";

/// 实测官方 `kilo v7.9.0` `/device_authorization` 精确 15 scope 串。
pub const DEVICE_AUTH_SCOPES: &str = "kilo-api:profile.read kilo-gateway:inference event-service:events.subscribe session-ingest:live.connect session-ingest:sessions.write cloud-agent-next:sessions.read cloud-agent-next:sessions.write cloud-agent-next:sessions.delete kilo-api:cloud-agent.repositories.read kilo-api:auto-routing.read kilo-api:auto-routing.write auto-routing:custom-router.decide auto-routing:custom-router.eval-plan auto-routing:custom-router.eval-case auto-routing:custom-router.eval-result";

/// Refresh Token 名义有效期：30 天（实测 `refresh_token_expires_in: 2591999`）。
pub const REFRESH_TOKEN_LIFETIME_SECS: i64 = 30 * 24 * 3600;

/// 600s Access Token 的确定性抖动提前刷新范围：`60..=150s`（对应第 7.5~9 分钟刷新，消除整池同步节拍）。
pub const MIN_REFRESH_LEAD_SECS: u64 = 60;
pub const MAX_REFRESH_LEAD_SECS: u64 = 150;

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 按 `(salt, account_id, expires_at)` 为每个账号每轮 AT 派生确定性抖动提前刷新量（`60..=150s`）。
pub fn jittered_refresh_lead_secs(salt: &[u8; 16], account: &Account) -> u64 {
    let mut h = Sha256::new();
    h.update(b"gw-kilo:refresh-lead:v1:");
    h.update(salt);
    h.update(b":");
    h.update(account.account_id.as_bytes());
    h.update(b":");
    h.update(account.extra_str("expires_at").unwrap_or("").as_bytes());
    let d = h.finalize();
    let v = u64::from_be_bytes(d[..8].try_into().unwrap());
    let span = MAX_REFRESH_LEAD_SECS - MIN_REFRESH_LEAD_SECS + 1;
    MIN_REFRESH_LEAD_SECS + (v % span)
}

/// Device Authorization 响应（自定义 Debug 脱敏 `device_code` 与 `verification_uri_complete`）。
#[derive(Clone, Serialize, Deserialize)]
pub struct DeviceAuthResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default)]
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    #[serde(default = "default_poll_interval")]
    pub interval: u64,
}

impl std::fmt::Debug for DeviceAuthResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceAuthResponse")
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

fn default_poll_interval() -> u64 {
    5
}

/// `/token` 轮询结果。
#[derive(Debug, Clone)]
pub enum DevicePollOutcome {
    Pending,
    SlowDown { retry_after_secs: Option<u64> },
    Expired,
    Denied,
    Approved(TokenExchangeResponse),
}

#[derive(Clone, Deserialize)]
pub struct TokenExchangeResponse {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: u64,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub refresh_token_expires_in: Option<u64>,
}

impl std::fmt::Debug for TokenExchangeResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenExchangeResponse")
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field("scope", &self.scope)
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("refresh_token_expires_in", &self.refresh_token_expires_in)
            .finish_non_exhaustive()
    }
}

/// `/introspect` 脱敏结果。
#[derive(Debug, Clone, Deserialize)]
pub struct IntrospectResponse {
    pub active: bool,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub sub: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub iat: Option<i64>,
    #[serde(default)]
    pub exp: Option<i64>,
    #[serde(default)]
    pub sid: Option<String>,
}

/// `GET app.kilo.ai/api/profile?client_context=v1` 脱敏结构。
#[derive(Debug, Clone, Deserialize)]
pub struct ProfileResponse {
    #[serde(default)]
    pub user: Option<ProfileUser>,
    #[serde(default, rename = "hasPersonalAccount")]
    pub has_personal_account: Option<bool>,
    #[serde(default, rename = "clientContext")]
    pub client_context: Option<ProfileClientContext>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProfileUser {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProfileClientContext {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub organizations: Vec<Value>,
    #[serde(default, rename = "lockedOrganizationId")]
    pub locked_organization_id: Option<String>,
}

impl ProfileResponse {
    /// 解析应写入 `extra.organization_id` 的组织 ID（对齐官方 `kg_api_profile.ts:64-69`）：
    /// 1. `lockedOrganizationId` 优先；
    /// 2. 无锁定组织但 `existing_org` 仍在 `clientContext.organizations` 中时予以保留（防 reauth 误清手工绑定的非锁定组织）；
    /// 3. 纯组织号（`hasPersonalAccount == false`）回退取 `organizations` 首个有效组织 ID；
    /// 4. 其余个人号返回 `None`。
    pub fn resolve_organization_id(&self, existing_org: Option<&str>) -> Option<String> {
        let cc = self.client_context.as_ref()?;
        if let Some(locked) = cc
            .locked_organization_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(locked.to_owned());
        }
        let org_ids: Vec<&str> = cc
            .organizations
            .iter()
            .filter_map(|item| {
                item.get("id")
                    .or_else(|| item.get("organizationId"))
                    .or_else(|| item.get("organization_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .collect();
        if let Some(existing) = existing_org.map(str::trim).filter(|s| !s.is_empty()) {
            if org_ids.contains(&existing) {
                return Some(existing.to_owned());
            }
        }
        if self.has_personal_account == Some(false) {
            if let Some(first) = org_ids.first() {
                return Some((*first).to_owned());
            }
        }
        None
    }
}

/// 解析后的 EdDSA `at+jwt` 脱敏声明（仅用于受众/作用域校验与 `cnf` 协议漂移侦测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAccessJwt {
    pub typ: Option<String>,
    pub alg: Option<String>,
    pub iss: Option<String>,
    pub aud: Option<String>,
    pub scope: Option<String>,
    pub sub: Option<String>,
    pub exp: Option<i64>,
    pub has_cnf: bool,
}

/// 解码 JWT Header/Payload（不验签，仅做结构与契约核验；绝不记录原始 token）。
pub fn inspect_access_jwt(token: &str) -> Result<ParsedAccessJwt, String> {
    let mut parts = token.trim().split('.');
    let hdr_b64 = parts.next().ok_or("JWT 缺少 header")?;
    let pld_b64 = parts.next().ok_or("JWT 缺少 payload")?;
    let sig_b64 = parts.next().ok_or("JWT 缺少 signature")?;
    if parts.next().is_some() || sig_b64.is_empty() {
        return Err("JWT 分段数非法".to_owned());
    }
    let hdr_bytes = URL_SAFE_NO_PAD
        .decode(hdr_b64)
        .map_err(|_| "JWT header base64url 解码失败".to_owned())?;
    let pld_bytes = URL_SAFE_NO_PAD
        .decode(pld_b64)
        .map_err(|_| "JWT payload base64url 解码失败".to_owned())?;
    let hdr: Value =
        serde_json::from_slice(&hdr_bytes).map_err(|_| "JWT header 非合法 JSON".to_owned())?;
    let pld: Value =
        serde_json::from_slice(&pld_bytes).map_err(|_| "JWT payload 非合法 JSON".to_owned())?;
    let aud = match pld.get("aud") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(arr)) => arr.first().and_then(Value::as_str).map(ToOwned::to_owned),
        _ => None,
    };
    Ok(ParsedAccessJwt {
        typ: hdr.get("typ").and_then(Value::as_str).map(ToOwned::to_owned),
        alg: hdr.get("alg").and_then(Value::as_str).map(ToOwned::to_owned),
        iss: pld.get("iss").and_then(Value::as_str).map(ToOwned::to_owned),
        aud,
        scope: pld
            .get("scope")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        sub: pld.get("sub").and_then(Value::as_str).map(ToOwned::to_owned),
        exp: pld.get("exp").and_then(Value::as_i64),
        has_cnf: pld.get("cnf").is_some_and(|v| !v.is_null()),
    })
}

/// 将 unix 秒格式化为 RFC3339 UTC 字符串（与 `gw-core` / `gw-google-plan` 一致）。
pub fn format_rfc3339_utc(unix_secs: i64) -> String {
    // 简易无外部依赖 Howard Hinnant civil_from_days 算法，零时区误差
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// 编码 `application/x-www-form-urlencoded` 表单（保持官方精确字段顺序）。
fn encode_form(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish().into_bytes()
}

/// 发起 Device Authorization (`POST {uts_base}/device_authorization`，无 DPoP)。
pub async fn start_device_authorization(
    uts_base: &str,
    config: &TransportConfig,
) -> Result<DeviceAuthResponse, UpstreamError> {
    let url = format!("{}/device_authorization", uts_base.trim_end_matches('/'));
    let headers = build_uts_headers(None);
    let body = encode_form(&[
        ("scope", DEVICE_AUTH_SCOPES),
        ("client_id", KILO_UTS_CLIENT_ID),
    ]);
    let resp = transport::post(&url, headers, body, config)
        .await
        .map_err(map_auth_transport_error)?;
    let status = resp.status;
    let bytes = resp.into_bytes().await.map_err(map_auth_transport_error)?;
    if status != 200 {
        return Err(UpstreamError::new(
            if status >= 500 {
                UpstreamErrorKind::ServerError
            } else {
                UpstreamErrorKind::Other
            },
            format!("Kilo device_authorization 失败: status={status}"),
        )
        .with_status(status)
        .with_delivery(RequestDelivery::NotSubmitted));
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("解析 Kilo device_authorization 响应失败: {e}"),
        )
        .with_delivery(RequestDelivery::NotSubmitted)
    })
}

/// 轮询 Device Code (`POST {uts_base}/token`，带 ES256 DPoP；自动兼容 `use_dpop_nonce` 重试一次)。
pub async fn poll_device_token(
    uts_base: &str,
    device_code: &str,
    dpop_key: &DpopKey,
    config: &TransportConfig,
) -> Result<DevicePollOutcome, UpstreamError> {
    let url = format!("{}/token", uts_base.trim_end_matches('/'));
    let body = encode_form(&[
        (
            "grant_type",
            "urn:ietf:params:oauth:grant-type:device_code",
        ),
        ("device_code", device_code.trim()),
        ("scope", SCOPE_KILO_API),
        ("resource", RESOURCE_KILO_API),
        ("client_id", KILO_UTS_CLIENT_ID),
    ]);
    let (status, hdrs, bytes) = post_uts_with_dpop_retry(&url, body, dpop_key, config).await?;
    if status == 200 {
        let parsed: TokenExchangeResponse = serde_json::from_slice(&bytes).map_err(|e| {
            UpstreamError::new(
                UpstreamErrorKind::ServerError,
                format!("解析 Kilo device_code /token 响应失败: {e}"),
            )
        })?;
        return Ok(DevicePollOutcome::Approved(parsed));
    }
    let oauth_err = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(ToOwned::to_owned))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let retry_after_secs = crate::provider::parse_retry_after_header(&hdrs).map(|d| d.as_secs().max(1));
    match oauth_err.as_str() {
        "authorization_pending" => Ok(DevicePollOutcome::Pending),
        "temporarily_unavailable" if status == 503 => Ok(DevicePollOutcome::Pending),
        "slow_down" => Ok(DevicePollOutcome::SlowDown { retry_after_secs }),
        "expired_token" => Ok(DevicePollOutcome::Expired),
        "access_denied" => Ok(DevicePollOutcome::Denied),
        _ if status == 429 => Ok(DevicePollOutcome::SlowDown { retry_after_secs }),
        _ if status == 503 => Ok(DevicePollOutcome::Pending),
        other => Err(UpstreamError::new(
            UpstreamErrorKind::Other,
            format!("Kilo device_code 轮询异常: status={status} error={other}"),
        )
        .with_status(status)
        .with_delivery(RequestDelivery::NotSubmitted)),
    }
}

/// 按指定受众 (`resource` + `scope`) 刷新 600s Access Token（含 OAuth 契约核验与 DPoP nonce 自动重试）。
pub async fn exchange_refresh_token_for_audience(
    uts_base: &str,
    refresh_token: &str,
    dpop_key: &DpopKey,
    resource: &str,
    scope: &str,
    expected_aud: &str,
    config: &TransportConfig,
) -> Result<(TokenExchangeResponse, ParsedAccessJwt), AuthExchangeError> {
    let url = format!("{}/token", uts_base.trim_end_matches('/'));
    let body = encode_form(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token.trim()),
        ("scope", scope),
        ("resource", resource),
        ("client_id", KILO_UTS_CLIENT_ID),
    ]);
    let (status, hdrs, bytes) = post_uts_with_dpop_retry(&url, body, dpop_key, config)
        .await
        .map_err(AuthExchangeError::Upstream)?;

    if status != 200 {
        return Err(classify_token_error(status, &hdrs, &bytes, refresh_token));
    }

    let parsed: TokenExchangeResponse = serde_json::from_slice(&bytes).map_err(|e| {
        AuthExchangeError::Upstream(
            UpstreamError::new(
                UpstreamErrorKind::ServerError,
                format!("解析 Kilo /token 响应失败: {e}"),
            )
            .with_delivery(RequestDelivery::NotSubmitted),
        )
    })?;

    if !parsed.token_type.eq_ignore_ascii_case("Bearer") {
        return Err(AuthExchangeError::ContractDrift {
            code: "oauth_token_type_drift".to_owned(),
            field: parsed.token_type.clone(),
        });
    }
    let jwt = inspect_access_jwt(&parsed.access_token).map_err(|reason| {
        AuthExchangeError::ContractDrift {
            code: "oauth_access_jwt_malformed".to_owned(),
            field: reason,
        }
    })?;
    // 关键契约守卫：若上游某天为下游 AT 引入 `cnf` (DPoP-bound AT)，
    // 现行无 DPoP 的 Bearer 请求会立刻暴露协议偏差 -> 必须触发 fail-closed 协议守卫！
    if jwt.has_cnf {
        return Err(AuthExchangeError::ContractDrift {
            code: "oauth_at_cnf_dpop_bound".to_owned(),
            field: "cnf".to_owned(),
        });
    }
    if jwt.aud.as_deref() != Some(expected_aud) {
        return Err(AuthExchangeError::ContractDrift {
            code: "oauth_at_audience_mismatch".to_owned(),
            field: jwt.aud.clone().unwrap_or_else(|| "missing".to_owned()),
        });
    }
    if let Some(ref jwt_scope) = jwt.scope {
        if !jwt_scope.split_whitespace().any(|s| s == scope) {
            return Err(AuthExchangeError::ContractDrift {
                code: "oauth_at_scope_mismatch".to_owned(),
                field: jwt_scope.clone(),
            });
        }
    }
    let now = now_unix();
    if let Some(exp) = jwt.exp {
        if exp <= now {
            return Err(AuthExchangeError::Upstream(
                UpstreamError::new(
                    UpstreamErrorKind::ServerError,
                    format!(
                        "Kilo UTS 签发的 access_token 已过期 (exp={exp} <= now={now})，请检查宿主机时钟同步"
                    ),
                )
                .with_delivery(RequestDelivery::NotSubmitted),
            ));
        }
    }
    Ok((parsed, jwt))
}

#[derive(Debug)]
pub enum AuthExchangeError {
    Upstream(UpstreamError),
    /// 命中 OAuth 协议破坏性漂移（如 `token_type != Bearer`、AT 突然带 `cnf` 声明、`invalid_client`/`unsupported_grant_type`）。
    ContractDrift { code: String, field: String },
}

fn classify_token_error(
    status: u16,
    headers: &[(String, String)],
    bytes: &[u8],
    _refresh_token: &str,
) -> AuthExchangeError {
    let oauth_err = serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(ToOwned::to_owned))
        .unwrap_or_default()
        .to_ascii_lowercase();

    let www_auth = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("www-authenticate"))
        .map(|(_, v)| v.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(", ");

    if matches!(
        oauth_err.as_str(),
        "invalid_client" | "unsupported_grant_type" | "invalid_target"
    ) {
        return AuthExchangeError::ContractDrift {
            code: format!("oauth_{oauth_err}"),
            field: "token_endpoint".to_owned(),
        };
    }

    // `invalid_scope` 可能是单号 RT 缺权限导致，归类单号凭据问题而非直接锁全池（C3 审计修复）
    if status == 400
        && matches!(
            oauth_err.as_str(),
            "invalid_grant" | "invalid_token" | "invalid_scope"
        )
        || status == 401
    {
        let mut err = UpstreamError::new(
            UpstreamErrorKind::TokenInvalid,
            format!(
                "Kilo UTS 刷新令牌被拒绝: status={status} error={}",
                if oauth_err.is_empty() { "unknown" } else { &oauth_err }
            ),
        )
        .with_status(status)
        .with_delivery(RequestDelivery::NotSubmitted)
        .as_non_refreshable();
        if oauth_err == "invalid_grant" {
            err = err.with_account_issue(AccountIssue::CredentialInvalid);
        }
        return AuthExchangeError::Upstream(err);
    }

    if oauth_err == "invalid_dpop_proof" {
        return AuthExchangeError::Upstream(
            UpstreamError::new(
                UpstreamErrorKind::TokenInvalid,
                format!(
                    "Kilo UTS 拒绝 DPoP 证明 (status={status} error=invalid_dpop_proof，请检查账号 dpop_key 绑定与宿主机时钟)"
                ),
            )
            .with_status(status)
            .with_delivery(RequestDelivery::NotSubmitted)
            .as_non_refreshable(),
        );
    }

    if status == 403 && www_auth.contains("dpop") {
        return AuthExchangeError::ContractDrift {
            code: "oauth_dpop_contract_rejected".to_owned(),
            field: "www-authenticate".to_owned(),
        };
    }

    if status == 429 {
        let mut err = UpstreamError::new(
            UpstreamErrorKind::RateLimited,
            "Kilo UTS /token 限流 (429)",
        )
        .with_status(429)
        .with_delivery(RequestDelivery::NotSubmitted);
        err.quota_retry_after = crate::provider::parse_retry_after_header(headers);
        return AuthExchangeError::Upstream(err);
    }

    AuthExchangeError::Upstream(
        UpstreamError::new(
            if status >= 500 {
                UpstreamErrorKind::ServerError
            } else {
                UpstreamErrorKind::Other
            },
            format!("Kilo UTS /token 返回异常状态: status={status} error={oauth_err}"),
        )
        .with_status(status)
        .with_delivery(RequestDelivery::NotSubmitted),
    )
}

/// 刷新单个 Kilo 账号的 `kilo-gateway` 访问令牌，并返回更新后的 `Account`（不改写 `refresh_token`，不覆写其他字段）。
pub async fn refresh_gateway_account(
    uts_base: &str,
    account: &Account,
    config: &TransportConfig,
) -> Result<Account, AuthExchangeError> {
    let rt = account
        .extra_str("refresh_token")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AuthExchangeError::Upstream(
                UpstreamError::new(UpstreamErrorKind::TokenInvalid, "Kilo 账号缺少 refresh_token")
                    .with_delivery(RequestDelivery::NotSubmitted)
                    .as_non_refreshable(),
            )
        })?;
    let dpop_b64 = account
        .extra_str("dpop_key")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AuthExchangeError::Upstream(
                UpstreamError::new(UpstreamErrorKind::TokenInvalid, "Kilo 账号缺少 dpop_key")
                    .with_delivery(RequestDelivery::NotSubmitted)
                    .as_non_refreshable(),
            )
        })?;
    let dpop_key = DpopKey::from_pkcs8_b64(dpop_b64).map_err(|e| {
        AuthExchangeError::Upstream(
            UpstreamError::new(
                UpstreamErrorKind::TokenInvalid,
                format!("Kilo dpop_key 无效: {e}"),
            )
            .with_delivery(RequestDelivery::NotSubmitted)
            .as_non_refreshable(),
        )
    })?;

    let (resp, jwt) = exchange_refresh_token_for_audience(
        uts_base,
        rt,
        &dpop_key,
        RESOURCE_KILO_GATEWAY,
        SCOPE_KILO_GATEWAY,
        "kilo-gateway",
        config,
    )
    .await?;

    let now = now_unix();
    let ttl = i64::try_from(resp.expires_in).unwrap_or(600).clamp(60, 86_400);
    // 对齐官方 `acct_uts.ts:679`：`min(claims.exp, requestedAt + expires_in)`，防止时钟偏斜延后刷新导致 401
    let exp_unix = jwt
        .exp
        .map(|e| e.min(now.saturating_add(ttl)))
        .unwrap_or_else(|| now.saturating_add(ttl));
    let mut updated = account.clone();
    updated
        .extra
        .insert("access_token".to_owned(), Value::String(resp.access_token));
    updated.extra.insert(
        "expires_at".to_owned(),
        Value::String(format_rfc3339_utc(exp_unix)),
    );
    if let Some(new_rt) = resp.refresh_token.filter(|s| !s.trim().is_empty()) {
        updated
            .extra
            .insert("refresh_token".to_owned(), Value::String(new_rt));
    }
    if let Some(sub) = jwt.sub.filter(|s| !s.trim().is_empty()) {
        updated
            .extra
            .entry("kilo_sub".to_owned())
            .or_insert_with(|| Value::String(sub));
    }
    Ok(updated)
}

/// 验活刷新令牌：`POST {uts_base}/introspect`（带 ES256 DPoP）。
pub async fn introspect_refresh_token(
    uts_base: &str,
    refresh_token: &str,
    dpop_key: &DpopKey,
    config: &TransportConfig,
) -> Result<IntrospectResponse, UpstreamError> {
    let url = format!("{}/introspect", uts_base.trim_end_matches('/'));
    let body = encode_form(&[
        ("token", refresh_token.trim()),
        ("client_id", KILO_UTS_CLIENT_ID),
    ]);
    let (status, _hdrs, bytes) = post_uts_with_dpop_retry(&url, body, dpop_key, config).await?;
    if status != 200 {
        return Err(UpstreamError::new(
            if status >= 500 {
                UpstreamErrorKind::ServerError
            } else {
                UpstreamErrorKind::Other
            },
            format!("Kilo UTS /introspect 失败: status={status}"),
        )
        .with_status(status)
        .with_delivery(RequestDelivery::NotSubmitted));
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("解析 Kilo /introspect 响应失败: {e}"),
        )
        .with_delivery(RequestDelivery::NotSubmitted)
    })
}

/// 对齐官方登录后首跳：调用无 query 的 `GET app.kilo.ai/api/profile`（`Accept: */*`）。
pub async fn fetch_profile_basic(
    profile_url: &str,
    kilo_api_access_token: &str,
    config: &TransportConfig,
) -> Result<ProfileResponse, UpstreamError> {
    let base_url = profile_url.split('?').next().unwrap_or(profile_url);
    let headers = build_profile_headers(kilo_api_access_token);
    let resp = transport::get(base_url, headers, config)
        .await
        .map_err(map_auth_transport_error)?;
    let status = resp.status;
    let bytes = resp.into_bytes().await.map_err(map_auth_transport_error)?;
    if status != 200 {
        return Err(UpstreamError::new(
            if status == 401 {
                UpstreamErrorKind::TokenInvalid
            } else if status >= 500 {
                UpstreamErrorKind::ServerError
            } else {
                UpstreamErrorKind::Other
            },
            format!("Kilo /api/profile 失败: status={status}"),
        )
        .with_status(status)
        .with_delivery(RequestDelivery::NotSubmitted));
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("解析 Kilo /api/profile 响应失败: {e}"),
        )
        .with_delivery(RequestDelivery::NotSubmitted)
    })
}

/// 获取个人/组织 Profile（带 `?client_context=v1`，仅需一次性按需签发的 `kilo-api` AT，不落库覆盖 gateway AT）。
pub async fn fetch_profile(
    profile_url: &str,
    kilo_api_access_token: &str,
    config: &TransportConfig,
) -> Result<ProfileResponse, UpstreamError> {
    let url = if profile_url.contains('?') {
        profile_url.to_owned()
    } else {
        format!("{profile_url}?client_context=v1")
    };
    let has_client_context = url.split_once('?').is_some_and(|(_, q)| {
        q.split('#')
            .next()
            .unwrap_or("")
            .split('&')
            .any(|p| p.starts_with("client_context="))
    });
    let headers = if has_client_context {
        build_profile_client_context_headers(kilo_api_access_token)
    } else {
        build_profile_headers(kilo_api_access_token)
    };
    let resp = transport::get(&url, headers, config)
        .await
        .map_err(map_auth_transport_error)?;
    let status = resp.status;
    let bytes = resp.into_bytes().await.map_err(map_auth_transport_error)?;
    if status != 200 {
        return Err(UpstreamError::new(
            if status == 401 {
                UpstreamErrorKind::TokenInvalid
            } else if status >= 500 {
                UpstreamErrorKind::ServerError
            } else {
                UpstreamErrorKind::Other
            },
            format!("Kilo /api/profile 失败: status={status}"),
        )
        .with_status(status)
        .with_delivery(RequestDelivery::NotSubmitted));
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("解析 Kilo /api/profile 响应失败: {e}"),
        )
        .with_delivery(RequestDelivery::NotSubmitted)
    })
}

/// 注销刷新令牌：`POST {uts_base}/revoke`（实测不带 DPoP）。
pub async fn revoke_refresh_token(
    uts_base: &str,
    refresh_token: &str,
    config: &TransportConfig,
) -> Result<(), UpstreamError> {
    let url = format!("{}/revoke", uts_base.trim_end_matches('/'));
    let headers = build_uts_headers(None);
    let body = encode_form(&[
        ("token", refresh_token.trim()),
        ("token_type_hint", "refresh_token"),
        ("client_id", KILO_UTS_CLIENT_ID),
    ]);
    let resp = transport::post(&url, headers, body, config)
        .await
        .map_err(map_auth_transport_error)?;
    let status = resp.status;
    let _ = resp.into_bytes().await;
    if status == 200 || status == 204 {
        Ok(())
    } else {
        Err(UpstreamError::new(
            if status >= 500 {
                UpstreamErrorKind::ServerError
            } else {
                UpstreamErrorKind::Other
            },
            format!("Kilo UTS /revoke 失败: status={status}"),
        )
        .with_status(status)
        .with_delivery(RequestDelivery::NotSubmitted))
    }
}

/// 向 UTS 发送带 ES256 DPoP 的幂等 POST 请求：
/// 1. 若复用池化连接在返回响应头前遇到瞬断，用全新 `jti` 重签 DPoP 并在新连接重试一次；
/// 2. 若收到 RFC 9449 `400` 或 `401` `use_dpop_nonce` 且响应带 `DPoP-Nonce`，自动用该 nonce 重试一次。
async fn post_uts_with_dpop_retry(
    url: &str,
    body: Vec<u8>,
    dpop_key: &DpopKey,
    config: &TransportConfig,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>), UpstreamError> {
    let mut nonce: Option<String> = None;
    let mut nonce_retried = false;
    let mut stale_retried = false;
    loop {
        let jti = DpopKey::random_jti();
        let proof = dpop_key
            .sign_proof("POST", url, &jti, now_unix(), nonce.as_deref())
            .map_err(|e| {
                UpstreamError::new(
                    UpstreamErrorKind::Other,
                    format!("签发 Kilo DPoP 证明失败: {e}"),
                )
                .with_delivery(RequestDelivery::NotSubmitted)
            })?;
        let headers = build_uts_headers(Some(&proof));
        let resp = match transport::post(url, headers, body.clone(), config).await {
            Ok(r) => r,
            Err(err) if !stale_retried && err.is_stale_keepalive_retryable() => {
                stale_retried = true;
                continue;
            }
            Err(err) => return Err(map_auth_transport_error(err)),
        };
        let status = resp.status;
        let resp_headers = resp.headers.clone();
        let bytes = resp.into_bytes().await.map_err(map_auth_transport_error)?;

        if !nonce_retried && matches!(status, 400 | 401) {
            let err_code = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(ToOwned::to_owned));
            let www_auth_has_nonce_err = resp_headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("www-authenticate"))
                .any(|(_, v)| v.to_ascii_lowercase().contains("use_dpop_nonce"));
            let next_nonce = resp_headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("dpop-nonce"))
                .map(|(_, v)| v.trim().to_owned())
                .filter(|v| !v.is_empty());
            if err_code.as_deref() == Some("use_dpop_nonce") || www_auth_has_nonce_err {
                if let Some(n) = next_nonce {
                    nonce = Some(n);
                    nonce_retried = true;
                    continue;
                }
            }
        }
        return Ok((status, resp_headers, bytes));
    }
}

fn map_auth_transport_error(err: TransportError) -> UpstreamError {
    UpstreamError::network(format!("Kilo UTS 通信失败: {err}"))
        .with_delivery(RequestDelivery::NotSubmitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn make_fake_jwt(hdr: Value, pld: Value) -> String {
        let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&hdr).unwrap());
        let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&pld).unwrap());
        let s = URL_SAFE_NO_PAD.encode(b"sig-placeholder");
        format!("{h}.{p}.{s}")
    }

    #[test]
    fn inspect_access_jwt_detects_audience_and_cnf_drift() {
        let normal = make_fake_jwt(
            serde_json::json!({"alg": "EdDSA", "kid": "k1", "typ": "at+jwt"}),
            serde_json::json!({"aud": "kilo-gateway", "sub": "u1", "exp": 1_800_000_000}),
        );
        let parsed = inspect_access_jwt(&normal).unwrap();
        assert_eq!(parsed.aud.as_deref(), Some("kilo-gateway"));
        assert!(!parsed.has_cnf);

        let with_cnf = make_fake_jwt(
            serde_json::json!({"alg": "EdDSA", "kid": "k1", "typ": "at+jwt"}),
            serde_json::json!({"aud": "kilo-gateway", "cnf": {"jkt": "abc"}, "exp": 1_800_000_000}),
        );
        assert!(inspect_access_jwt(&with_cnf).unwrap().has_cnf);
    }

    #[test]
    fn format_rfc3339_utc_matches_known_epoch_timestamps() {
        assert_eq!(format_rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_rfc3339_utc(1_797_854_335), "2026-12-21T11:58:55Z");
    }

    #[tokio::test]
    async fn token_exchange_retries_once_on_use_dpop_nonce() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let jwt = make_fake_jwt(
            serde_json::json!({"alg": "EdDSA", "kid": "k1", "typ": "at+jwt"}),
            serde_json::json!({"aud": "kilo-gateway", "sub": "u-test", "exp": 1_900_000_000}),
        );
        let jwt_clone = jwt.clone();

        let server = tokio::spawn(async move {
            // Attempt 1 -> 400 use_dpop_nonce + DPoP-Nonce header
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut b1 = vec![0u8; 4096];
            let n1 = s1.read(&mut b1).await.unwrap();
            let req1 = String::from_utf8_lossy(&b1[..n1]);
            assert!(req1.contains("DPoP: "));
            let err_body = r#"{"error":"use_dpop_nonce"}"#;
            let r1 = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nDPoP-Nonce: server-nonce-xyz\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                err_body.len(),
                err_body
            );
            s1.write_all(r1.as_bytes()).await.unwrap();

            // Attempt 2 -> verify DPoP payload contains nonce="server-nonce-xyz" -> 200 OK
            let (mut s2, _) = listener.accept().await.unwrap();
            let mut b2 = vec![0u8; 4096];
            let n2 = s2.read(&mut b2).await.unwrap();
            let req2 = String::from_utf8_lossy(&b2[..n2]);
            let dpop_line = req2
                .lines()
                .find(|l| l.starts_with("DPoP: "))
                .expect("DPoP header");
            let dpop_jwt = dpop_line.strip_prefix("DPoP: ").unwrap().trim();
            let pld_part = dpop_jwt.split('.').nth(1).unwrap();
            let pld: Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(pld_part).unwrap()).unwrap();
            assert_eq!(pld["nonce"], "server-nonce-xyz");

            let ok_body = serde_json::json!({
                "access_token": jwt_clone,
                "token_type": "Bearer",
                "expires_in": 600,
                "scope": "kilo-gateway:inference"
            })
            .to_string();
            let r2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                ok_body.len(),
                ok_body
            );
            s2.write_all(r2.as_bytes()).await.unwrap();
        });

        let (_b64, key) = DpopKey::generate().unwrap();
        let cfg = TransportConfig::default();
        let (tok, parsed) = exchange_refresh_token_for_audience(
            &format!("http://127.0.0.1:{port}"),
            "kilo_rt_dummy_token",
            &key,
            RESOURCE_KILO_GATEWAY,
            SCOPE_KILO_GATEWAY,
            "kilo-gateway",
            &cfg,
        )
        .await
        .expect("should succeed after use_dpop_nonce retry");

        assert_eq!(tok.access_token, jwt);
        assert_eq!(parsed.aud.as_deref(), Some("kilo-gateway"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn token_exchange_retries_once_on_401_www_authenticate_use_dpop_nonce() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let jwt = make_fake_jwt(
            serde_json::json!({"alg": "EdDSA", "kid": "k1", "typ": "at+jwt"}),
            serde_json::json!({"aud": "kilo-gateway", "sub": "u-test", "scope": "kilo-gateway:inference", "exp": 1_900_000_000}),
        );
        let jwt_clone = jwt.clone();

        let server = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut b1 = vec![0u8; 4096];
            let _ = s1.read(&mut b1).await.unwrap();
            let r1 = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: DPoP error=\"use_dpop_nonce\"\r\nDPoP-Nonce: nonce-from-401\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            s1.write_all(r1.as_bytes()).await.unwrap();

            let (mut s2, _) = listener.accept().await.unwrap();
            let mut b2 = vec![0u8; 4096];
            let n2 = s2.read(&mut b2).await.unwrap();
            let req2 = String::from_utf8_lossy(&b2[..n2]);
            let dpop_line = req2.lines().find(|l| l.starts_with("DPoP: ")).unwrap();
            let dpop_jwt = dpop_line.strip_prefix("DPoP: ").unwrap().trim();
            let pld_part = dpop_jwt.split('.').nth(1).unwrap();
            let pld: Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(pld_part).unwrap()).unwrap();
            assert_eq!(pld["nonce"], "nonce-from-401");

            let ok_body = serde_json::json!({
                "access_token": jwt_clone,
                "token_type": "Bearer",
                "expires_in": 600,
                "scope": "kilo-gateway:inference"
            })
            .to_string();
            let r2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                ok_body.len(),
                ok_body
            );
            s2.write_all(r2.as_bytes()).await.unwrap();
        });

        let (_b64, key) = DpopKey::generate().unwrap();
        let cfg = TransportConfig::default();
        let (tok, _) = exchange_refresh_token_for_audience(
            &format!("http://127.0.0.1:{port}"),
            "kilo_rt_dummy_token",
            &key,
            RESOURCE_KILO_GATEWAY,
            SCOPE_KILO_GATEWAY,
            "kilo-gateway",
            &cfg,
        )
        .await
        .expect("401 WWW-Authenticate use_dpop_nonce 必须自动重试成功而非误杀账号");
        assert_eq!(tok.access_token, jwt);
        server.await.unwrap();
    }

    #[test]
    fn profile_org_resolution_supports_org_only_and_preserves_manual_org_on_reauth() {
        let org_only: ProfileResponse = serde_json::from_value(serde_json::json!({
            "hasPersonalAccount": false,
            "clientContext": {
                "organizations": [{"id": "org-alpha"}, {"id": "org-beta"}],
                "lockedOrganizationId": null
            }
        }))
        .unwrap();
        assert_eq!(org_only.resolve_organization_id(None).as_deref(), Some("org-alpha"));
        assert_eq!(org_only.resolve_organization_id(Some("org-beta")).as_deref(), Some("org-beta"));

        let personal_with_orgs: ProfileResponse = serde_json::from_value(serde_json::json!({
            "hasPersonalAccount": true,
            "clientContext": {
                "organizations": [{"id": "org-team"}],
                "lockedOrganizationId": null
            }
        }))
        .unwrap();
        assert_eq!(personal_with_orgs.resolve_organization_id(None), None);
        assert_eq!(
            personal_with_orgs.resolve_organization_id(Some("org-team")).as_deref(),
            Some("org-team"),
            "reauth 必须保留仍在组织列表中的手动绑定组织"
        );
        assert_eq!(
            personal_with_orgs.resolve_organization_id(Some("org-removed")),
            None,
            "已离开的组织在 reauth 后应清除"
        );
    }
}
