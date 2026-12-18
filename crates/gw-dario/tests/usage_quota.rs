//! 用量读取的完整 Provider → supervisor HTTP 接线，仅访问 loopback 假管理器。
use std::sync::{Arc, Mutex};
use axum::{extract::State, http::{HeaderMap, StatusCode}, routing::{get, post}, Json, Router};
use gw_core::{account::Account, provider::{Provider, ResetCardRequest}};
use gw_dario::{DarioConfig, DarioProvider};

#[tokio::test]
async fn quota_reads_managed_snapshot_without_starting_process_or_refreshing_tokens() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let app = Router::new()
        .route("/accounts/{id}", get(|State(calls): State<Arc<Mutex<Vec<String>>>>| async move {
            calls.lock().unwrap().push("account".into());
            Json(serde_json::json!({"rev":"r1", "port":18800, "proxy":null}))
        }))
        .route("/accounts/{id}/usage", get(|State(calls): State<Arc<Mutex<Vec<String>>>>, headers: HeaderMap| async move {
            assert_eq!(headers["x-api-key"], "fake-supervisor-key");
            calls.lock().unwrap().push("usage".into());
            Json(serde_json::json!({"checked_at":100, "windows":[
                {"label":"5h","percent_used":25,"reset_at":500},
                {"label":"7d","percent_used":40,"reset_at":7000},
                {"label":"7d Fable","percent_used":84,"reset_at":7100}],
                "reset_cards":{"eligible":true,"ineligible_reason":null,"checked_at":100,
                    "grants":[{"label":"Fable launch reset","clears":["five_hour","seven_day_fable"],"resets_left":1,"starts_at":null,"expires_at":9000,
                        "paused":false,"usable_now":false}]}}))
        }))
        .route("/accounts/{id}/reset-card", post(|State(calls): State<Arc<Mutex<Vec<String>>>>,
            headers: HeaderMap, Json(request): Json<ResetCardRequest>| async move {
            assert_eq!(headers["x-api-key"], "fake-supervisor-key");
            assert!(request.confirmed);
            assert_eq!(request.grant_id, "gift");
            assert_eq!(request.request_id, "stable-id");
            calls.lock().unwrap().push("reset-card".into());
            Json(serde_json::json!({"result":"reset"}))
        }))
        .fallback(|| async { StatusCode::METHOD_NOT_ALLOWED })
        .with_state(calls.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let p = DarioProvider::with_clients(DarioConfig {
        sidecar_url: url.clone(), hub_url: url, api_key: "fake-supervisor-key".into(),
        ..Default::default()
    }, client.clone(), client);
    let mut a = Account { account_id: "demo@test".into(), provider: "claude-dario".into(),
        max_concurrency: 1, disabled: false, created_at: 0, extra: Default::default() };
    a.extra.insert("dario_rev".into(), serde_json::json!("r1"));
    let q = p.account_quota(&a).await.unwrap().unwrap();
    assert_eq!(q.windows[0].reset_at, Some(500));
    assert_eq!(q.windows[1].reset_at, Some(7000));
    assert_eq!(q.windows[2].percent_used, 84.0);
    assert_eq!(q.windows[2].reset_at, Some(7100));
    let cards = q.reset_cards.unwrap();
    assert_eq!(cards.grants[0].expires_at, Some(9000));
    assert_eq!(cards.grants[0].clears, ["five_hour", "seven_day_fable"]);
    assert_eq!(*calls.lock().unwrap(), ["account", "usage"]);
    let mut request = ResetCardRequest { confirmed: false, grant_id: "gift".into(), request_id: "stable-id".into() };
    assert!(p.redeem_reset_card(&a, &request).await.is_err());
    assert_eq!(calls.lock().unwrap().len(), 2, "未确认时不发管理器请求");
    request.confirmed = true;
    assert_eq!(p.redeem_reset_card(&a, &request).await.unwrap().result, "reset");
    assert_eq!(*calls.lock().unwrap(), ["account", "usage", "reset-card"]);
    a.disabled = true;
    assert!(p.account_quota(&a).await.unwrap().is_none());
    assert_eq!(calls.lock().unwrap().len(), 3, "停用号不发用量请求");
    task.abort();
}
