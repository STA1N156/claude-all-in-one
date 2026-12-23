// 来源：openai/codex login/src/auth/manager.rs、login/src/oauth/client.rs，已对齐 0.177.3。
// 已修改：刷新请求按账号代理调用 gw-codex HTTP 传输，凭据只通过 Account 增量回写。

use std::collections::BTreeMap;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use gw_core::account::Account;
use gw_core::error::{UpstreamError, UpstreamErrorKind};
use serde_json::{Map, Value};

use crate::config::CodexConfig;
use crate::identity::CodexIdentity;
use crate::transport::http;

pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RefreshReason {
    ProactiveExpiry,
    Scheduled,
    UnauthorizedRecovery,
    Forced,
}

impl RefreshReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProactiveExpiry => "proactive_expiry",
            Self::Scheduled => "scheduled",
            Self::UnauthorizedRecovery => "unauthorized_recovery",
            Self::Forced => "forced",
        }
    }
}

pub async fn refresh_account(
    account: &Account,
    config: &CodexConfig,
    reason: RefreshReason,
) -> Result<Account, UpstreamError> {
    refresh_account_with_guard(account, config, reason, None).await
}

pub async fn refresh_account_with_guard(
    account: &Account,
    config: &CodexConfig,
    reason: RefreshReason,
    guard: Option<&crate::guard::ProtocolGuard>,
) -> Result<Account, UpstreamError> {
    refresh_account_with_identity_and_guard(account, config, reason, None, guard).await
}

pub async fn refresh_account_with_identity_and_guard(
    account: &Account,
    config: &CodexConfig,
    reason: RefreshReason,
    identity_override: Option<&CodexIdentity>,
    guard: Option<&crate::guard::ProtocolGuard>,
) -> Result<Account, UpstreamError> {
    let started_at = std::time::Instant::now();
    tracing::info!(account = %account.account_id, reason = reason.as_str(), "codex 开始刷新令牌");
    let result =
        refresh_account_inner(account, config, reason, identity_override, guard).await;
    match &result {
        Ok(_) => tracing::info!(
            account = %account.account_id,
            reason = reason.as_str(),
            duration_ms = started_at.elapsed().as_millis() as u64,
            "codex 刷新令牌成功"
        ),
        Err(error) => tracing::warn!(
            account = %account.account_id,
            reason = reason.as_str(),
            kind = ?error.kind,
            duration_ms = started_at.elapsed().as_millis() as u64,
            "codex 刷新令牌失败"
        ),
    }
    result
}

async fn refresh_account_inner(
    account: &Account,
    config: &CodexConfig,
    reason: RefreshReason,
    identity_override: Option<&CodexIdentity>,
    guard: Option<&crate::guard::ProtocolGuard>,
) -> Result<Account, UpstreamError> {
    if let Some(g) = guard {
        g.check_account_before_send(&account.account_id)?;
    }
    let refresh_token = account
        .extra_str("refresh_token")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(UpstreamErrorKind::TokenInvalid, "codex 缺少 refresh_token")
        })?;
    let mut transport = config.transport_for_account(account)?;
    // 对齐官方 `login/src/auth/manager.rs:1946`：`45s` OAuth 刷新超时上界，避免慢代理长占刷新锁。
    transport.ttfb_timeout = transport.ttfb_timeout.min(std::time::Duration::from_secs(45));
    transport.body_read_timeout = transport
        .body_read_timeout
        .min(std::time::Duration::from_secs(15));
    let identity = identity_override
        .cloned()
        .unwrap_or_else(|| identity_for(account));
    let body = serde_json::json!({
        "grant_type": "refresh_token",
        "client_id": CODEX_CLIENT_ID,
        "refresh_token": refresh_token,
        "refresh_reason": reason.as_str(),
    })
    .to_string();
    // 头序对齐官方 Codex 0.178.0 reqwest 客户端（content-type -> originator -> user-agent -> accept: */* -> accept-encoding）。
    let headers = vec![
        ("content-type".to_owned(), "application/json".to_owned()),
        ("originator".to_owned(), identity.originator.clone()),
        ("user-agent".to_owned(), identity.user_agent()),
        ("accept".to_owned(), "*/*".to_owned()),
        ("accept-encoding".to_owned(), "zstd,gzip".to_owned()),
    ];
    let response = http::post(
        &format!("{}/oauth/token", config.auth_base_url),
        headers,
        body.into_bytes(),
        &transport,
    )
    .await
    .map_err(map_transport_error)?;
    let status = response.status;
    let resp_headers = response.headers.clone();
    let bytes = response.into_bytes().await.map_err(map_transport_error)?;
    if !(200..300).contains(&status) {
        if let Some(g) = guard {
            match g.inspect_oauth_refresh_error(status, &resp_headers, &bytes, &account.account_id)
            {
                crate::guard::DriftInspection::Tripped(err) => return Err(err),
                crate::guard::DriftInspection::BelowThreshold => {
                    return Err(UpstreamError::new(
                        UpstreamErrorKind::TemporarilyBlocked,
                        format!("OAuth 刷新遇到协议漂移信号（http_{status}，待多号确认）"),
                    )
                    .with_status(status)
                    .with_delivery(gw_core::error::RequestDelivery::NotSubmitted));
                }
                crate::guard::DriftInspection::None => {}
            }
        }
        return Err(classify_refresh_error_with_headers(status, &resp_headers, &bytes));
    }
    let payload: Value = serde_json::from_slice(&bytes).map_err(|error| {
        UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("刷新响应 JSON 无效：{error}"),
        )
    })?;
    if let Some(g) = guard {
        g.inspect_oauth_token_type(&payload)?;
    }
    apply_refresh_response(account, &payload)
}

pub fn apply_refresh_response(
    account: &Account,
    payload: &Value,
) -> Result<Account, UpstreamError> {
    let access_token = payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(UpstreamErrorKind::ServerError, "刷新响应缺少 access_token")
        })?;
    let refresh_token = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            account
                .extra_str("refresh_token")
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .ok_or_else(|| {
            UpstreamError::new(UpstreamErrorKind::ServerError, "刷新响应缺少 refresh_token")
        })?;
    let mut updated = account.clone();
    updated.extra.insert(
        "access_token".to_owned(),
        Value::String(access_token.to_owned()),
    );
    updated.extra.insert(
        "refresh_token".to_owned(),
        Value::String(refresh_token.to_owned()),
    );
    if let Some(id_token) = payload
        .get("id_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        updated
            .extra
            .insert("id_token".to_owned(), Value::String(id_token.to_owned()));
    }
    if let Some(expires_at) = jwt_expires_at(access_token) {
        updated
            .extra
            .insert("expires_at".to_owned(), Value::String(expires_at));
    } else {
        return Err(UpstreamError::new(
            UpstreamErrorKind::ServerError,
            "新 access_token 的 JWT 缺少有效 exp",
        ));
    }
    // B18：对齐官方 `login/src/auth/manager.rs`，OAuth 刷新成功后同步记录 RFC 3339 UTC `last_refresh`。
    updated.extra.insert(
        "last_refresh".to_owned(),
        Value::String(jiff::Timestamp::now().to_string()),
    );
    Ok(updated)
}

/// 从刷新后的 `Account` 仅提取 5 个令牌/刷新时间字段（并裁剪首尾空白），避免整块回写覆盖
/// `codex_client_version` 或设备画像，且防止带空白填充的凭据绕过唯一性校验。
pub fn token_extra_fields(updated: &Account) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for key in [
        "access_token",
        "refresh_token",
        "id_token",
        "expires_at",
        "last_refresh",
    ] {
        if let Some(value) = updated.extra.get(key) {
            let normalized = match value {
                Value::String(s) => Value::String(s.trim().to_owned()),
                other => other.clone(),
            };
            out.insert(key.to_owned(), normalized);
        }
    }
    out
}

fn error_payload(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

/// 对齐官方 `0.178.0` `login/src/oauth/error.rs:138-147`：优先提取顶层 RFC 6749 非空字符串 `error`，
/// 其次 `/error/code`、`/response/error/code`、顶层 `code`（严格跳过空串与纯空白，匹配官方 `nonempty_text`）。
fn error_code(value: &Value) -> &str {
    fn nonempty_str(v: Option<&Value>) -> Option<&str> {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    nonempty_str(value.get("error"))
        .or_else(|| nonempty_str(value.pointer("/error/code")))
        .or_else(|| nonempty_str(value.pointer("/response/error/code")))
        .or_else(|| nonempty_str(value.get("code")))
        .unwrap_or("")
}

fn has_cf_mitigated_challenge(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("cf-mitigated")
            && value.to_ascii_lowercase().contains("challenge")
    })
}

pub(crate) fn is_cloudflare_challenge(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    text.contains("cf-mitigated")
        || text.contains("cf-ray")
        || text.contains("just a moment")
        || text.contains("cloudflare")
        || text.contains("<html")
}

pub fn classify_refresh_error(status: u16, body: &[u8]) -> UpstreamError {
    classify_refresh_error_with_headers(status, &[], body)
}

pub fn classify_refresh_error_with_headers(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> UpstreamError {
    let text = String::from_utf8_lossy(body);
    if has_cf_mitigated_challenge(headers) || (status == 403 && is_cloudflare_challenge(body)) {
        return UpstreamError::new(
            UpstreamErrorKind::TemporarilyBlocked,
            format!("OAuth 刷新遇到 Cloudflare 挑战：{text}"),
        )
        .with_status(status);
    }
    let payload = error_payload(body);
    let code = error_code(&payload).trim().to_ascii_lowercase();
    // 对齐官方 `login/src/auth/manager.rs:1967-1998`：错误码大小写不敏感；
    // `invalid_grant` 仅在 HTTP 400（或 401）时判为永久失效，其余显式吊销码与永久账号拒绝码跨状态生效。
    let is_permanent_code = matches!(
        code.as_str(),
        "refresh_token_expired"
            | "refresh_token_reused"
            | "refresh_token_invalidated"
            | "token_revoked"
    ) || (matches!(status, 400 | 401) && code == "invalid_grant")
        || is_permanent_account_rejection_code(&code);
    if is_permanent_code {
        return UpstreamError::new(
            UpstreamErrorKind::TokenInvalid,
            format!("Codex refresh token 永久失效（{code}）：{text}"),
        )
        .with_status(status)
        .as_non_refreshable();
    }
    // B18：对齐官方 `login/src/auth/manager.rs:1970-1979`：
    // 只有 HTTP 401、显式永久错误码或 `400 invalid_grant` 判为永久失效 (`TokenInvalid`)；
    // 不含永久错误码的非 CF HTTP 403 判为瞬态 (`TemporarilyBlocked`)，避免网关/WAF 瞬时 403 误杀账号。
    match status {
        401 => UpstreamError::new(
            UpstreamErrorKind::TokenInvalid,
            format!("OAuth 刷新鉴权失败：{text}"),
        )
        .with_status(status)
        .as_non_refreshable(),
        403 => UpstreamError::new(
            UpstreamErrorKind::TemporarilyBlocked,
            format!("OAuth 刷新临时受阻（HTTP 403）：{text}"),
        )
        .with_status(status),
        429 => UpstreamError::new(UpstreamErrorKind::RateLimited, text).with_status(status),
        status if status >= 500 => {
            UpstreamError::new(UpstreamErrorKind::ServerError, text).with_status(status)
        }
        _ => UpstreamError::new(UpstreamErrorKind::Network, text).with_status(status),
    }
}

/// `usage_limit_reached` 的重置时刻(unix 秒):`error.resets_at`(官方 api_bridge 口径)优先,
/// 兼容顶层 `resets_at` / `reset_at`,以及只给相对秒数的 `resets_in_seconds`。
fn usage_limit_reset_at(payload: &Value, now_unix: i64) -> Option<i64> {
    payload
        .pointer("/error/resets_at")
        .or_else(|| payload.get("resets_at"))
        .or_else(|| payload.get("reset_at"))
        .and_then(Value::as_i64)
        .or_else(|| {
            payload
                .pointer("/error/resets_in_seconds")
                .or_else(|| payload.get("resets_in_seconds"))
                .and_then(Value::as_i64)
                .map(|secs| now_unix + secs)
        })
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn is_permanent_account_rejection_code(code: &str) -> bool {
    matches!(
        code,
        "deactivated_workspace"
            | "workspace_deactivated"
            | "workspace_suspended"
            | "account_deactivated"
            | "account_suspended"
            | "account_disabled"
            | "organization_suspended"
    )
}

fn error_type_str(payload: &Value) -> &str {
    fn nonempty_str(v: Option<&Value>) -> Option<&str> {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    nonempty_str(payload.pointer("/error/type"))
        .or_else(|| nonempty_str(payload.pointer("/response/error/type")))
        .or_else(|| nonempty_str(payload.get("type")))
        .unwrap_or("")
}

fn error_message_str(payload: &Value) -> &str {
    payload
        .pointer("/error/message")
        .or_else(|| payload.pointer("/response/error/message"))
        .or_else(|| payload.get("message"))
        .or_else(|| payload.get("detail"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn is_content_policy_refusal_tag(tag: &str) -> bool {
    matches!(
        tag.to_ascii_lowercase().as_str(),
        "content_policy_violation"
            | "content_filter"
            | "policy_violation"
            | "safety_refusal"
            | "content_policy"
    )
}

fn is_content_policy_refusal(code: &str, error_type: &str, payload: &Value) -> bool {
    if is_content_policy_refusal_tag(code) || is_content_policy_refusal_tag(error_type) {
        return true;
    }
    if code.eq_ignore_ascii_case("invalid_prompt") {
        let lower = error_message_str(payload).to_ascii_lowercase();
        return [
            "usage policy",
            "policy",
            "safety",
            "violat",
            "content filter",
            "disallowed",
            "harmful",
            "refus",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
    }
    false
}

fn is_explicit_pre_generation_rejection_tag(tag: &str) -> bool {
    let lower = tag.trim().to_ascii_lowercase();
    is_permanent_account_rejection_code(&lower)
        || is_content_policy_refusal_tag(&lower)
        || matches!(
            lower.as_str(),
            "usage_limit_reached"
                | "rate_limit_exceeded"
                | "insufficient_quota"
                | "token_expired"
                | "token_revoked"
                | "refresh_token_invalidated"
                | "invalid_token"
                | "invalid_api_key"
                | "authentication_error"
                | "billing_not_active"
                | "payment_required"
                | "context_length_exceeded"
                | "model_not_found"
                | "previous_response_not_found"
                | "websocket_connection_limit_reached"
        )
}

fn is_incomplete_content_filter(payload: &Value) -> bool {
    payload.get("type").and_then(Value::as_str) == Some("response.incomplete")
        && payload
            .pointer("/response/incomplete_details/reason")
            .or_else(|| payload.pointer("/incomplete_details/reason"))
            .and_then(Value::as_str)
            .is_some_and(|r| r.eq_ignore_ascii_case("content_filter"))
}

/// 判断流式/WS 错误事件 JSON 是否属于确定性上游拒绝（认证/计费/配额/限流/内容安全拒答/非传输类 400），
/// 一旦命中必须跳过 HTTP 回退并直接交回 worker 处理（绝不通过 HTTP 重放掩盖拒答或触发二次计费）。
/// 注意：`previous_response_not_found` 与 `websocket_connection_limit_reached` 属传输层状态恢复，返回 `false`。
pub fn is_definitive_upstream_rejection_event(status: Option<u16>, event_json: &str) -> bool {
    const TRANSPORT_RECOVERY_CODES: &[&str] = &[
        "websocket_connection_limit_reached",
        "previous_response_not_found",
    ];
    let effective_status =
        status.or_else(|| crate::transport::stream::structured_error_status(event_json));
    if matches!(effective_status, Some(401 | 402 | 403 | 429)) {
        return true;
    }
    let Ok(payload) = serde_json::from_str::<Value>(event_json) else {
        return false;
    };
    if is_incomplete_content_filter(&payload) {
        return true;
    }
    let code_lower = error_code(&payload).to_ascii_lowercase();
    let error_type_lower = error_type_str(&payload).to_ascii_lowercase();
    let code = code_lower.as_str();
    let error_type = error_type_lower.as_str();
    if TRANSPORT_RECOVERY_CODES.contains(&code) || TRANSPORT_RECOVERY_CODES.contains(&error_type) {
        return false;
    }
    if is_explicit_pre_generation_rejection_tag(code)
        || is_explicit_pre_generation_rejection_tag(error_type)
        || is_content_policy_refusal(code, error_type, &payload)
    {
        return true;
    }
    effective_status == Some(400) && error_type == "invalid_request_error"
}

/// 判断流式/WS 错误事件 JSON 是否属于明确发生在推理生成前的结构化拒绝。
///
/// 与 [`classify_inference_error`] 共享口径：同时检查 `error.code` 与无 HTTP status 的
/// `error.type`（如 `usage_limit_reached`、`rate_limit_exceeded`、`insufficient_quota`、
/// `authentication_error`、`deactivated_workspace` 等），以及事件内显式 4xx 结构化状态码；
/// 模糊或 5xx 故障一律返回 `false`（交给调用方判 `RequestDelivery::Unknown` 禁止重放）。
pub fn is_explicit_pre_generation_rejection_json(event_json: &str) -> bool {
    if crate::transport::stream::structured_error_status(event_json)
        .is_some_and(|status| (400..500).contains(&status))
    {
        return true;
    }
    let Ok(payload) = serde_json::from_str::<Value>(event_json) else {
        return false;
    };
    let code = error_code(&payload);
    let error_type = error_type_str(&payload);
    is_explicit_pre_generation_rejection_tag(code)
        || is_explicit_pre_generation_rejection_tag(error_type)
        || is_content_policy_refusal(code, error_type, &payload)
}

pub fn classify_inference_error(status: Option<u16>, body: &[u8]) -> UpstreamError {
    let text = String::from_utf8_lossy(body).into_owned();
    let status = status.or_else(|| crate::transport::stream::structured_error_status(&text));
    let payload = error_payload(body);
    let code_lower = error_code(&payload).to_ascii_lowercase();
    let error_type_lower = error_type_str(&payload).to_ascii_lowercase();
    let code = code_lower.as_str();
    let error_type = error_type_lower.as_str();
    if code == "usage_limit_reached" || error_type == "usage_limit_reached" {
        let reset_at = usage_limit_reset_at(&payload, now_unix());
        let error = UpstreamError::new(
            UpstreamErrorKind::QuotaExhausted,
            format!("上游用量额度耗尽（reset_at={reset_at:?}）：{text}"),
        );
        // 5h / 周窗口用完:带上重置时刻,调度器冷却到那时自动恢复,而不是永久禁用(2026-11-19)。
        return match reset_at {
            Some(t) => error.with_quota_resets_at(t),
            None => error,
        };
    }
    if code == "context_length_exceeded" {
        return UpstreamError::bad_request_visible("上游上下文长度超限，请缩短输入后重试")
            .with_status(status.unwrap_or(400));
    }
    if status == Some(404) && code == "model_not_found" {
        return UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, text).with_status(404);
    }
    // 上游容量过载(2026-11-24 高峰期 gpt-6.x 约 25% 请求中招,多以流内 error 事件出现、
    // 没有 HTTP 状态):判 Overloaded —— 不扣账号健康,对外 529 让客户端重试;
    // worker 那边同时放弃会话亲和,重试时换号(用户 11-24 定)。
    if code == "server_is_overloaded" || error_type == "service_unavailable_error" {
        return UpstreamError::new(UpstreamErrorKind::Overloaded, text);
    }
    if is_incomplete_content_filter(&payload) || is_content_policy_refusal(code, error_type, &payload)
    {
        let tag = if is_incomplete_content_filter(&payload) {
            "content_filter"
        } else if !code.is_empty() {
            code
        } else if !error_type.is_empty() {
            error_type
        } else {
            "content_policy_violation"
        };
        let mut error = UpstreamError::new(
            UpstreamErrorKind::ContentFiltered,
            format!("上游内容安全拒答（{tag}）：{text}"),
        );
        if let Some(status_code) = status {
            error = error.with_status(status_code);
        }
        return error;
    }
    match status {
        Some(401) => UpstreamError::new(UpstreamErrorKind::TokenInvalid, text).with_status(401),
        // 2026-11-26:工作区停用实际回的是 402 Payment Required(`deactivated_workspace`),
        // 原先只认 403,402 落到下面的兜底被判 Network —— 不禁号,6 个死号 18 小时里每号
        // 白失败 140 多次。按错误码判,402/403 都算永久不可用；且标记 `non_refreshable`,
        // 避免 worker 对永久停用/欠费工作区无意义触发 `/oauth/token` 刷新。
        Some(status @ (402 | 403))
            if !is_cloudflare_challenge(body)
                && (is_permanent_account_rejection_code(code)
                    || is_permanent_account_rejection_code(error_type)) =>
        {
            let tag = if is_permanent_account_rejection_code(code) {
                code
            } else {
                error_type
            };
            UpstreamError::new(
                UpstreamErrorKind::TokenInvalid,
                format!("Codex 账号或工作区永久不可用（{tag}）：{text}"),
            )
            .with_status(status)
            .as_non_refreshable()
        }
        Some(402) => {
            let reason = if code.is_empty() { "payment_required" } else { code };
            UpstreamError::new(
                UpstreamErrorKind::TokenInvalid,
                format!("Codex 账号或工作区账单/付费受限（{reason}）：{text}"),
            )
            .with_status(402)
            .as_non_refreshable()
        }
        Some(403) => UpstreamError::new(
            UpstreamErrorKind::TemporarilyBlocked,
            if is_cloudflare_challenge(body) {
                format!("推理遇到 Cloudflare 挑战：{text}")
            } else {
                format!("推理被上游临时拒绝：{text}")
            },
        )
        .with_status(403),
        None if is_permanent_account_rejection_code(code)
            || is_permanent_account_rejection_code(error_type) =>
        {
            let tag = if is_permanent_account_rejection_code(code) {
                code
            } else {
                error_type
            };
            UpstreamError::new(
                UpstreamErrorKind::TokenInvalid,
                format!("Codex 账号或工作区永久不可用（{tag}）：{text}"),
            )
            .as_non_refreshable()
        }
        None if matches!(
            code,
            "token_expired"
                | "token_revoked"
                | "refresh_token_invalidated"
                | "invalid_token"
                | "invalid_api_key"
        ) || matches!(
            error_type,
            "token_expired"
                | "token_revoked"
                | "refresh_token_invalidated"
                | "invalid_token"
                | "invalid_api_key"
                | "authentication_error"
        ) =>
        {
            UpstreamError::new(UpstreamErrorKind::TokenInvalid, text)
        }
        None if matches!(code, "rate_limit_exceeded") || error_type == "rate_limit_exceeded" => {
            UpstreamError::new(UpstreamErrorKind::RateLimited, text)
        }
        None if code == "insufficient_quota" || error_type == "insufficient_quota" => {
            UpstreamError::new(UpstreamErrorKind::QuotaExhausted, text)
        }
        Some(400) => {
            let visible = format!("上游请求无效：{}", brief_upstream_reason(&payload, error_type));
            // 对外只给清洗过的原因;内部诊断(日志/admin)留上游原文,否则被清洗成「请检查请求参数」的
            // 400 永远查不出原因(2026-11-21 HTTP 回退连续 400,日志里一个字的线索都没有)。
            let diagnostic = format!("{visible} | 上游原文: {}", truncate_chars(&text, 600));
            // client_detail 是私有字段,不能用结构体更新语法,只能构造后改内部 message。
            let mut error = UpstreamError::bad_request_visible(visible).with_status(400);
            error.message = diagnostic;
            error
        }
        Some(429) => UpstreamError::new(UpstreamErrorKind::RateLimited, text).with_status(429),
        Some(status) if status >= 500 => {
            UpstreamError::new(UpstreamErrorKind::ServerError, text).with_status(status)
        }
        Some(status) => UpstreamError::new(UpstreamErrorKind::Network, text).with_status(status),
        None => UpstreamError::new(UpstreamErrorKind::Other, text),
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect()
}

fn brief_upstream_reason(payload: &Value, error_type: &str) -> String {
    let raw = payload
        .pointer("/error/message")
        .or_else(|| payload.pointer("/response/error/message"))
        .or_else(|| payload.get("message"))
        .or_else(|| payload.get("detail"))
        .and_then(Value::as_str)
        .unwrap_or(error_type);
    // 模型不支持的原文点名了上游身份(「… not supported when using Codex with a ChatGPT account」),
    // 会被下面的敏感词清洗成笼统的「请检查请求参数」,客户看不出是模型的问题(2026-11-21 线上:
    // yapi 有用户用 gpt-5.5,3 天 26 次)。按错误码单独给一句,只带原文里引号内的模型名。
    let code = payload
        .pointer("/error/code")
        .or_else(|| payload.pointer("/response/error/code"))
        .and_then(Value::as_str);
    if code == Some("model_not_found") {
        let model = raw
            .split('\'')
            .nth(1)
            .filter(|name| {
                !name.is_empty()
                    && name.len() <= 64
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || "-._:".contains(c))
            });
        return match model {
            Some(name) => format!("模型 {name} 暂不可用,请换用其他模型"),
            None => "所请求的模型暂不可用,请换用其他模型".to_owned(),
        };
    }
    let flattened = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = flattened.to_ascii_lowercase();
    let sensitive = [
        "bearer",
        "authorization",
        "access_token",
        "refresh_token",
        "api_key",
        "api-key",
        "openai",
        "chatgpt",
        "codex",
        "@",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if flattened.is_empty() || sensitive {
        return "请检查请求参数".to_owned();
    }
    flattened.chars().take(240).collect()
}

pub fn map_transport_error(error: crate::transport::TransportError) -> UpstreamError {
    use crate::transport::TransportError;
    match error {
        TransportError::RequestWritten(error) => map_transport_error(*error),
        TransportError::UpstreamStatus {
            status, message, ..
        } => classify_inference_error(Some(status), message.as_bytes()),
        TransportError::UpstreamEvent { status, body } => {
            classify_inference_error(status, body.as_bytes())
        }
        TransportError::LocalSchema(message) => {
            UpstreamError::new(UpstreamErrorKind::BadRequest, message)
                .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
        }
        TransportError::Json(error) => {
            UpstreamError::new(UpstreamErrorKind::BadRequest, error.to_string())
        }
        TransportError::Protocol(message) if message.contains("context_length_exceeded") => {
            UpstreamError::bad_request_visible("上游上下文长度超限，请缩短输入后重试")
        }
        TransportError::Protocol(message) if message.contains("usage_limit_reached") => {
            // 协议错误文案里通常带着原始错误事件 JSON,能取到重置时刻就带上。
            let reset_at = message
                .find('{')
                .and_then(|i| serde_json::from_str::<Value>(&message[i..]).ok())
                .and_then(|payload| usage_limit_reset_at(&payload, now_unix()));
            let error = UpstreamError::new(UpstreamErrorKind::QuotaExhausted, message);
            match reset_at {
                Some(t) => error.with_quota_resets_at(t),
                None => error,
            }
        }
        error => UpstreamError::network(error.to_string()),
    }
}

pub fn classify_inference_error_with_guard(
    status: Option<u16>,
    body: &[u8],
    delivery: gw_core::error::RequestDelivery,
    guard: Option<&crate::guard::ProtocolGuard>,
    account_id: &str,
    request_key: &str,
) -> UpstreamError {
    let text = String::from_utf8_lossy(body);
    let payload = error_payload(body);
    let err_code = error_code(&payload);
    let err_type = error_type_str(&payload);
    let effective_status = status
        .or_else(|| crate::transport::stream::structured_error_status(&text))
        .or_else(|| {
            let is_revocation_tag = |tag: &str| {
                tag.eq_ignore_ascii_case("token_revoked")
                    || tag.eq_ignore_ascii_case("refresh_token_invalidated")
            };
            (is_revocation_tag(err_code) || is_revocation_tag(err_type)).then_some(401)
        });
    if let (Some(g), Some(st)) = (guard, effective_status) {
        match g.inspect_http_error_for_request(st, body, delivery, account_id, request_key) {
            crate::guard::DriftInspection::Tripped(err) => return err,
            crate::guard::DriftInspection::BelowThreshold if matches!(st, 404 | 405 | 410 | 426) => {
                return UpstreamError::new(
                    UpstreamErrorKind::TemporarilyBlocked,
                    format!("上游协议/端点漂移信号（http_{st}，待多号确认）"),
                )
                .with_status(st)
                .with_delivery(delivery);
            }
            crate::guard::DriftInspection::BelowThreshold | crate::guard::DriftInspection::None => {}
        }
    }
    classify_inference_error(status, body).with_delivery(delivery)
}

pub fn map_transport_error_with_guard(
    error: crate::transport::TransportError,
    delivery: gw_core::error::RequestDelivery,
    guard: Option<&crate::guard::ProtocolGuard>,
    account_id: &str,
    request_key: &str,
) -> UpstreamError {
    use crate::transport::TransportError;
    match error {
        TransportError::RequestWritten(inner) => {
            map_transport_error_with_guard(*inner, delivery, guard, account_id, request_key)
        }
        TransportError::UpstreamStatus {
            status,
            headers,
            message,
        } => {
            // B12：错误响应同样必须检查 WWW-Authenticate: DPoP 等协议切换头，杜绝 401 DPoP 逃逸。
            if let Some(g) = guard {
                if let Err(tripped) = g.inspect_headers(status, &headers, delivery) {
                    return tripped;
                }
            }
            classify_inference_error_with_guard(
                Some(status),
                message.as_bytes(),
                delivery,
                guard,
                account_id,
                request_key,
            )
        }
        TransportError::UpstreamEvent { status, body } => classify_inference_error_with_guard(
            status,
            body.as_bytes(),
            delivery,
            guard,
            account_id,
            request_key,
        ),
        other @ TransportError::LocalSchema(_) => map_transport_error(other),
        other => map_transport_error(other).with_delivery(delivery),
    }
}

pub fn jwt_expires_at(token: &str) -> Option<String> {
    let claims = jwt_claims(token)?;
    let exp = claims.get("exp")?.as_i64()?;
    Some(format_unix_utc(exp))
}

pub fn jwt_email(token: &str) -> Option<String> {
    let claims = jwt_claims(token)?;
    claims
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            claims
                .get("https://api.openai.com/profile")
                .and_then(Value::as_object)
                .and_then(|profile| profile.get("email"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .map(ToOwned::to_owned)
}

/// 从 OpenAI `id_token` / `access_token` JWT 的 `https://api.openai.com/auth.chatgpt_account_id` 提取工作区/账号 ID。
pub fn jwt_chatgpt_account_id(token: &str) -> Option<String> {
    jwt_claims(token)?
        .get("https://api.openai.com/auth")
        .and_then(Value::as_object)?
        .get("chatgpt_account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

/// 从 OpenAI `id_token` JWT 提取 `chatgpt_user_id`（回退 `user_id`），对齐官方 `token_data.rs:218`。
pub fn jwt_chatgpt_user_id(token: &str) -> Option<String> {
    let auth = jwt_claims(token)?
        .get("https://api.openai.com/auth")
        .and_then(Value::as_object)?
        .clone();
    auth.get("chatgpt_user_id")
        .or_else(|| auth.get("user_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

/// 校验并规范化 ChatGPT `plan_type` 字符串（仅允许 1..=64 字符的 ASCII 字母数字 / `_` / `-`）。
pub(crate) fn normalize_plan_type(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

/// 从 OpenAI `id_token` / `access_token` JWT 的 `https://api.openai.com/auth.chatgpt_plan_type` 提取订阅套餐。
pub fn jwt_plan_type(token: &str) -> Option<String> {
    jwt_claims(token)?
        .get("https://api.openai.com/auth")
        .and_then(Value::as_object)?
        .get("chatgpt_plan_type")
        .and_then(Value::as_str)
        .and_then(normalize_plan_type)
}

/// 优先从账号 `id_token`，回退 `access_token` 提取 JWT 订阅套餐。
pub fn account_jwt_plan_type(account: &Account) -> Option<String> {
    account
        .extra_str("id_token")
        .and_then(jwt_plan_type)
        .or_else(|| account.extra_str("access_token").and_then(jwt_plan_type))
}

fn jwt_claims(token: &str) -> Option<Map<String, Value>> {
    let payload = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&decoded).ok()?
}

fn identity_for(account: &Account) -> CodexIdentity {
    let extra_map = account.extra.clone().into_iter().collect();
    CodexIdentity::resolve_preserving(&extra_map, &account.account_id).0
}

pub fn format_unix_utc(timestamp: i64) -> String {
    let days = timestamp.div_euclid(86_400);
    let seconds = timestamp.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds / 3600;
    let minute = seconds % 3600 / 60;
    let second = seconds % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_request_keeps_raw_text_internally_but_shows_sanitized_reason() {
        let body = br#"{"detail":"Unsupported thing for codex accounts"}"#;
        let error = classify_inference_error(Some(400), body);
        assert_eq!(error.client_message(), "上游请求无效：请检查请求参数", "含敏感词的原因对外仍然收起");
        assert!(error.message.contains("Unsupported thing for codex accounts"), "内部诊断留原文: {}", error.message);
        let plain = classify_inference_error(Some(400), br#"{"detail":"Input item type not supported"}"#);
        assert_eq!(plain.client_message(), "上游请求无效：Input item type not supported", "detail 字段也能取到原因");
    }

    #[test]
    fn server_overload_is_overloaded_not_other() {
        // 2026-11-24 线上原文:流内 error 事件(无 HTTP 状态),高峰期约 25% 的 gpt-6.x 请求中招。
        // 旧版落到 Other:既扣账号健康,又对外 502;应判 Overloaded(不扣健康,对外 529 可重试)。
        let event = br#"{"type":"error","error":{"type":"service_unavailable_error","code":"server_is_overloaded","headers":{"retry-after":"314","retry-after-ms":"314000"},"message":"Our servers are currently overloaded. Please try again later.","param":null},"sequence_number":3,"response_id":"resp_x"}"#;
        let error = classify_inference_error(None, event);
        assert_eq!(error.kind, UpstreamErrorKind::Overloaded);
        assert!(error.message.contains("server_is_overloaded"), "内部诊断留原文: {}", error.message);
        // HTTP 503 + 同款正文、以及只给 type 不给 code 的变体
        assert_eq!(classify_inference_error(Some(503), event).kind, UpstreamErrorKind::Overloaded);
        let typed_only = br#"{"error":{"type":"service_unavailable_error","message":"busy"}}"#;
        assert_eq!(classify_inference_error(None, typed_only).kind, UpstreamErrorKind::Overloaded);
        // 普通 5xx 不受影响
        assert_eq!(
            classify_inference_error(Some(500), br#"{"error":{"type":"server_error","message":"x"}}"#).kind,
            UpstreamErrorKind::ServerError
        );
    }

    #[test]
    fn model_not_found_names_the_model_without_leaking_upstream() {
        let body = br#"{"type":"error","status":400,"error":{"type":"invalid_request_error","message":"The 'gpt-5.5' model is not supported when using Codex with a ChatGPT account.","code":"model_not_found"}}"#;
        let error = classify_inference_error(Some(400), body);
        assert_eq!(error.client_message(), "上游请求无效：模型 gpt-5.5 暂不可用,请换用其他模型");
        assert!(error.message.contains("ChatGPT account"), "内部诊断留原文");
        let odd = br#"{"error":{"message":"model 'a b@c' missing","code":"model_not_found"}}"#;
        assert_eq!(
            classify_inference_error(Some(400), odd).client_message(),
            "上游请求无效：所请求的模型暂不可用,请换用其他模型",
            "引号里不像模型名就不回显"
        );
    }

    fn token(exp: i64) -> String {
        let claims = URL_SAFE_NO_PAD.encode(format!("{{\"exp\":{exp}}}"));
        format!("x.{claims}.x")
    }

    #[test]
    fn jwt_exp_formats_caio_timestamp() {
        assert_eq!(
            jwt_expires_at(&token(1_763_424_000)).as_deref(),
            Some("2025-11-18T00:00:00Z")
        );
        assert_eq!(format_unix_utc(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn refresh_response_rotates_tokens_and_expiry() {
        let account = Account {
            account_id: "codex-a".to_owned(),
            provider: "codex".to_owned(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: Default::default(),
        };
        let updated = apply_refresh_response(
            &account,
            &serde_json::json!({
                "access_token": token(1_763_424_000),
                "refresh_token": "new-refresh",
                "id_token": "new-id"
            }),
        )
        .unwrap();
        assert_eq!(updated.extra_str("refresh_token"), Some("new-refresh"));
        assert_eq!(updated.extra_str("id_token"), Some("new-id"));
        assert_eq!(
            updated.extra_str("expires_at"),
            Some("2025-11-18T00:00:00Z")
        );
    }

    #[test]
    fn inference_errors_use_status_and_structured_codes() {
        assert_eq!(
            classify_inference_error(
                None,
                br#"{"type":"error","error":{"message":"token count 1401"}}"#
            )
            .kind,
            UpstreamErrorKind::Other
        );
        assert_eq!(
            classify_inference_error(
                None,
                br#"{"status":401,"error":{"message":"token count 1401"}}"#
            )
            .kind,
            UpstreamErrorKind::TokenInvalid
        );
        for code in [
            "deactivated_workspace",
            "account_deactivated",
            "account_suspended",
        ] {
            let body = format!(r#"{{"error":{{"code":"{code}"}}}}"#);
            assert_eq!(
                classify_inference_error(Some(403), body.as_bytes()).kind,
                UpstreamErrorKind::TokenInvalid
            );
        }
        // 线上真实回包(11-26):402 + deactivated_workspace。
        let paid = br#"{"error":{"message":"Payment Required","type":null,"code":"deactivated_workspace","param":null},"status":402}"#;
        let err = classify_inference_error(Some(402), paid);
        assert_eq!(err.kind, UpstreamErrorKind::TokenInvalid);
        assert_eq!(err.status_code, Some(402));
        for body in [
            &b"<html><head>Just a moment</head>cf-ray</html>"[..],
            &br#"{"error":{"code":"forbidden"}}"#[..],
        ] {
            assert_eq!(
                classify_inference_error(Some(403), body).kind,
                UpstreamErrorKind::TemporarilyBlocked
            );
        }
        assert_eq!(
            classify_inference_error(
                Some(404),
                br#"{"error":{"code":"model_not_found"}}"#
            )
            .kind,
            UpstreamErrorKind::ModelNotAvailable
        );
        let visible = classify_inference_error(
            Some(400),
            br#"{"error":{"type":"invalid_request","message":"Invalid tools parameter"}}"#,
        );
        assert_eq!(visible.kind, UpstreamErrorKind::BadRequest);
        assert!(visible.client_message().contains("Invalid tools parameter"));
    }

    #[test]
    fn websocket_usage_limit_uses_error_type_and_nested_reset_time() {
        let error = classify_inference_error(
            None,
            br#"{"type":"error","status":429,"error":{"type":"usage_limit_reached","resets_at":1738888888}}"#,
        );
        assert_eq!(error.kind, UpstreamErrorKind::QuotaExhausted);
        assert!(error.message.contains("1738888888"));
        assert_eq!(error.quota_resets_at, Some(1738888888), "重置时刻要交给调度器,到点自动恢复");
    }

    #[test]
    fn usage_limit_relative_reset_and_protocol_path_carry_reset_time() {
        let error = classify_inference_error(
            Some(429),
            br#"{"error":{"type":"usage_limit_reached","resets_in_seconds":3600}}"#,
        );
        let at = error.quota_resets_at.expect("resets_in_seconds 应换算成绝对时刻");
        assert!((at - now_unix() - 3600).abs() <= 5);
        let no_reset = classify_inference_error(Some(429), br#"{"error":{"type":"usage_limit_reached"}}"#);
        assert_eq!(no_reset.quota_resets_at, None, "上游没给就不编");
    }

    #[test]
    fn refresh_cloudflare_is_temporary_but_oauth_denial_is_permanent() {
        assert_eq!(
            classify_refresh_error(403, b"<html>Just a moment cf-ray</html>").kind,
            UpstreamErrorKind::TemporarilyBlocked
        );
        // 对齐官方 0.178.0 `login/src/auth/manager.rs:1970-1979`：无明确永久错误码的 403 判瞬时拦截，
        // 401 或带永久错误码的 403 才判永久失效。
        assert_eq!(
            classify_refresh_error(403, br#"{"error":"access_denied"}"#).kind,
            UpstreamErrorKind::TemporarilyBlocked
        );
        assert_eq!(
            classify_refresh_error(401, br#"{"error":"access_denied"}"#).kind,
            UpstreamErrorKind::TokenInvalid
        );
        assert_eq!(
            classify_refresh_error(403, br#"{"error":{"code":"token_revoked"}}"#).kind,
            UpstreamErrorKind::TokenInvalid
        );
    }

    #[test]
    fn permanent_refresh_failures_are_token_invalid() {
        for code in [
            "refresh_token_expired",
            "refresh_token_reused",
            "refresh_token_invalidated",
        ] {
            let body = format!("{{\"error\":{{\"code\":\"{code}\"}}}}");
            assert_eq!(
                classify_refresh_error(400, body.as_bytes()).kind,
                UpstreamErrorKind::TokenInvalid
            );
        }
        // RFC 6749 顶层字符串 error=invalid_grant 同样是永久失效。
        let rfc = br#"{"error":"invalid_grant","error_description":"The refresh token is invalid"}"#;
        let err = classify_refresh_error(400, rfc);
        assert_eq!(err.kind, UpstreamErrorKind::TokenInvalid);
        assert_eq!(err.status_code, Some(400));

        // cf-mitigated: challenge 头无论 body 是不是 HTML 都应判 TemporarilyBlocked。
        let cf_headers = vec![("cf-mitigated".to_owned(), "challenge".to_owned())];
        let cf_err = classify_refresh_error_with_headers(403, &cf_headers, br#"{"error":"access_denied"}"#);
        assert_eq!(cf_err.kind, UpstreamErrorKind::TemporarilyBlocked);
        assert_eq!(cf_err.status_code, Some(403));
    }

    #[test]
    fn permanent_402_403_workspace_rejections_are_non_refreshable_unlike_401() {
        let expired = classify_inference_error(
            Some(401),
            br#"{"error":{"code":"token_expired","message":"access token expired"}}"#,
        );
        assert_eq!(expired.kind, UpstreamErrorKind::TokenInvalid);
        assert!(!expired.non_refreshable);
        assert!(expired.is_refreshable_token_error());

        for (status, body) in [
            (
                Some(402),
                &br#"{"error":{"message":"Payment Required","code":"deactivated_workspace"},"status":402}"#[..],
            ),
            (
                Some(402),
                &br#"{"error":{"message":"Billing inactive","code":"billing_not_active"}}"#[..],
            ),
            (Some(402), &br#"Payment Required"#[..]),
            (
                Some(403),
                &br#"{"error":{"code":"deactivated_workspace"}}"#[..],
            ),
            (
                Some(403),
                &br#"{"error":{"code":"account_deactivated"}}"#[..],
            ),
            (
                Some(403),
                &br#"{"error":{"code":"account_suspended"}}"#[..],
            ),
            (
                None,
                &br#"{"type":"error","error":{"code":"deactivated_workspace"}}"#[..],
            ),
        ] {
            let err = classify_inference_error(status, body);
            assert_eq!(err.kind, UpstreamErrorKind::TokenInvalid, "status={status:?}");
            assert!(err.non_refreshable, "status={status:?} should be non_refreshable");
            assert!(
                !err.is_refreshable_token_error(),
                "status={status:?} must not trigger token refresh"
            );
        }

        // 403 + Cloudflare HTML 即使正巧不含或含其他字样，仍是 TemporarilyBlocked。
        let cf = classify_inference_error(Some(403), b"<html>Just a moment cf-ray</html>");
        assert_eq!(cf.kind, UpstreamErrorKind::TemporarilyBlocked);
        assert!(!cf.is_refreshable_token_error());
    }

    #[test]
    fn refresh_and_token_extra_fields_trim_padded_credentials() {
        let mut account = Account {
            account_id: "codex-padded".to_owned(),
            provider: "codex".to_owned(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: Default::default(),
        };
        let raw_access = token(1_763_424_000);
        let updated = apply_refresh_response(
            &account,
            &serde_json::json!({
                "access_token": format!("  {raw_access}\n"),
                "refresh_token": "  rt-rotated  ",
                "id_token": "\tid-rotated\r\n"
            }),
        )
        .unwrap();
        assert_eq!(updated.extra_str("access_token"), Some(raw_access.as_str()));
        assert_eq!(updated.extra_str("refresh_token"), Some("rt-rotated"));
        assert_eq!(updated.extra_str("id_token"), Some("id-rotated"));

        // 即使 Account.extra 里已有带空白的旧值，token_extra_fields 也会统一裁剪。
        account
            .extra
            .insert("refresh_token".to_owned(), Value::String("  rt-old \t".to_owned()));
        account
            .extra
            .insert("access_token".to_owned(), Value::String(format!(" {raw_access} ")));
        let fields = token_extra_fields(&account);
        assert_eq!(fields["refresh_token"], Value::String("rt-old".to_owned()));
        assert_eq!(fields["access_token"], Value::String(raw_access));
    }

    #[test]
    fn explicit_pre_generation_rejection_covers_statusless_error_types_and_preserves_unknown() {
        // 无 status 且仅有 error.type = usage_limit_reached 必须被识别为明确预生成拒绝，
        // 同时 classify_inference_error 判 QuotaExhausted。
        let statusless_quota =
            r#"{"type":"error","error":{"type":"usage_limit_reached","message":"limit reached"}}"#;
        assert!(is_explicit_pre_generation_rejection_json(statusless_quota));
        assert_eq!(
            classify_inference_error(None, statusless_quota.as_bytes()).kind,
            UpstreamErrorKind::QuotaExhausted
        );

        for body in [
            r#"{"type":"error","error":{"type":"rate_limit_exceeded","message":"slow down"}}"#,
            r#"{"type":"error","error":{"type":"insufficient_quota","message":"quota"}}"#,
            r#"{"type":"error","error":{"type":"authentication_error","message":"expired"}}"#,
            r#"{"type":"error","error":{"code":"token_expired","message":"expired"}}"#,
            r#"{"type":"error","error":{"code":"invalid_api_key","message":"bad key"}}"#,
            r#"{"type":"error","error":{"code":"deactivated_workspace","message":"off"}}"#,
            r#"{"type":"error","error":{"type":"account_deactivated","message":"off"}}"#,
            r#"{"type":"error","status":401,"error":{"message":"unauthorized"}}"#,
        ] {
            assert!(
                is_explicit_pre_generation_rejection_json(body),
                "should classify as explicit pre-generation rejection: {body}"
            );
        }

        // 模糊错误或 5xx 必须返回 false，保持 RequestDelivery::Unknown 禁止重放。
        for ambiguous in [
            r#"{"type":"error","error":{"type":"server_error","message":"internal"}}"#,
            r#"{"type":"error","status":502,"error":{"message":"bad gateway"}}"#,
            r#"{"type":"error","error":{"message":"stream interrupted"}}"#,
            "not-json",
        ] {
            assert!(
                !is_explicit_pre_generation_rejection_json(ambiguous),
                "must remain ambiguous/Unknown: {ambiguous}"
            );
        }
    }

    #[test]
    fn content_policy_refusal_classifies_as_content_filtered_and_local_schema_is_bad_request() {
        for refusal_body in [
            r#"{"type":"error","error":{"code":"content_policy_violation","message":"blocked"}}"#,
            r#"{"type":"error","error":{"code":"content_filter","message":"filtered"}}"#,
            r#"{"type":"error","error":{"type":"policy_violation","message":"violates policy"}}"#,
            r#"{"type":"error","error":{"code":"safety_refusal","message":"refused"}}"#,
            r#"{"type":"error","error":{"code":"invalid_prompt","message":"Your prompt was flagged as potentially violating our usage policy."}}"#,
        ] {
            let err = classify_inference_error(Some(400), refusal_body.as_bytes());
            assert_eq!(
                err.kind,
                UpstreamErrorKind::ContentFiltered,
                "应归类为 ContentFiltered: {refusal_body}"
            );
            assert!(
                is_explicit_pre_generation_rejection_json(refusal_body),
                "内容拒答事件应视为明确生成前拒绝: {refusal_body}"
            );
        }

        // 普通 invalid_prompt（不含 policy/safety 拒答语境）保持 BadRequest，不误判为拒答
        let syntax_invalid_prompt =
            r#"{"type":"error","error":{"code":"invalid_prompt","message":"missing required parameter"}}"#;
        let err = classify_inference_error(Some(400), syntax_invalid_prompt.as_bytes());
        assert_eq!(err.kind, UpstreamErrorKind::BadRequest);

        // LocalSchema 必须映射为 BadRequest + NotSubmitted（不扣健康分、不换号）
        let schema_err = map_transport_error(crate::transport::TransportError::LocalSchema(
            "bad field".to_owned(),
        ));
        assert_eq!(schema_err.kind, UpstreamErrorKind::BadRequest);
        assert_eq!(schema_err.delivery, gw_core::error::RequestDelivery::NotSubmitted);

        // 确定性拒绝事件（含无状态码与嵌套 response.failed）必须返回 true，传输恢复码返回 false
        assert!(is_definitive_upstream_rejection_event(
            None,
            r#"{"type":"error","error":{"code":"content_policy_violation","message":"blocked"}}"#
        ));
        assert!(is_definitive_upstream_rejection_event(
            None,
            r#"{"type":"response.failed","response":{"error":{"code":"content_policy_violation","message":"blocked"}}}"#
        ));
        assert!(is_definitive_upstream_rejection_event(
            None,
            r#"{"type":"response.failed","response":{"error":{"code":"invalid_prompt","message":"flagged for violating usage policy"}}}"#
        ));
        // Round-6 P1-2：authentication_error 作为 code、billing_not_active 作为 type、以及 response.incomplete content_filter
        assert!(is_definitive_upstream_rejection_event(
            None,
            r#"{"type":"response.failed","response":{"error":{"code":"authentication_error","message":"Invalid authentication"}}}"#
        ));
        assert!(is_definitive_upstream_rejection_event(
            None,
            r#"{"type":"error","error":{"type":"billing_not_active","message":"inactive"}}"#
        ));
        let incomplete_cf = r#"{"type":"response.incomplete","response":{"id":"resp_1","incomplete_details":{"reason":"content_filter"}}}"#;
        assert!(is_definitive_upstream_rejection_event(None, incomplete_cf));
        assert_eq!(
            classify_inference_error(None, incomplete_cf.as_bytes()).kind,
            UpstreamErrorKind::ContentFiltered
        );
        assert!(!is_definitive_upstream_rejection_event(
            Some(400),
            r#"{"type":"error","error":{"type":"invalid_request_error","code":"websocket_connection_limit_reached"}}"#
        ));
        assert!(!is_definitive_upstream_rejection_event(
            Some(400),
            r#"{"type":"error","error":{"type":"invalid_request_error","code":"previous_response_not_found"}}"#
        ));
    }

    #[test]
    fn slice2_b11_b12_statusless_revocation_and_dpop_inference_header_guard() {
        // B11：无 status 字段的 token_revoked / refresh_token_invalidated / invalid_token 均须归类为 TokenInvalid 且标记生成前拒绝
        for code in ["token_revoked", "refresh_token_invalidated", "invalid_token"] {
            let body = format!(
                r#"{{"type":"error","error":{{"type":"authentication_error","code":"{code}","message":"revoked"}}}}"#
            );
            let err = classify_inference_error(None, body.as_bytes());
            assert_eq!(
                err.kind,
                UpstreamErrorKind::TokenInvalid,
                "statusless {code} 必须归类为 TokenInvalid"
            );
            assert!(
                is_explicit_pre_generation_rejection_json(&body),
                "statusless {code} 必须识别为显式生成前拒绝"
            );
        }

        // B12：推理/WS 返回 401 + WWW-Authenticate: DPoP 时必须经 map_transport_error_with_guard 立即锁存 Codex 守卫
        let guard = crate::guard::ProtocolGuard::new("0.178.0", false);
        let dpop_err = map_transport_error_with_guard(
            crate::transport::TransportError::UpstreamStatus {
                status: 401,
                message: r#"{"error":{"code":"invalid_token","message":"dpop required"}}"#.to_owned(),
                headers: vec![(
                    "www-authenticate".to_owned(),
                    "DPoP error=\"use_dpop_nonce\"".to_owned(),
                )],
            },
            gw_core::error::RequestDelivery::NotSubmitted,
            Some(&guard),
            "acct-dpop",
            "req-dpop",
        );
        assert_eq!(dpop_err.kind, UpstreamErrorKind::GuardBlocked);
        assert!(guard.is_tripped(), "推理侧 401 + DPoP 头必须立即锁存 Codex 协议守卫");
    }

    #[test]
    fn round1_oauth_error_precedence_case_insensitivity_and_400_invalid_grant_gating() {
        // 1) RFC 6749 顶层 error 优先于附属 code，且大小写不敏感
        let body = br#"{"error":"INVALID_GRANT","code":"transient_wrapper"}"#;
        let err_400 = classify_refresh_error(400, body);
        assert_eq!(err_400.kind, UpstreamErrorKind::TokenInvalid);
        assert!(err_400.non_refreshable);

        // 2) 非 400/401 的 invalid_grant（如代理误吐 403/500）不得误杀账号
        let err_403 = classify_refresh_error(403, body);
        assert_eq!(err_403.kind, UpstreamErrorKind::TemporarilyBlocked);
        let err_500 = classify_refresh_error(500, body);
        assert_eq!(err_500.kind, UpstreamErrorKind::ServerError);

        // 3) 大写 Refresh_Token_Reused 跨状态永久失效
        let reused = br#"{"error":{"code":"Refresh_Token_Reused"}}"#;
        let err_reused = classify_refresh_error(403, reused);
        assert_eq!(err_reused.kind, UpstreamErrorKind::TokenInvalid);
        assert!(err_reused.non_refreshable);

        // 4) Round 2 P2-2: 空白 top-level error 不得短路后续 /error/code 或顶层 code
        let blank_err = br#"{"error":"   ","code":"refresh_token_reused"}"#;
        let err_blank = classify_refresh_error(401, blank_err);
        assert_eq!(err_blank.kind, UpstreamErrorKind::TokenInvalid);
        assert!(err_blank.non_refreshable);

        // 5) Round 4 P2-2 + Round 5 P2-1: 顶层 type 回退 + 无状态码/402/403 大小写不敏感匹配 TOKEN_REVOKED / DEACTIVATED_WORKSPACE
        let payload_top_type: Value = serde_json::json!({"error": {"type": "  "}, "type": "TOKEN_REVOKED"});
        assert_eq!(error_type_str(&payload_top_type), "TOKEN_REVOKED");
        assert!(is_explicit_pre_generation_rejection_json(
            r#"{"type":"TOKEN_REVOKED","message":"revoked"}"#
        ));
        let guard = crate::guard::ProtocolGuard::new("0.178.0", false);
        let upper_body = br#"{"type":"TOKEN_REVOKED","message":"revoked"}"#;
        let first = classify_inference_error_with_guard(
            None,
            upper_body,
            gw_core::error::RequestDelivery::NotSubmitted,
            Some(&guard),
            "acct-up-1",
            "req-up-1",
        );
        assert_eq!(
            first.kind,
            UpstreamErrorKind::TokenInvalid,
            "Round 5 P2-1: 首个账号遇到无状态码大写 TOKEN_REVOKED 必须立即判为 TokenInvalid"
        );
        let tripped = classify_inference_error_with_guard(
            None,
            upper_body,
            gw_core::error::RequestDelivery::NotSubmitted,
            Some(&guard),
            "acct-up-2",
            "req-up-2",
        );
        assert_eq!(tripped.kind, UpstreamErrorKind::GuardBlocked);
        assert!(guard.is_tripped());

        let upper_403 = br#"{"error":{"type":"DEACTIVATED_WORKSPACE"}}"#;
        let err_403 = classify_inference_error(Some(403), upper_403);
        assert_eq!(err_403.kind, UpstreamErrorKind::TokenInvalid);
        assert!(err_403.non_refreshable);
    }
}
