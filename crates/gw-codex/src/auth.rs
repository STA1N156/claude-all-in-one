// 来源：openai/codex login/src/auth/manager.rs、login/src/oauth/client.rs，tag rust-v0.170.0。
// 已修改：刷新请求改为按账号代理调用 gw-codex native-tls HTTP 传输，凭据只通过 Account 回写。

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
    let started_at = std::time::Instant::now();
    tracing::info!(account = %account.account_id, reason = reason.as_str(), "codex 开始刷新令牌");
    let result = refresh_account_inner(account, config, reason).await;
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
) -> Result<Account, UpstreamError> {
    let refresh_token = account
        .extra_str("refresh_token")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(UpstreamErrorKind::TokenInvalid, "codex 缺少 refresh_token")
        })?;
    let transport = config.transport_for_account(account)?;
    let identity = identity_for(account);
    let body = serde_json::json!({
        "grant_type": "refresh_token",
        "client_id": CODEX_CLIENT_ID,
        "refresh_token": refresh_token,
        "refresh_reason": reason.as_str(),
    })
    .to_string();
    let headers = vec![
        ("content-type".to_owned(), "application/json".to_owned()),
        ("accept".to_owned(), "application/json".to_owned()),
        ("originator".to_owned(), identity.originator.clone()),
        ("user-agent".to_owned(), identity.user_agent()),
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
    let bytes = response.into_bytes().await.map_err(map_transport_error)?;
    if !(200..300).contains(&status) {
        return Err(classify_refresh_error(status, &bytes));
    }
    let payload: Value = serde_json::from_slice(&bytes).map_err(|error| {
        UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("刷新响应 JSON 无效：{error}"),
        )
    })?;
    apply_refresh_response(account, &payload)
}

pub fn apply_refresh_response(
    account: &Account,
    payload: &Value,
) -> Result<Account, UpstreamError> {
    let access_token = payload
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(UpstreamErrorKind::ServerError, "刷新响应缺少 access_token")
        })?;
    let refresh_token = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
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
    if let Some(id_token) = payload.get("id_token").and_then(Value::as_str) {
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
    Ok(updated)
}

fn error_payload(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

fn error_code(value: &Value) -> &str {
    value
        .pointer("/error/code")
        .or_else(|| value.pointer("/response/error/code"))
        .or_else(|| value.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn is_cloudflare_challenge(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    text.contains("cf-ray")
        || text.contains("just a moment")
        || text.contains("cloudflare")
        || text.contains("<html")
}

pub fn classify_refresh_error(status: u16, body: &[u8]) -> UpstreamError {
    let text = String::from_utf8_lossy(body);
    let payload = error_payload(body);
    let code = error_code(&payload);
    if matches!(
        code,
        "refresh_token_expired" | "refresh_token_reused" | "refresh_token_invalidated"
    ) {
        return UpstreamError::new(
            UpstreamErrorKind::TokenInvalid,
            format!("Codex refresh token 永久失效（{code}）：{text}"),
        );
    }
    match status {
        403 if is_cloudflare_challenge(body) => UpstreamError::new(
            UpstreamErrorKind::TemporarilyBlocked,
            format!("OAuth 刷新遇到 Cloudflare 挑战：{text}"),
        )
        .with_status(status),
        401 | 403 => UpstreamError::new(
            UpstreamErrorKind::TokenInvalid,
            format!("OAuth 刷新鉴权失败：{text}"),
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

pub fn classify_inference_error(status: Option<u16>, body: &[u8]) -> UpstreamError {
    let text = String::from_utf8_lossy(body).into_owned();
    let status = status.or_else(|| crate::transport::stream::structured_error_status(&text));
    let payload = error_payload(body);
    let code = error_code(&payload);
    let error_type = payload
        .pointer("/error/type")
        .or_else(|| value_type(&payload))
        .and_then(Value::as_str)
        .unwrap_or("");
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
    match status {
        Some(401) => UpstreamError::new(UpstreamErrorKind::TokenInvalid, text).with_status(401),
        // 2026-11-26:工作区停用实际回的是 402 Payment Required(`deactivated_workspace`),
        // 原先只认 403,402 落到下面的兜底被判 Network —— 不禁号,6 个死号 18 小时里每号
        // 白失败 140 多次。按错误码判,402/403 都算永久不可用。
        Some(status @ (402 | 403))
            if matches!(
                code,
                "deactivated_workspace" | "account_deactivated" | "account_suspended"
            ) =>
        {
            UpstreamError::new(
                UpstreamErrorKind::TokenInvalid,
                format!("Codex 账号或工作区永久不可用（{code}）：{text}"),
            )
            .with_status(status)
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

fn value_type(value: &Value) -> Option<&Value> {
    value.pointer("/response/error/type")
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
        TransportError::UpstreamStatus { status, message } => {
            classify_inference_error(Some(status), message.as_bytes())
        }
        TransportError::UpstreamEvent { status, body } => {
            classify_inference_error(status, body.as_bytes())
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

pub fn jwt_expires_at(token: &str) -> Option<String> {
    let claims = jwt_claims(token)?;
    let exp = claims.get("exp")?.as_i64()?;
    Some(format_unix_utc(exp))
}

pub fn jwt_email(token: &str) -> Option<String> {
    jwt_claims(token)?
        .get("email")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

fn jwt_claims(token: &str) -> Option<Map<String, Value>> {
    let payload = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&decoded).ok()?
}

fn identity_for(account: &Account) -> CodexIdentity {
    CodexIdentity::from_extra(&account.extra.clone().into_iter().collect())
        .unwrap_or_else(|_| CodexIdentity::generate(&account.account_id))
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
        assert_eq!(
            classify_refresh_error(403, br#"{"error":"access_denied"}"#).kind,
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
    }
}
