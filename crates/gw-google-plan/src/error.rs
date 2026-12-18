//! Google `:createPerUserQuota` HTTP 与流内错误精准分类。
//!
//! 关键区分（H4 / H7 / M5 / S3 / Phase 3.3）：
//! - `401` → `TokenInvalid`（触发 Worker 1 次单飞刷新重试）；
//! - `403` kill-switch（`SERVICE_DISABLED` / `oauth client is not authorized`）及账号封禁/违约
//!   （`ACCOUNT_SUSPENDED` / `USER_SUSPENDED` / `TOS_VIOLATION` 等）→ `TemporarilyBlocked` + `AccountIssue::Suspended`
//!   （触发独立 3P 号池熔断，不反打 DPoP 刷新，不把毒性请求扩散到健康号）；
//! - `403` 权限/范围/资格不足（`ACCESS_TOKEN_SCOPE_INSUFFICIENT` / `PERMISSION_DENIED` 等）→ `TemporarilyBlocked`
//!   （无 `AccountIssue`，不反打无意义的 DPoP 刷新，不熔断整池）；
//! - `402` → `QuotaExhausted`（无重置时间，直接停用单号，不触发无意义 AT 刷新重放，不熔断整池）；
//! - `MISSING_THOUGHT_SIGNATURE` → `BadRequest`（绝不误归 `SignatureInvalid`，避免阻断回退或误封正常工具会话）；
//! - `MODEL_ARMOR` → 归一为中性类别 `"SAFETY"`；
//! - `429` 三路精确拆分 + 突发默认冷却施加 ±25% 随机抖动（消除 `15s` 踩点特征）；月度/周期额度耗尽仅在上游显式返回重置时长（`>= 300s`）时设置 `quota_resets_at`，无重置时间时直接 `QuotaExhausted`（不伪造 6h 短冷却）。

use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gw_core::error::{AccountIssue, RequestDelivery, UpstreamError, UpstreamErrorKind};
use regex::Regex;
use reqwest::header::HeaderMap;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::Value;

use crate::guard::{DriftInspection, ProtocolGuard};

#[derive(Debug, Default)]
struct ParsedGoogleError {
    message: String,
    reason: Option<String>,
    quota_ids: Vec<String>,
    quota_values: Vec<String>,
    retry_delay_secs: Option<u64>,
}

/// 对默认冷却时长施加 ±25% CSPRNG 随机抖动（`[0.75 * base, 1.25 * base]`），
/// 消除 `15s` / 断流重连的机械踩点特征。
pub fn jitter_duration_25pct(base: Duration) -> Duration {
    let base_ms = base.as_millis() as u64;
    if base_ms == 0 {
        return Duration::ZERO;
    }
    let mut buf = [0u8; 8];
    let rand_u64 = if SystemRandom::new().fill(&mut buf).is_ok() {
        u64::from_le_bytes(buf)
    } else {
        0
    };
    let permille = 750 + (rand_u64 % 501); // 750..=1250
    let jittered_ms = ((base_ms as u128 * permille as u128) / 1000).max(1) as u64;
    Duration::from_millis(jittered_ms)
}

/// 分类上游非 2xx HTTP 响应。
pub fn classify_http_error(
    status: u16,
    headers: &HeaderMap,
    raw_body: &str,
    delivery: RequestDelivery,
) -> UpstreamError {
    classify_http_error_for_account(status, headers, raw_body, delivery, None, "")
}

/// 分类上游非 2xx HTTP 响应，并在提供 [`ProtocolGuard`] 时检测协议/客户端漂移信号。
pub fn classify_http_error_with_guard(
    status: u16,
    headers: &HeaderMap,
    raw_body: &str,
    delivery: RequestDelivery,
    guard: Option<&ProtocolGuard>,
) -> UpstreamError {
    classify_http_error_for_account(status, headers, raw_body, delivery, guard, "")
}

/// 同 [`classify_http_error_with_guard`]，携带 `account_id` 供 `ProtocolGuard` 执行多号滑动阈值判定。
pub fn classify_http_error_for_account(
    status: u16,
    headers: &HeaderMap,
    raw_body: &str,
    delivery: RequestDelivery,
    guard: Option<&ProtocolGuard>,
    account_id: &str,
) -> UpstreamError {
    classify_http_error_for_request(status, headers, raw_body, delivery, guard, account_id, "")
}

/// 同 [`classify_http_error_for_account`]，同时携带 `request_key` 防止同一逻辑请求自动跨号重试触发全局守卫（H6）。
pub fn classify_http_error_for_request(
    status: u16,
    headers: &HeaderMap,
    raw_body: &str,
    delivery: RequestDelivery,
    guard: Option<&ProtocolGuard>,
    account_id: &str,
    request_key: &str,
) -> UpstreamError {
    // HTTP 502/504 表示上游网关异常或超时，请求可能已被收到并执行，绝不能标记为 NotSubmitted 触发透明重放。
    let delivery = if matches!(status, 502 | 504) && delivery == RequestDelivery::NotSubmitted {
        RequestDelivery::Unknown
    } else {
        delivery
    };

    let parsed = parse_error_body(raw_body);
    let header_retry = parse_retry_after_header(headers);
    let msg_retry = parse_retry_from_message(&parsed.message);
    let retry_secs = header_retry
        .or(parsed.retry_delay_secs)
        .or(msg_retry)
        .unwrap_or(0);

    let msg_lower = parsed.message.to_ascii_lowercase();
    let reason_upper = parsed
        .reason
        .as_deref()
        .unwrap_or("")
        .to_ascii_uppercase();
    let diag = format!(
        "google-plan HTTP {status}: {}{}",
        if parsed.message.is_empty() {
            truncate(raw_body.trim(), 240)
        } else {
            truncate(&parsed.message, 240)
        },
        parsed
            .reason
            .as_deref()
            .map(|r| format!(" [{r}]"))
            .unwrap_or_default()
    );

    // 403 合作方 kill switch 或明确账号封禁/违约（H4 / H5）均触发 GooglePlan 独立熔断器（AccountIssue::Suspended），
    // 且返回 TemporarilyBlocked 杜绝 worker 反打 DPoP 刷新或把毒性请求扩散到健康号。
    if status == 403 && is_403_kill_switch_or_suspension(&reason_upper, &msg_lower) {
        return UpstreamError::new(UpstreamErrorKind::TemporarilyBlocked, diag)
            .with_status(403)
            .with_delivery(delivery)
            .with_account_issue(AccountIssue::Suspended);
    }

    let mut below_threshold_drift = false;
    if let Some(g) = guard {
        match g.inspect_http_error_for_request(
            account_id,
            request_key,
            status,
            parsed.reason.as_deref(),
            &parsed.message,
            delivery,
        ) {
            DriftInspection::Tripped(guard_err) => return guard_err,
            DriftInspection::BelowThreshold => below_threshold_drift = true,
            DriftInspection::None => {}
        }
    }

    match status {
        401 => UpstreamError::new(UpstreamErrorKind::TokenInvalid, diag)
            .with_status(401)
            .with_delivery(delivery),

        400 => {
            if msg_lower.contains("not supported for per-user quota")
                || msg_lower.contains("isn't supported for this request")
                || msg_lower.contains("aren't supported for this request")
            {
                return UpstreamError::bad_request_with_hint(
                    diag,
                    "当前通道不支持该模型或请求参数",
                )
                .with_status(400)
                .with_delivery(delivery);
            }
            if msg_lower.contains("location is not supported")
                || msg_lower.contains("not available in your current location")
            {
                return UpstreamError::new(UpstreamErrorKind::TemporarilyBlocked, diag)
                    .with_status(400)
                    .with_delivery(delivery);
            }
            // H7 + M5：缺失 thought_signature 是正常工具会话缺签，绝不能错归 SignatureInvalid（否则触发会话永久封禁）；
            // 仅当上游明确报签名被篡改/无效/校验失败（且非 missing）时才归为 SignatureInvalid。
            if is_tampered_thought_signature_msg(&msg_lower) {
                return UpstreamError::new(UpstreamErrorKind::SignatureInvalid, diag)
                    .with_status(400)
                    .with_delivery(delivery);
            }
            UpstreamError::new(UpstreamErrorKind::BadRequest, diag)
                .with_status(400)
                .with_delivery(delivery)
        }

        // H4: 402（未订阅/无 Ultra 资格/账单停用）：直接停用单号，绝不反打无意义 AT 刷新重放，也不熔断整池。
        402 => UpstreamError::new(UpstreamErrorKind::QuotaExhausted, diag)
            .with_status(402)
            .with_delivery(delivery),

        // H4: 非封禁/非 kill-switch 的 403（scope 不足 / PERMISSION_DENIED / 账号无资格）：
        // 标记单号 TemporarilyBlocked（无 AccountIssue），禁止反打无意义 DPoP AT 刷新重放，且不熔断整池。
        403 => UpstreamError::new(UpstreamErrorKind::TemporarilyBlocked, diag)
            .with_status(403)
            .with_delivery(delivery),

        404 => {
            if msg_lower.contains("model") {
                return UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, diag)
                    .with_status(404)
                    .with_delivery(delivery);
            }
            // H6: 低于多号阈值的路由移除/HTML 404 返回不可切号的 TemporarilyBlocked（无 AccountIssue），
            // 防止同一逻辑请求在单次调用内自动换号重试把第 2 个号一并计入而触发全局守卫。
            let kind = if below_threshold_drift {
                UpstreamErrorKind::TemporarilyBlocked
            } else {
                UpstreamErrorKind::Other
            };
            UpstreamError::new(kind, diag)
                .with_status(404)
                .with_delivery(delivery)
        }

        // H6: 405/410/426 未达全局锁存阈值前同样返回不可切号的 TemporarilyBlocked（无 AccountIssue），
        // 防止单请求跨号重试自触全局守卫，同时不误触发 3P 熔断器。
        405 | 410 | 426 => UpstreamError::new(UpstreamErrorKind::TemporarilyBlocked, diag)
            .with_status(status)
            .with_delivery(delivery),

        429 => classify_429(&parsed, retry_secs, diag, delivery),

        503 | 504 => UpstreamError::new(UpstreamErrorKind::Overloaded, diag)
            .with_status(status)
            .with_delivery(delivery),

        500..=599 => UpstreamError::new(UpstreamErrorKind::ServerError, diag)
            .with_status(status)
            .with_delivery(delivery),

        _ => UpstreamError::new(UpstreamErrorKind::Other, diag)
            .with_status(status)
            .with_delivery(delivery),
    }
}

fn is_403_kill_switch_or_suspension(reason_upper: &str, msg_lower: &str) -> bool {
    let is_kill_switch = reason_upper.contains("SERVICE_DISABLED")
        || msg_lower.contains("serviceusage")
        || msg_lower.contains("oauth client is not authorized")
        || msg_lower.contains("client is not authorized");

    // H5: 仅匹配明确的结构化封禁/违约 reason，不再匹配宽泛子串如裸 "terms of service" / "policy violation"，
    // 防止普通权限提示（"acceptance of the Terms of Service is required"）或内容拒答误触全池熔断。
    let is_suspension_reason = matches!(
        reason_upper,
        "ACCOUNT_SUSPENDED"
            | "USER_SUSPENDED"
            | "ACCOUNT_DISABLED"
            | "USER_DISABLED"
            | "TOS_VIOLATION"
            | "TERMS_OF_SERVICE_VIOLATION"
            | "ACCOUNT_BANNED"
            | "ACCOUNT_TERMINATED"
            | "ACCOUNT_ABUSE"
            | "USER_ABUSE"
            | "SUSPENDED"
    ) || reason_upper.contains("ACCOUNT_SUSPENDED")
        || reason_upper.contains("USER_SUSPENDED")
        || reason_upper.contains("TOS_VIOLATION");

    let is_suspension_msg = msg_lower.contains("account has been suspended")
        || msg_lower.contains("account is suspended")
        || msg_lower.contains("account suspended")
        || msg_lower.contains("user has been suspended")
        || msg_lower.contains("user is suspended")
        || msg_lower.contains("user suspended")
        || msg_lower.contains("account has been disabled")
        || msg_lower.contains("account is disabled")
        || msg_lower.contains("account banned")
        || msg_lower.contains("account has been banned")
        || msg_lower.contains("account is banned")
        || msg_lower.contains("account terminated")
        || msg_lower.contains("account has been terminated");

    is_kill_switch || is_suspension_reason || is_suspension_msg
}

fn is_tampered_thought_signature_msg(msg_lower: &str) -> bool {
    let mentions_sig =
        msg_lower.contains("thought signature") || msg_lower.contains("thought_signature");
    if !mentions_sig {
        return false;
    }
    if msg_lower.contains("missing_thought_signature")
        || msg_lower.contains("missing thought signature")
        || msg_lower.contains("missing a thought_signature")
        || msg_lower.contains("missing a thought signature")
        || msg_lower.contains("thought signature is missing")
        || msg_lower.contains("thought_signature is missing")
    {
        return false;
    }
    msg_lower.contains("invalid")
        || msg_lower.contains("corrupt")
        || msg_lower.contains("malformed")
        || msg_lower.contains("tamper")
        || msg_lower.contains("mismatch")
        || msg_lower.contains("verification failed")
        || msg_lower.contains("failed to verify")
}

/// 分类流内 `event_type == "error"` 或 `interaction.completed` 的 `errors[]`。
pub fn classify_stream_error(code: Option<&str>, message: &str) -> UpstreamError {
    let norm_code = code
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase()
        .replace('-', "_");
    let diag = format!(
        "google-plan stream error{}: {}",
        if norm_code.is_empty() {
            String::new()
        } else {
            format!(" [{norm_code}]")
        },
        truncate(message, 240)
    );

    match norm_code.as_str() {
        // S3: MODEL_ARMOR 归一为中性类别 "SAFETY"，避免对外暴露 Google 内部审核产品名
        "MODEL_ARMOR" => UpstreamError::content_filtered("SAFETY", message)
            .with_delivery(RequestDelivery::Submitted),

        "CONTENT_BLOCKED"
        | "SAFETY"
        | "RECITATION"
        | "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "LANGUAGE"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT"
        | "IMAGE_RECITATION" => UpstreamError::content_filtered(&norm_code, message)
            .with_delivery(RequestDelivery::Submitted),

        // H7 + M5: 绝不将 MISSING_THOUGHT_SIGNATURE 归为 SignatureInvalid！
        "MISSING_THOUGHT_SIGNATURE" => UpstreamError::new(UpstreamErrorKind::BadRequest, diag)
            .with_delivery(RequestDelivery::Submitted),

        "INVALID_THOUGHT_SIGNATURE" | "THINKING_SIGNATURE_INVALID" => {
            UpstreamError::new(UpstreamErrorKind::SignatureInvalid, diag)
                .with_delivery(RequestDelivery::Submitted)
        }

        // M5: 流内 INVALID_ARGUMENT / FAILED_PRECONDITION / OUT_OF_RANGE 不应落入 ServerError 误伤健康度
        "INVALID_ARGUMENT"
        | "FAILED_PRECONDITION"
        | "OUT_OF_RANGE"
        | "TOO_MANY_TOOL_CALLS"
        | "NO_IMAGE" => UpstreamError::new(UpstreamErrorKind::BadRequest, diag)
            .with_delivery(RequestDelivery::Submitted),

        // M5: 流内 PERMISSION_DENIED 区分封禁/kill-switch 与单号权限不足，不误伤为 ServerError
        "PERMISSION_DENIED" => {
            let msg_lower = message.to_ascii_lowercase();
            let err = UpstreamError::new(UpstreamErrorKind::TemporarilyBlocked, diag)
                .with_delivery(RequestDelivery::Submitted);
            if is_403_kill_switch_or_suspension("", &msg_lower) {
                err.with_account_issue(AccountIssue::Suspended)
            } else {
                err
            }
        }

        "UNAUTHENTICATED" => UpstreamError::new(UpstreamErrorKind::TokenInvalid, diag)
            .with_delivery(RequestDelivery::Submitted),

        // M5: 流内 RESOURCE_EXHAUSTED 复用月/日/周耗尽与零限额识别逻辑
        "RESOURCE_EXHAUSTED" => {
            let parsed = ParsedGoogleError {
                message: message.to_string(),
                ..Default::default()
            };
            let retry_secs = parse_retry_from_message(message).unwrap_or(0);
            let mut err = classify_429(&parsed, retry_secs, diag, RequestDelivery::Submitted);
            // 流内事件非 HTTP 429 响应，清除虚拟 status_code 以保持语义一致
            err.status_code = None;
            err
        }

        "OVERLOADED" | "UNAVAILABLE" => UpstreamError::new(UpstreamErrorKind::Overloaded, diag)
            .with_delivery(RequestDelivery::Submitted),

        "MALFORMED_FUNCTION_CALL"
        | "MALFORMED_TOOL_CALL"
        | "UNEXPECTED_TOOL_CALL"
        | "MALFORMED_RESPONSE" => UpstreamError::new(UpstreamErrorKind::ServerError, diag)
            .with_delivery(RequestDelivery::Submitted),

        _ => UpstreamError::new(UpstreamErrorKind::ServerError, diag)
            .with_delivery(RequestDelivery::Submitted),
    }
}

fn is_allowance_quota_id(qid: &str) -> bool {
    let q = qid.to_ascii_lowercase();
    q.contains("month")
        || q.contains("per30days")
        || q.contains("30-day")
        || q.contains("30_day")
        || q.contains("30day")
        || q.contains("week")
        || q.contains("perday")
        || q.contains("per_day")
        || q.contains("daily")
        || q.contains("monthly")
        || q.contains("weekly")
}

fn classify_429(
    parsed: &ParsedGoogleError,
    retry_secs: u64,
    diag: String,
    delivery: RequestDelivery,
) -> UpstreamError {
    let msg = parsed.message.as_str();
    let msg_lower = msg.to_ascii_lowercase();

    let is_allowance_quota_id = parsed
        .quota_ids
        .iter()
        .any(|qid| is_allowance_quota_id(qid));
    let has_zero_quota_val = parsed.quota_values.iter().any(|qv| qv.trim() == "0");
    let is_allowance_msg = allowance_msg_re().is_match(msg)
        || (msg_lower.contains("quota")
            && (msg_lower.contains("monthly")
                || msg_lower.contains("weekly")
                || msg_lower.contains("daily")
                || msg_lower.contains("30-day")
                || msg_lower.contains("30 day")));
    let sanitized_limit = sanitized_limit_re()
        .captures(msg)
        .map(|caps| caps.get(1).map(|m| m.as_str().to_string()));
    let upgrade_only = msg_lower.contains("please upgrade your tier")
        && !msg_lower.contains("please retry in")
        && retry_secs == 0;

    // 1. 零限额 / 未开通该模型（不伤账号健康度）
    if matches!(sanitized_limit.as_ref(), Some(Some(v)) if v == "0")
        || (!is_allowance_msg && (has_zero_quota_val || upgrade_only))
    {
        return UpstreamError::new(UpstreamErrorKind::ModelNotAvailable, diag)
            .with_status(429)
            .with_delivery(delivery);
    }

    // 2. 1 分钟突发限流（可重试 / 短冷却；缺显式 retry_secs 时对默认 15s 施加 ±25% 抖动）
    if !is_allowance_msg && sanitized_limit.is_none() && !is_allowance_quota_id && retry_secs < 300
    {
        let wait = if retry_secs > 0 {
            Duration::from_secs(retry_secs)
        } else {
            jitter_duration_25pct(Duration::from_secs(15))
        };
        let mut err = UpstreamError::new(UpstreamErrorKind::RateLimited, diag)
            .with_status(429)
            .with_delivery(delivery);
        err.quota_retry_after = Some(wait);
        return err;
    }

    // 3. 月度 / 周度 / 日度共享额度耗尽 → QuotaExhausted（切到其他有额度账号）
    // 仅当上游显式给出 >= 5 分钟的重置时长（Retry-After / retryDelay）时才设置 `quota_resets_at`
    // 走定时 `QuotaWindow` 自动恢复；像 Google AI Ultra 3P 月度池耗尽这类不带重置时间的 429，
    // 保持 `quota_resets_at = None`，直接进入 `QuotaExhausted`（与 HTTP 402 同口径），
    // 不再伪造 6h 冷却误导为短窗口或每 6h 唤醒重复撞 429。
    let mut err = UpstreamError::new(UpstreamErrorKind::QuotaExhausted, diag)
        .with_status(429)
        .with_delivery(delivery);
    if retry_secs >= 300 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let delta = i64::try_from(retry_secs).unwrap_or(i64::MAX);
        err = err.with_quota_resets_at(now.saturating_add(delta));
        err.quota_retry_after = Some(Duration::from_secs(retry_secs));
    }
    err
}

/// 解析 Google 错误体：支持单对象、数组 `[{ "error": ... }]`、以及 SSE `data: {...}` 形态。
fn parse_error_body(raw: &str) -> ParsedGoogleError {
    let trimmed = raw.trim();
    let candidate = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        trimmed
    } else {
        trimmed
            .lines()
            .find_map(|line| {
                let l = line.trim();
                l.strip_prefix("data:").map(str::trim)
            })
            .unwrap_or(trimmed)
    };

    let Ok(val) = serde_json::from_str::<Value>(candidate) else {
        return ParsedGoogleError {
            message: trimmed.to_string(),
            ..Default::default()
        };
    };

    let root = match &val {
        Value::Array(arr) => arr.first().unwrap_or(&val),
        _ => &val,
    };
    let err_obj = root.get("error").unwrap_or(root);

    let mut out = ParsedGoogleError::default();
    if let Some(s) = err_obj.as_str() {
        out.message = s.to_string();
        return out;
    }
    if let Some(m) = err_obj.get("message").and_then(Value::as_str) {
        out.message = m.to_string();
    }
    if let Some(details) = err_obj.get("details").and_then(Value::as_array) {
        for d in details {
            let ty = d.get("@type").and_then(Value::as_str).unwrap_or("");
            if ty.contains("ErrorInfo") {
                if out.reason.is_none() {
                    out.reason = d.get("reason").and_then(Value::as_str).map(str::to_string);
                }
            } else if ty.contains("QuotaFailure") {
                if let Some(violations) = d.get("violations").and_then(Value::as_array) {
                    for v in violations {
                        if let Some(qid) = v
                            .get("quotaId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            out.quota_ids.push(qid.to_string());
                        }
                        let qval = match v.get("quotaValue") {
                            Some(Value::String(s)) => Some(s.clone()),
                            Some(Value::Number(n)) => Some(n.to_string()),
                            _ => None,
                        };
                        if let Some(qv) = qval {
                            out.quota_values.push(qv);
                        }
                    }
                }
            } else if ty.contains("RetryInfo") && out.retry_delay_secs.is_none() {
                if let Some(delay) = d.get("retryDelay").and_then(Value::as_str) {
                    out.retry_delay_secs = parse_google_duration_secs(delay);
                }
            }
        }
    }
    out
}

fn parse_retry_after_header(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<f64>() {
        if secs.is_finite() && secs > 0.0 {
            return Some((secs.ceil() as u64).max(1));
        }
        return None;
    }
    if let Some(ts) = parse_http_date_unix(raw) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if ts > now {
            return Some((ts - now) as u64);
        }
    }
    None
}

fn parse_retry_from_message(msg: &str) -> Option<u64> {
    let caps = retry_in_re().captures(msg)?;
    parse_google_duration_secs(caps.get(1)?.as_str())
}

/// 解析 `"500ms"` / `"15s"` / `"1.5s"` / `"1h2m3s"` / `"2m30s"` 为向上取整秒数（>= 1s）。
pub(crate) fn parse_google_duration_secs(raw: &str) -> Option<u64> {
    let mut total = 0.0f64;
    let mut matched = false;
    for caps in duration_part_re().captures_iter(raw.trim()) {
        let val: f64 = caps.get(1)?.as_str().parse().ok()?;
        let unit = caps.get(2)?.as_str().to_ascii_lowercase();
        let mult = match unit.as_str() {
            "ms" => 0.001,
            "h" => 3600.0,
            "m" => 60.0,
            "s" => 1.0,
            _ => continue,
        };
        total += val * mult;
        matched = true;
    }
    if matched && total.is_finite() && total > 0.0 {
        Some((total.ceil() as u64).max(1))
    } else {
        None
    }
}

/// 解析 IMF-fixdate HTTP `Date` 头（如 `Fri, 11 Dec 2026 13:04:13 GMT`）为 Unix 秒。
pub fn parse_http_date_unix(raw: &str) -> Option<i64> {
    let rest = raw
        .trim()
        .split_once(',')
        .map(|(_, r)| r.trim())
        .unwrap_or(raw.trim());
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month: i64 = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let hms: Vec<&str> = parts[3].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: i64 = hms[0].parse().ok()?;
    let min: i64 = hms[1].parse().ok()?;
    let sec: i64 = hms[2].parse().ok()?;
    if !(1970..=9999).contains(&year)
        || !(1..=days_in_month(year, month)).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + min * 60 + sec)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant civil-to-days（1970-01-01 = 0）。
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn allowance_msg_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)reached (?:your (?:monthly|weekly|daily|30[\s-]?day)|today's|this week's|this month's) .*?(?:allowance|limit|quota)",
        )
        .unwrap()
    })
}

fn sanitized_limit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)rate limit exceeded(?: for model \S+)? \((?:limit: (\d+) )?(?:tokens|requests|usage|allowance) per (?:month|week|day|30[\s-]?days?)\)",
        )
        .unwrap()
    })
}

fn retry_in_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)retry in ((?:\d+(?:\.\d+)?(?:ms|[hms]))+)").unwrap())
}

fn duration_part_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(\d+(?:\.\d+)?)(ms|[hms])").unwrap())
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn split_429_burst_vs_monthly_weekly_daily_30day_vs_zero_limit() {
        let empty = HeaderMap::new();

        // 1) 1 分钟突发限速（显式 Retry-After 保留）
        let mut h = HeaderMap::new();
        h.insert("retry-after", HeaderValue::from_static("18"));
        let burst = classify_http_error(
            429,
            &h,
            r#"{"error":{"code":429,"message":"Resource exhausted, please retry in 18s"}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(burst.kind, UpstreamErrorKind::RateLimited);
        assert_eq!(burst.quota_retry_after, Some(Duration::from_secs(18)));

        // 1b) 无显式 Retry-After 时默认冷却在 15s ± 25% 区间内
        let burst_default = classify_http_error(
            429,
            &empty,
            r#"{"error":{"code":429,"message":"Resource exhausted"}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(burst_default.kind, UpstreamErrorKind::RateLimited);
        let d = burst_default.quota_retry_after.unwrap();
        assert!(
            d >= Duration::from_millis(11_250) && d <= Duration::from_millis(18_750),
            "default burst cooldown must be 15s ± 25%, got: {d:?}"
        );

        // 2) 月度 / 周度 / 日度 / 30-day 限额耗尽：无上游 Retry-After 时不伪造 6h 窗口冷却
        for msg in [
            "You've reached your monthly Google AI Ultra allowance in third-party apps. Switch to a Gemini API key (https://aistudio.google.com/apikey) or wait for it to reset.",
            "You have reached your monthly usage allowance",
            "You have reached your weekly usage limit",
            "You have reached your daily quota",
            "You have reached your 30-day usage allowance",
            "Rate limit exceeded for model foo (limit: 5000 requests per week)",
            "Rate limit exceeded (usage per 30 days)",
        ] {
            let err = classify_http_error(
                429,
                &empty,
                &format!(r#"{{"error":{{"code":429,"message":"{msg}"}}}}"#),
                RequestDelivery::NotSubmitted,
            );
            assert_eq!(
                err.kind,
                UpstreamErrorKind::QuotaExhausted,
                "expected QuotaExhausted for: {msg}"
            );
            assert_eq!(
                err.quota_resets_at, None,
                "must NOT fabricate fake 6h quota_resets_at when upstream gives no reset time: {msg}"
            );
            assert_eq!(err.quota_retry_after, None);
        }

        // 2b) 上游显式返回 Retry-After >= 300s 时才写入真实 quota_resets_at 走 QuotaWindow
        let mut h_reset = HeaderMap::new();
        h_reset.insert("retry-after", HeaderValue::from_static("86400"));
        let monthly_with_reset = classify_http_error(
            429,
            &h_reset,
            r#"{"error":{"code":429,"message":"You've reached your monthly Google AI Ultra allowance in third-party apps."}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(monthly_with_reset.kind, UpstreamErrorKind::QuotaExhausted);
        assert!(monthly_with_reset.quota_resets_at.is_some());
        assert_eq!(
            monthly_with_reset.quota_retry_after,
            Some(Duration::from_secs(86_400))
        );

        // 3) quotaValue == "0" → ModelNotAvailable
        let zero = classify_http_error(
            429,
            &empty,
            r#"{"error":{"code":429,"message":"Rate limit exceeded for model foo","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"PerMinute","quotaValue":"0"}]}]}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(zero.kind, UpstreamErrorKind::ModelNotAvailable);
    }

    #[test]
    fn classify_403_kill_switch_suspension_vs_permission_and_402() {
        let empty = HeaderMap::new();
        let kill = classify_http_error(
            403,
            &empty,
            r#"[{"error":{"code":403,"message":"OAuth client is not authorized","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"SERVICE_DISABLED"}]}}]"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(kill.kind, UpstreamErrorKind::TemporarilyBlocked);
        assert_eq!(kill.account_issue, Some(AccountIssue::Suspended));

        // H4: Suspension / ban / TOS 403 -> TemporarilyBlocked + AccountIssue::Suspended
        for body in [
            r#"{"error":{"code":403,"message":"Forbidden","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"ACCOUNT_SUSPENDED"}]}}"#,
            r#"{"error":{"code":403,"message":"Forbidden","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"USER_SUSPENDED"}]}}"#,
            r#"{"error":{"code":403,"message":"Forbidden","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"TOS_VIOLATION"}]}}"#,
            r#"{"error":{"code":403,"message":"Your account has been suspended for Terms of Service violation"}}"#,
        ] {
            let err = classify_http_error(403, &empty, body, RequestDelivery::NotSubmitted);
            assert_eq!(err.kind, UpstreamErrorKind::TemporarilyBlocked, "body={body}");
            assert_eq!(err.account_issue, Some(AccountIssue::Suspended), "body={body}");
        }

        // H4 / H5: Ambiguous ToS/policy permission or content text MUST NOT attach AccountIssue::Suspended!
        for body in [
            r#"{"error":{"code":403,"message":"Access denied; acceptance of the Terms of Service is required"}}"#,
            r#"{"error":{"code":403,"message":"Request blocked due to policy violation"}}"#,
            r#"{"error":{"code":403,"message":"Insufficient scope","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}]}}"#,
            r#"{"error":{"code":403,"message":"Permission denied for this resource","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"PERMISSION_DENIED"}]}}"#,
        ] {
            let err = classify_http_error(403, &empty, body, RequestDelivery::NotSubmitted);
            assert_eq!(err.kind, UpstreamErrorKind::TemporarilyBlocked, "body={body}");
            assert_eq!(err.account_issue, None, "must not suspend pool on ambiguous 403: {body}");
        }
        // Stream PERMISSION_DENIED with ambiguous ToS/policy phrasing also stays single-account without Suspended
        for msg in [
            "Access denied; acceptance of the Terms of Service is required",
            "Content rejected due to policy violation",
        ] {
            let s_err = classify_stream_error(Some("PERMISSION_DENIED"), msg);
            assert_eq!(s_err.kind, UpstreamErrorKind::TemporarilyBlocked);
            assert_eq!(s_err.account_issue, None);
        }

        // H4: 402 -> QuotaExhausted without AccountIssue (no AT refresh replay!)
        let e402 = classify_http_error(
            402,
            &empty,
            r#"{"error":{"code":402,"message":"Payment required"}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(e402.kind, UpstreamErrorKind::QuotaExhausted);
        assert_eq!(e402.account_issue, None);
    }

    #[test]
    fn missing_thought_signature_never_maps_to_signature_invalid_while_tampered_does() {
        let empty = HeaderMap::new();
        for body in [
            r#"{"error":{"code":400,"message":"Function call is missing a thought_signature in functionCall parts"}}"#,
            r#"{"error":{"code":400,"message":"MISSING_THOUGHT_SIGNATURE: required for tool turn"}}"#,
        ] {
            let err = classify_http_error(400, &empty, body, RequestDelivery::NotSubmitted);
            assert_eq!(
                err.kind,
                UpstreamErrorKind::BadRequest,
                "missing thought signature must NOT map to SignatureInvalid: {body}"
            );
        }
        assert_eq!(
            classify_stream_error(Some("MISSING_THOUGHT_SIGNATURE"), "missing sig").kind,
            UpstreamErrorKind::BadRequest
        );

        let tampered = classify_http_error(
            400,
            &empty,
            r#"{"error":{"code":400,"message":"Invalid thought signature: verification failed"}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(tampered.kind, UpstreamErrorKind::SignatureInvalid);
    }

    #[test]
    fn stream_error_handles_model_armor_monthly_exhausted_invalid_arg_and_permission_denied() {
        // S3: MODEL_ARMOR normalized to neutral SAFETY category
        let armor = classify_stream_error(Some("MODEL_ARMOR"), "Policy triggered");
        assert_eq!(armor.kind, UpstreamErrorKind::ContentFiltered);
        let client_msg = armor.client_message();
        assert!(
            client_msg.contains("SAFETY"),
            "MODEL_ARMOR must normalize to SAFETY: {client_msg}"
        );
        assert!(
            !client_msg.to_ascii_uppercase().contains("MODEL_ARMOR"),
            "client_message must not leak MODEL_ARMOR: {client_msg}"
        );

        // M5: In-stream RESOURCE_EXHAUSTED detects monthly/daily/weekly exhaustion (no fake reset window)
        let stream_monthly = classify_stream_error(
            Some("RESOURCE_EXHAUSTED"),
            "You have reached your monthly usage allowance",
        );
        assert_eq!(stream_monthly.kind, UpstreamErrorKind::QuotaExhausted);
        assert_eq!(stream_monthly.quota_resets_at, None);

        let stream_burst = classify_stream_error(Some("RESOURCE_EXHAUSTED"), "busy");
        assert_eq!(stream_burst.kind, UpstreamErrorKind::RateLimited);

        // M5: In-stream INVALID_ARGUMENT & PERMISSION_DENIED
        assert_eq!(
            classify_stream_error(Some("INVALID_ARGUMENT"), "bad schema").kind,
            UpstreamErrorKind::BadRequest
        );
        let perm = classify_stream_error(Some("PERMISSION_DENIED"), "not allowed");
        assert_eq!(perm.kind, UpstreamErrorKind::TemporarilyBlocked);
        assert_eq!(perm.account_issue, None);

        let perm_susp =
            classify_stream_error(Some("PERMISSION_DENIED"), "account has been suspended");
        assert_eq!(perm_susp.kind, UpstreamErrorKind::TemporarilyBlocked);
        assert_eq!(perm_susp.account_issue, Some(AccountIssue::Suspended));
    }

    #[test]
    fn jitter_duration_25pct_stays_within_bounds_and_varies() {
        let base = Duration::from_secs(60);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            let d = jitter_duration_25pct(base);
            assert!(d >= Duration::from_secs(45) && d <= Duration::from_secs(75));
            seen.insert(d.as_millis());
        }
        assert!(seen.len() > 10, "jitter should vary across calls");
    }

    #[test]
    fn parse_http_date_imf_fixdate() {
        assert_eq!(
            parse_http_date_unix("Fri, 11 Dec 2026 13:04:13 GMT"),
            Some(1_796_994_253)
        );
    }

    #[test]
    fn ms_duration_never_parses_as_minutes() {
        assert_eq!(parse_google_duration_secs("500ms"), Some(1));
        assert_eq!(parse_google_duration_secs("1ms"), Some(1));
        assert_eq!(parse_google_duration_secs("1500ms"), Some(2));
        assert_eq!(parse_google_duration_secs("1m500ms"), Some(61));
        assert_eq!(parse_retry_from_message("Please retry in 500ms."), Some(1));

        let empty = HeaderMap::new();
        let err = classify_http_error(
            429,
            &empty,
            r#"{"error":{"code":429,"message":"Resource exhausted, please retry in 500ms"}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(err.kind, UpstreamErrorKind::RateLimited);
        assert_eq!(err.quota_retry_after, Some(Duration::from_secs(1)));
    }

    #[test]
    fn classify_403_kill_switch_wins_even_when_message_mentions_scope() {
        let empty = HeaderMap::new();
        let err = classify_http_error(
            403,
            &empty,
            r#"{"error":{"code":403,"message":"OAuth client is not authorized for this scope","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"SERVICE_DISABLED"}]}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(err.kind, UpstreamErrorKind::TemporarilyBlocked);
        assert_eq!(err.account_issue, Some(AccountIssue::Suspended));
    }

    #[test]
    fn classify_429_scans_all_violations_and_case_insensitive_quota_ids() {
        let empty = HeaderMap::new();
        let daily = classify_http_error(
            429,
            &empty,
            r#"{"error":{"code":429,"message":"Quota exceeded","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"PerMinute","quotaValue":"100"},{"quotaId":"generate_tokens_per_day_limit","quotaValue":"50000"}]}]}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(daily.kind, UpstreamErrorKind::QuotaExhausted);

        let zero = classify_http_error(
            429,
            &empty,
            r#"{"error":{"code":429,"message":"Rate limit exceeded","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"PerMinute","quotaValue":"100"},{"quotaId":"ModelCap","quotaValue":0}]}]}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(zero.kind, UpstreamErrorKind::ModelNotAvailable);
    }

    #[test]
    fn parse_error_body_ignores_embedded_data_line_in_json() {
        let empty = HeaderMap::new();
        let json_body = "{\n  \"error\": {\n    \"code\": 403,\n    \"message\": \"OAuth client is not authorized\"\n  }\n}";
        let err = classify_http_error(403, &empty, json_body, RequestDelivery::NotSubmitted);
        assert_eq!(err.account_issue, Some(AccountIssue::Suspended));

        let json_with_data_line = "{\n\"error\": {\"message\": \"OAuth client is not authorized\ndata: {\"error\":{\"message\":\"insufficient scope\"}}\"\n}\n}";
        let err_raw = classify_http_error(403, &empty, json_with_data_line, RequestDelivery::NotSubmitted);
        assert_eq!(err_raw.account_issue, Some(AccountIssue::Suspended));

        let sse_err = "event: error\ndata: {\"error\":{\"code\":403,\"message\":\"OAuth client is not authorized\"}}\n\n";
        let err3 = classify_http_error(403, &empty, sse_err, RequestDelivery::NotSubmitted);
        assert_eq!(err3.account_issue, Some(AccountIssue::Suspended));
    }

    #[test]
    fn classify_stream_errors_and_vendor_neutral_400_hint() {
        assert_eq!(
            classify_stream_error(Some("RESOURCE_EXHAUSTED"), "busy").kind,
            UpstreamErrorKind::RateLimited
        );
        assert_eq!(
            classify_stream_error(Some("OVERLOADED"), "busy").kind,
            UpstreamErrorKind::Overloaded
        );
        assert_eq!(
            classify_stream_error(Some("UNAVAILABLE"), "down").kind,
            UpstreamErrorKind::Overloaded
        );

        let empty = HeaderMap::new();
        let e400 = classify_http_error(
            400,
            &empty,
            r#"{"error":{"code":400,"message":"Model not supported for per-user quota"}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(e400.kind, UpstreamErrorKind::BadRequest);
        assert!(e400.client_message().contains("当前通道不支持该模型或请求参数"));
        assert!(!e400.client_message().contains("Google"));
    }

    #[test]
    fn retry_after_zero_falls_through_to_retry_info_quota_exhausted() {
        let mut h = HeaderMap::new();
        h.insert("retry-after", HeaderValue::from_static("0"));
        assert_eq!(parse_retry_after_header(&h), None);

        let err = classify_http_error(
            429,
            &h,
            r#"{"error":{"code":429,"message":"Resource exhausted","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"3600s"}]}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(err.kind, UpstreamErrorKind::QuotaExhausted);
        assert_eq!(err.quota_retry_after, Some(Duration::from_secs(3600)));
        assert!(err.quota_resets_at.is_some());
    }

    #[test]
    fn parse_http_date_unix_rejects_out_of_range_years_and_invalid_dates() {
        assert_eq!(parse_http_date_unix("Wed, 31 Dec 1969 23:59:59 GMT"), None);
        assert_eq!(parse_http_date_unix("Thu, 01 Jan 0000 00:00:00 GMT"), None);
        assert_eq!(parse_http_date_unix("Sat, 01 Jan 10000 00:00:00 GMT"), None);
        assert_eq!(parse_http_date_unix("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(parse_http_date_unix("Mon, 30 Feb 2026 00:00:00 GMT"), None);
        assert_eq!(parse_http_date_unix("Thu, 31 Apr 2026 00:00:00 GMT"), None);
        assert_eq!(parse_http_date_unix("Sat, 29 Feb 2025 00:00:00 GMT"), None);
        assert_eq!(parse_http_date_unix("Mon, 29 Feb 2100 00:00:00 GMT"), None);
        assert!(parse_http_date_unix("Thu, 29 Feb 2024 00:00:00 GMT").is_some());
        assert!(parse_http_date_unix("Tue, 29 Feb 2000 00:00:00 GMT").is_some());
    }

    #[test]
    fn http_502_and_504_never_mark_not_submitted_while_503_preserves_hop0_not_submitted() {
        let empty = HeaderMap::new();
        for (code, expected_kind) in [
            (502u16, UpstreamErrorKind::ServerError),
            (504u16, UpstreamErrorKind::Overloaded),
        ] {
            let e_hop0 = classify_http_error(
                code,
                &empty,
                r#"{"error":{"message":"gateway"}}"#,
                RequestDelivery::NotSubmitted,
            );
            assert_eq!(e_hop0.kind, expected_kind);
            assert_eq!(e_hop0.delivery, RequestDelivery::Unknown);
            let e_cont = classify_http_error(
                code,
                &empty,
                r#"{"error":{"message":"gateway"}}"#,
                RequestDelivery::Submitted,
            );
            assert_eq!(e_cont.delivery, RequestDelivery::Submitted);
        }
        let e503_hop0 = classify_http_error(
            503,
            &empty,
            r#"{"error":{"code":503,"message":"Service unavailable"}}"#,
            RequestDelivery::NotSubmitted,
        );
        assert_eq!(e503_hop0.kind, UpstreamErrorKind::Overloaded);
        assert_eq!(e503_hop0.delivery, RequestDelivery::NotSubmitted);
    }

    #[test]
    fn http_404_405_410_require_multi_account_threshold_to_trip_guard() {
        let empty = HeaderMap::new();
        let g = ProtocolGuard::new("opencode/2.5.1", false);

        // Model 404 never trips even across multiple accounts
        for aid in ["acc-1", "acc-2", "acc-3"] {
            let m = classify_http_error_for_account(
                404,
                &empty,
                r#"{"error":{"code":404,"message":"models/gemini-4-neon is not found for API version v1beta"}}"#,
                RequestDelivery::NotSubmitted,
                Some(&g),
                aid,
            );
            assert_eq!(m.kind, UpstreamErrorKind::ModelNotAvailable);
            assert!(!g.is_tripped());
        }

        // Single account route 404 / HTML does NOT trip global guard!
        let r1 = classify_http_error_for_account(
            404,
            &empty,
            "<html><title>Error 404 (Not Found)</title></html>",
            RequestDelivery::NotSubmitted,
            Some(&g),
            "acc-1",
        );
        assert_ne!(r1.kind, UpstreamErrorKind::GuardBlocked);
        assert!(!g.is_tripped());

        // Second distinct account hitting route 404 DOES trip global guard!
        let r2 = classify_http_error_for_account(
            404,
            &empty,
            "The requested URL /v1beta/interactions:createPerUserQuota was not found on this server.",
            RequestDelivery::NotSubmitted,
            Some(&g),
            "acc-2",
        );
        assert_eq!(r2.kind, UpstreamErrorKind::GuardBlocked);
        assert!(g.is_tripped());

        // Same for 405, 410 & 426: below-threshold is non-switchable, same request_key retry never trips,
        // 2nd distinct account + 2nd distinct request DOES trip
        for (code, body) in [
            (405u16, "Method Not Allowed"),
            (410u16, "Gone"),
            (426u16, "Upgrade Required"),
        ] {
            let gx = ProtocolGuard::new("opencode/2.5.1", false);
            let e1 = classify_http_error_for_request(
                code,
                &empty,
                body,
                RequestDelivery::NotSubmitted,
                Some(&gx),
                "acc-a",
                "req-1",
            );
            assert_ne!(e1.kind, UpstreamErrorKind::GuardBlocked);
            assert!(
                !e1.kind.worth_switching_account(),
                "below-threshold HTTP {code} must not trigger switch-account retry"
            );
            assert_eq!(e1.account_issue, None);
            assert!(!gx.is_tripped());

            // Same logical request_key retried on acc-b STILL does not trip!
            let e1_same_req = classify_http_error_for_request(
                code,
                &empty,
                body,
                RequestDelivery::NotSubmitted,
                Some(&gx),
                "acc-b",
                "req-1",
            );
            assert_ne!(e1_same_req.kind, UpstreamErrorKind::GuardBlocked);
            assert!(!gx.is_tripped());

            // Independent 2nd logical request on acc-b trips global guard!
            let e2 = classify_http_error_for_request(
                code,
                &empty,
                body,
                RequestDelivery::NotSubmitted,
                Some(&gx),
                "acc-b",
                "req-2",
            );
            assert_eq!(e2.kind, UpstreamErrorKind::GuardBlocked);
            assert!(gx.is_tripped());
        }
    }
}
