use gw_core::error::AccountIssue;

/// Only explicit account disposition, not a generic permission/auth/rate-limit error.
pub(crate) fn classify(code: u16, body: &str) -> Option<AccountIssue> {
    if !matches!(code, 400 | 401 | 403) {
        return None;
    }
    let value = serde_json::from_str::<serde_json::Value>(body).ok();
    let error = value.as_ref().map(|v| &v["error"]);
    let tag = error.and_then(|e| e.as_str().or_else(|| e["type"].as_str())).unwrap_or("");
    if matches!(tag, "invalid_grant" | "token_revoked" | "refresh_token_revoked") {
        return Some(AccountIssue::CredentialInvalid);
    }
    if matches!(tag, "account_suspended" | "account_banned" | "organization_disabled" | "account_disabled") {
        return Some(AccountIssue::Suspended);
    }
    let message = error.and_then(|e| e["message"].as_str()).unwrap_or(body).to_ascii_lowercase();
    if ["account suspended", "account has been suspended", "account is suspended",
        "account has been disabled", "account is disabled", "account has been banned",
        "organization has been disabled", "organization is disabled", "organization has been suspended"]
        .iter().any(|phrase| message.contains(phrase)) {
        return Some(AccountIssue::Suspended);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_dispositions_trip() {
        assert_eq!(classify(403, "account suspended by upstream"), Some(AccountIssue::Suspended));
        assert_eq!(classify(401, r#"{"error":{"type":"invalid_grant"}}"#), Some(AccountIssue::CredentialInvalid));
        for (code, body) in [(401, "unauthorized"), (403, "permission denied"),
            (403, "model not available in your region"), (429, "account suspended"),
            (402, "quota exhausted"), (503, "dario_overage_guard"), (504, "timeout")] {
            assert_eq!(classify(code, body), None, "{code}: {body}");
        }
    }

    #[tokio::test]
    async fn pool_breaker_http_and_stream_dispositions_reach_the_worker() {
        use std::sync::Arc;
        use futures::StreamExt;
        let account = Arc::new(gw_core::account::Account {
            account_id: "synthetic".into(), provider: "claude-dario".into(), max_concurrency: 1,
            disabled: false, created_at: 0, extra: Default::default(),
        });
        let ctx = gw_core::provider::CallCtx { account, session_id: String::new(), cache_key: String::new() };
        for (code, body, expected) in [
            (403, r#"{"error":{"type":"permission_error","message":"This organization has been disabled."}}"#, Some(AccountIssue::Suspended)),
            (429, r#"{"error":{"type":"rate_limit_error"}}"#, None),
            (200, "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"account_suspended\"}}\n\n", Some(AccountIssue::Suspended)),
        ] {
            let app = axum::Router::new().route("/v1/messages", axum::routing::post(move || async move {
                (axum::http::StatusCode::from_u16(code).unwrap(), body)
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let outbound = crate::chat::Outbound { body: b"{}".to_vec(), reverse: None, client: None, anthropic_beta: None };
            let result = crate::chat::chat_via_sidecar(&Default::default(), &reqwest::Client::new(), Default::default(), outbound, &ctx, &url).await;
            let error = match result {
                Err(error) => error,
                Ok(stream) => stream.collect::<Vec<_>>().await.into_iter().find_map(Result::err).unwrap(),
            };
            assert_eq!(error.account_issue, expected, "HTTP {code}");
            server.abort();
        }
    }

    #[tokio::test]
    async fn pool_breaker_quota_and_cached_refresh_dispositions_are_not_swallowed() {
        use gw_core::provider::Provider;
        use std::sync::Arc;
        let app = axum::Router::new()
            .route("/accounts/a", axum::routing::get(|| async { axum::Json(serde_json::json!({"rev":"rt-x","port":1})) }))
            .route("/accounts/a/usage", axum::routing::get(|| async {
                (axum::http::StatusCode::CONFLICT, axum::Json(serde_json::json!({"account_issue":{"kind":"credential_invalid","at":100}})))
            }))
            .route("/accounts", axum::routing::get(|| async {
                axum::Json(serde_json::json!({"accounts":[
                    {"id":"a","accountIssue":{"kind":"credential_invalid","at":100}},
                    {"id":"historical-disabled","accountIssue":{"kind":"suspended","at":1}},
                    {"id":"legacy","needsRelogin":true}
                ]}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let provider = crate::DarioProvider::new(crate::DarioConfig { sidecar_url: url, ..Default::default() });
        let account = Arc::new(gw_core::account::Account {
            account_id: "a".into(), provider: "claude-dario".into(), max_concurrency: 1,
            disabled: false, created_at: 0, extra: [("dario_rev".into(), serde_json::json!("rt-x"))].into(),
        });
        assert_eq!(provider.account_quota(&account).await.unwrap_err().account_issue, Some(AccountIssue::CredentialInvalid));
        let mut disabled = (*account).clone();
        disabled.account_id = "historical-disabled".into();
        disabled.disabled = true;
        let mut legacy = (*account).clone();
        legacy.account_id = "legacy".into();
        assert_eq!(provider.account_issue_events(&[account.clone(), Arc::new(disabled), Arc::new(legacy)]).await,
            vec![("a".into(), AccountIssue::CredentialInvalid, 100)], "历史已禁用坏号和旧需重登标记不触发");
        let mut disabled = (*account).clone();
        disabled.disabled = true;
        assert!(provider.account_issue_events(&[Arc::new(disabled)]).await.is_empty());
        server.abort();
    }
}
