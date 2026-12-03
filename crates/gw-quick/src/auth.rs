use gw_core::account::Account;
use gw_core::error::{UpstreamError, UpstreamErrorKind};
use serde_json::{json, Value};

use crate::config::{QuickAccount, QuickConfig};

pub async fn refresh_account(
    account: &Account,
    config: &QuickConfig,
) -> Result<Account, UpstreamError> {
    let quick = QuickAccount::parse(account)?;
    let http = config.http_for_account(account)?;
    let endpoint = format!("https://oidc.{}.amazonaws.com/token", quick.region);
    let body = json!({
        "clientId": quick.client_id,
        "clientSecret": quick.client_secret,
        "refreshToken": quick.refresh_token,
        "grantType": "refresh_token",
    });
    let response = http
        .post(endpoint)
        .header("Accept", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|error| UpstreamError::network(format!("quick OIDC 刷新请求失败：{error}")))?;
    let status = response.status().as_u16();
    let payload: Value = response.json().await.map_err(|error| {
        UpstreamError::new(
            UpstreamErrorKind::ServerError,
            format!("quick OIDC 刷新响应不是合法 JSON：{error}"),
        )
    })?;
    if status != 200 {
        return Err(classify_refresh_error(status, &payload));
    }
    apply_refresh_response(account, &payload, now_unix())
}

pub fn apply_refresh_response(
    account: &Account,
    payload: &Value,
    now: i64,
) -> Result<Account, UpstreamError> {
    let access_token = payload
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            UpstreamError::new(
                UpstreamErrorKind::ServerError,
                "quick 刷新响应缺少 accessToken",
            )
        })?;
    let expires_in = payload
        .get("expiresIn")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|raw| raw.parse().ok()))
        })
        .unwrap_or(3600)
        .clamp(0, 30 * 24 * 3600);
    let rolling_refresh = payload
        .get("refreshToken")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| account.extra_str("refresh_token").unwrap_or_default());
    if rolling_refresh.is_empty() {
        return Err(UpstreamError::new(
            UpstreamErrorKind::TokenInvalid,
            "quick 刷新后没有可用 refresh_token",
        ));
    }

    let mut updated = account.clone();
    updated.extra.insert(
        "access_token".to_owned(),
        Value::String(access_token.to_owned()),
    );
    updated.extra.insert(
        "refresh_token".to_owned(),
        Value::String(rolling_refresh.to_owned()),
    );
    updated.extra.insert(
        "expires_at".to_owned(),
        Value::String(format_unix_utc(now.saturating_add(expires_in))),
    );
    Ok(updated)
}

fn classify_refresh_error(status: u16, payload: &Value) -> UpstreamError {
    let code = payload
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let token_revoked = matches!(
        code,
        "invalid_grant"
            | "invalid_token"
            | "token_expired"
            | "expired_token"
            | "token_revoked"
            | "revoked_token"
    );
    let kind = if token_revoked {
        UpstreamErrorKind::TokenInvalid
    } else if status == 429 {
        UpstreamErrorKind::RateLimited
    } else if status >= 500 {
        UpstreamErrorKind::ServerError
    } else {
        UpstreamErrorKind::Network
    };
    UpstreamError::new(
        kind,
        format!("quick OIDC 刷新失败：HTTP {status}, error={code}"),
    )
    .with_status(status)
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

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 滚动令牌与过期时刻作为一个完整账号返回() {
        let original = crate::config::test_account();
        let updated = apply_refresh_response(
            &original,
            &json!({"accessToken":"new-access","refreshToken":"new-refresh","expiresIn":3600}),
            1_700_000_000,
        )
        .unwrap();
        assert_eq!(updated.extra_str("access_token"), Some("new-access"));
        assert_eq!(updated.extra_str("refresh_token"), Some("new-refresh"));
        assert_eq!(
            updated.extra_str("expires_at"),
            Some("2023-11-14T23:13:20Z")
        );
        assert_eq!(original.extra_str("access_token"), Some("test-access"));
        assert_eq!(original.extra_str("refresh_token"), Some("test-refresh"));
    }

    #[test]
    fn 缺新访问令牌时不产生半更新账号() {
        let original = crate::config::test_account();
        let result = apply_refresh_response(
            &original,
            &json!({"refreshToken":"new-refresh","expiresIn":3600}),
            1_700_000_000,
        );
        assert!(result.is_err());
        assert_eq!(original.extra_str("refresh_token"), Some("test-refresh"));
    }

    #[test]
    fn 未滚动时保留旧refresh但同步新访问令牌() {
        let original = crate::config::test_account();
        let updated = apply_refresh_response(
            &original,
            &json!({"accessToken":"new-access"}),
            1_700_000_000,
        )
        .unwrap();
        assert_eq!(updated.extra_str("refresh_token"), Some("test-refresh"));
        assert_eq!(updated.extra_str("access_token"), Some("new-access"));
    }

    #[test]
    fn 仅明确撤销或过期归类为永久凭据失效() {
        for code in [
            "invalid_grant",
            "invalid_token",
            "token_expired",
            "expired_token",
            "token_revoked",
            "revoked_token",
        ] {
            let error = classify_refresh_error(400, &json!({"error":code}));
            assert_eq!(error.kind, UpstreamErrorKind::TokenInvalid, "{code}");
        }
    }

    #[test]
    fn 其他客户端错误与waf响应都是瞬态不误禁号() {
        for (status, code) in [
            (400, "invalid_client"),
            (400, "invalid_request"),
            (401, "unauthorized_client"),
            (403, "unknown"),
            (403, "access_denied"),
        ] {
            let error = classify_refresh_error(status, &json!({"error":code}));
            assert_eq!(error.kind, UpstreamErrorKind::Network, "{status} {code}");
        }
        assert_eq!(
            classify_refresh_error(429, &json!({"error":"slow_down"})).kind,
            UpstreamErrorKind::RateLimited
        );
        assert_eq!(
            classify_refresh_error(503, &json!({"error":"temporarily_unavailable"})).kind,
            UpstreamErrorKind::ServerError
        );
    }
}
