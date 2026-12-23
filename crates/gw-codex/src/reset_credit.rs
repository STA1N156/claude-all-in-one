// 来源：openai/codex backend-client/src/client/rate_limit_resets.rs，tag rust-v0.170.0。
// 已修改：只保留「用一张重置卡」(consume)，网络按账号代理执行、身份与额度查询共用。
//
// 官方契约(同文件测试 rate_limit_reset_contract_uses_expected_paths_and_payloads):
//   POST {chatgpt_base_url}wham/rate-limit-reset-credits/consume
//   body {"redeem_request_id": "<幂等键>"}(可选 "credit_id",官方 TUI 不带)
//   回包 {"code": "reset"|"nothing_to_reset"|"no_credit"|"already_redeemed", "windows_reset": N}
// 幂等键官方 TUI 用 uuid v4,我们同样每次人工点击生成一个新的。

use std::sync::Arc;

use gw_core::account::Account;
use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use gw_core::provider::ResetCreditOutcome;
use serde_json::Value;

use crate::auth::map_transport_error;
use crate::config::CodexConfig;
use crate::guard::ProtocolGuard;
use crate::identity::CodexIdentity;
use crate::quota::{backend_headers, backend_headers_with_identity};
use crate::transport::{http, AccountTransportPool};

/// 用掉该号的一张重置卡。调用方负责只在人工动作里调用(见 Provider::consume_reset_credit)。
///
/// `redeem_request_id` 由调用方给(同一次人工确认的所有重试复用同一个),这里只校验形状。
pub async fn consume_reset_credit(
    account: &Account,
    config: &CodexConfig,
    redeem_request_id: &str,
) -> Result<ResetCreditOutcome, UpstreamError> {
    consume_reset_credit_with_options(account, config, redeem_request_id, None, None, None).await
}

pub async fn consume_reset_credit_with_options(
    account: &Account,
    config: &CodexConfig,
    redeem_request_id: &str,
    pool: Option<Arc<AccountTransportPool>>,
    identity_override: Option<&CodexIdentity>,
    guard: Option<&ProtocolGuard>,
) -> Result<ResetCreditOutcome, UpstreamError> {
    if let Some(g) = guard {
        g.check_account_before_send(&account.account_id)?;
    }
    if !valid_redeem_request_id(redeem_request_id) {
        return Err(UpstreamError::bad_request(
            "redeem_request_id 必须是 8~128 位的字母、数字、- 或 _",
        ));
    }
    let mut transport = config.transport_for_account(account)?;
    transport.account_id = Some(account.account_id.clone());
    if let Some(pool) = pool {
        transport.pool = Some(pool);
    }
    let mut headers = match identity_override {
        Some(id) => backend_headers_with_identity(account, id)?,
        None => backend_headers(account)?,
    };
    // 对齐官方 `backend-client/src/client/rate_limit_resets.rs:116-123` + reqwest 线序：
    // `content-type: application/json` 严格位于 `chatgpt-account-id` 之后、`accept`/`accept-encoding` 之前。
    let insert_pos = headers
        .iter()
        .position(|(name, _)| name.eq_ignore_ascii_case("accept"))
        .unwrap_or(headers.len());
    headers.insert(
        insert_pos,
        ("content-type".to_owned(), "application/json".to_owned()),
    );
    let response = http::post(
        &consume_url(&config.chatgpt_base_url),
        headers,
        consume_body(redeem_request_id),
        &transport,
    )
    .await
    .map_err(map_transport_error)?;
    let status = response.status;
    let resp_headers = response.headers.clone();
    if let Some(g) = guard {
        g.inspect_headers(status, &resp_headers, RequestDelivery::NotSubmitted)?;
    }
    let body = response.into_bytes().await.map_err(map_transport_error)?;
    if !(200..300).contains(&status) {
        let req_key = format!("reset_credit:{}", account.account_id);
        return Err(crate::auth::classify_inference_error_with_guard(
            Some(status),
            &body,
            RequestDelivery::NotSubmitted,
            guard,
            &account.account_id,
            &req_key,
        ));
    }
    let outcome = parse_outcome(&body)?;
    tracing::info!(
        account = %account.account_id,
        code = %outcome.code,
        windows_reset = outcome.windows_reset,
        "codex 已调用重置卡"
    );
    Ok(outcome)
}

/// 幂等键形状:官方 TUI 用 uuid v4;我们接受 8~128 位 `[A-Za-z0-9_-]`,挡住空串与注入。
pub fn valid_redeem_request_id(id: &str) -> bool {
    (8..=128).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `chatgpt_base_url` 约定以 `/` 结尾(与 `wham/usage` 拼法一致)。
fn consume_url(base: &str) -> String {
    format!("{base}wham/rate-limit-reset-credits/consume")
}

fn consume_body(redeem_request_id: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "redeem_request_id": redeem_request_id }))
        .unwrap_or_default()
}

fn parse_outcome(body: &[u8]) -> Result<ResetCreditOutcome, UpstreamError> {
    let value: Value = serde_json::from_slice(body).map_err(|error| {
        UpstreamError::new(UpstreamErrorKind::ServerError, format!("重置卡回包不是 JSON: {error}"))
    })?;
    let code = value
        .get("code")
        .and_then(Value::as_str)
        .ok_or_else(|| UpstreamError::new(UpstreamErrorKind::ServerError, "重置卡回包缺 code"))?
        .to_owned();
    let windows_reset = value.get("windows_reset").and_then(Value::as_i64).unwrap_or(0);
    Ok(ResetCreditOutcome { code, windows_reset })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consume_request_matches_official_contract() {
        assert_eq!(
            consume_url("https://chatgpt.com/backend-api/"),
            "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume"
        );
        let body: Value = serde_json::from_slice(&consume_body("redeem-123")).unwrap();
        assert_eq!(body, serde_json::json!({ "redeem_request_id": "redeem-123" }));
    }

    #[test]
    fn redeem_request_id_shape_is_validated() {
        assert!(valid_redeem_request_id("0f8c3b9e-6a1d-4c2e-9b7a-123456789abc"));
        assert!(valid_redeem_request_id("redeem_12345"));
        for bad in ["", "short", "has space 123", "引号\"123456", &"a".repeat(129)] {
            assert!(!valid_redeem_request_id(bad), "{bad:?} 应被拒");
        }
    }

    #[test]
    fn outcome_codes_parse_and_windows_default_to_zero() {
        for code in ["reset", "nothing_to_reset", "no_credit", "already_redeemed", "future_code"] {
            let raw = serde_json::json!({ "code": code }).to_string();
            let out = parse_outcome(raw.as_bytes()).unwrap();
            assert_eq!(out, ResetCreditOutcome { code: code.into(), windows_reset: 0 });
        }
        let out = parse_outcome(br#"{"code":"reset","windows_reset":2}"#).unwrap();
        assert_eq!(out.windows_reset, 2);
        assert!(parse_outcome(b"{}").is_err(), "缺 code 不能当成功");
        assert!(parse_outcome(b"<html>").is_err());
    }
}
