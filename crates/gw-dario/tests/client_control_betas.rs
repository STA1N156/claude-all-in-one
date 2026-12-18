//! Real DarioProvider -> loopback-only synthetic supervisor/sidecar; no accounts or external services.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use gw_core::account::Account;
use gw_core::provider::{CallCtx, ChatRequest, Provider};
use gw_dario::{DarioConfig, DarioProvider};
use serde_json::{json, Value};

const FLAGS: &str = "mid-conversation-system-2026-04-07,per-turn-control-2026-07-01";
const KEY: &str = "synthetic-sidecar-key";
type Seen = Arc<Mutex<Vec<(Option<String>, Value)>>>;

async fn mock_messages(State(seen): State<Seen>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    assert_eq!(headers["x-api-key"], KEY);
    assert!(!headers.contains_key("authorization"));
    assert_eq!(headers["x-session-id"], format!("caio-session-v1-{}", gw_core::routing::short_hash(&["dario-sidecar-v1", "MOCK\0control-beta-session"])));
    let beta = headers.get("anthropic-beta").map(|v| v.to_str().unwrap().to_owned());
    seen.lock().unwrap().push((beta.clone(), body.clone()));
    // Reproduce the schema rejection without ever contacting Anthropic.
    let enabled: Vec<_> = beta.as_deref().unwrap_or("").split(',').collect();
    if body.pointer("/thinking/block_binding").is_some() && !enabled.contains(&"thinking-binding-controls-2026-08-01") {
        return (StatusCode::BAD_REQUEST, Json(json!({"type": "error", "error": {
            "type": "invalid_request_error", "message": "thinking.block_binding requires thinking-binding-controls-2026-08-01"
        }}))).into_response();
    }
    if body["messages"].as_array().unwrap().iter().any(|m| m.get("output_config").is_some())
        && !enabled.contains(&"per-turn-control-2026-07-01")
    {
        return (StatusCode::BAD_REQUEST, Json(json!({"type": "error", "error": {
            "type": "invalid_request_error", "message": "messages.1.output_config: Extra inputs are not permitted"
        }}))).into_response();
    }
    let frames = [
        json!({"type": "message_start", "message": {"id": "msg_mock", "type": "message", "role": "assistant",
            "model": body["model"], "content": [], "usage": {"input_tokens": 1, "output_tokens": 0}}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 0}}),
        json!({"type": "message_stop"}),
    ];
    let data = frames.iter().map(|v| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap())).collect::<String>();
    ([("content-type", "text/event-stream")], data).into_response()
}

struct Listener {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Listener {
    async fn start(app: Router) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(addr.ip().is_loopback());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url: format!("http://{addr}"), task }
    }
}

impl Drop for Listener {
    fn drop(&mut self) { self.task.abort(); }
}

fn native_body() -> Value {
    json!({
        "model": "claude-opus-5-5", "stream": false, "max_tokens": 16,
        "system": [
            {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.318;"},
            {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}
        ],
        "messages": [
            {"role": "user", "content": "Synthetic input"},
            {"role": "system", "content": [{"type": "text", "text": "Synthetic environment"}],
             "output_config": {"effort": "medium"}}
        ],
        "output_config": {"effort": "medium"}
    })
}

#[tokio::test]
async fn native_control_betas_round_trip_without_enabling_other_clients_or_extra_features() {
    let seen = Seen::default();
    let sidecar = Listener::start(Router::new().route("/v1/messages", post(mock_messages)).with_state(seen.clone())).await;
    let port = reqwest::Url::parse(&sidecar.url).unwrap().port().unwrap();
    let supervisor = Listener::start(Router::new()
        .route("/status", get(|| async { Json(json!({"nodes": []})) }))
        .route("/accounts/{id}", get(|| async { Json(json!({"rev": "rt-fake", "port": 1, "proxy": null, "needsRelogin": false})) }))
        .route("/accounts/{id}/ensure", post(move || async move { Json(json!({"port": port})) }))).await;
    let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(5)).build().unwrap();
    let provider = DarioProvider::with_clients(DarioConfig {
        sidecar_url: supervisor.url.clone(), hub_url: supervisor.url.clone(), api_key: KEY.into(),
        cc_template_path: concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pi-cc-template.json").into(),
    }, client.clone(), client.clone());
    let account = Arc::new(Account {
        account_id: "synthetic-beta-only".into(), provider: "claude-dario".into(), max_concurrency: 2,
        disabled: false, created_at: 0, extra: BTreeMap::from([("dario_rev".into(), json!("rt-fake"))]),
    });
    let ctx = CallCtx { account, session_id: "MOCK\0control-beta-session".into(), cache_key: String::new() };
    let original = native_body();
    let input_betas = format!("{FLAGS},context-1m-2025-08-07,fallback-credit-2026-06-01,unknown-beta");
    for mode in ["on", "off", "observe"] {
        provider.apply_hot_settings(&json!({"dario_cc_translate": mode})).unwrap();
        let mut req = ChatRequest::from_anthropic_body(original.clone());
        req.set_anthropic_beta([input_betas.as_str()]);
        let result = provider.chat(req, &ctx).await;
        if mode == "on" {
            let mut stream = result.unwrap();
            while let Some(item) = stream.next().await { item.unwrap(); }
        } else {
            let error = result.err().expect("legacy/observe must not opt into forwarding beta headers");
            assert_eq!(error.status_code, Some(400));
        }
        let captured = seen.lock().unwrap();
        let (beta, sent) = captured.last().unwrap();
        assert_eq!(beta.as_deref(), (mode == "on").then_some(FLAGS));
        assert_eq!(sent["messages"], original["messages"]);
        assert_eq!(sent["output_config"], original["output_config"]);
    }
    provider.apply_hot_settings(&json!({"dario_cc_translate": "on"})).unwrap();
    // Missing headers stay missing; do not infer or enable betas from the JSON.
    let result = provider.chat(ChatRequest::from_anthropic_body(original.clone()), &ctx).await;
    assert_eq!(result.err().unwrap().status_code, Some(400));
    assert!(seen.lock().unwrap().last().unwrap().0.is_none());
    // Real CC 2.1.318 sends this flag alone; do not invent a companion flag.
    let mut req = ChatRequest::from_anthropic_body(original.clone());
    req.set_anthropic_beta(["per-turn-control-2026-07-01"]);
    let mut stream = provider.chat(req, &ctx).await.unwrap();
    while let Some(item) = stream.next().await { item.unwrap(); }
    assert_eq!(seen.lock().unwrap().last().unwrap().0.as_deref(), Some("per-turn-control-2026-07-01"));
    // Repeated requests retain metadata; beta order is not part of API semantics.
    let reversed = "per-turn-control-2026-07-01,mid-conversation-system-2026-04-07";
    let mut req = ChatRequest::from_anthropic_body(original.clone());
    req.set_anthropic_beta([reversed]);
    let mut stream = provider.chat(req.clone(), &ctx).await.unwrap();
    while let Some(item) = stream.next().await { item.unwrap(); }
    assert_eq!(seen.lock().unwrap().last().unwrap().0.as_deref(), Some(reversed));
    // Fable 5.2 prefix controls need their own beta, not just a preserved JSON field.
    let mut fable = original.clone();
    fable["model"] = json!("claude-fable-5-2");
    fable["thinking"] = json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "error"}});
    let mut req = ChatRequest::from_anthropic_body(fable.clone());
    req.set_anthropic_beta(["per-turn-control-2026-07-01"]);
    assert_eq!(provider.chat(req, &ctx).await.err().unwrap().status_code, Some(400));
    let binding_flags = "per-turn-control-2026-07-01,thinking-binding-controls-2026-08-01";
    let mut req = ChatRequest::from_anthropic_body(fable.clone());
    req.set_anthropic_beta([binding_flags]);
    let mut stream = provider.chat(req, &ctx).await.unwrap();
    while let Some(item) = stream.next().await { item.unwrap(); }
    let captured = seen.lock().unwrap().last().unwrap().clone();
    assert_eq!(captured.0.as_deref(), Some(binding_flags));
    assert_eq!(captured.1["thinking"], fable["thinking"]);
    // Both OpenCode translation and a CC-identity wrapper are NOT native passthrough.
    for system in [json!("You are OpenCode."), json!([
        {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
        {"type": "text", "text": "Synthetic project rules"}
    ])] {
        let mut req = ChatRequest::from_anthropic_body(json!({
            "model": "claude-opus-5-5", "system": system,
            "messages": [{"role": "user", "content": "Synthetic input"}], "max_tokens": 16
        }));
        req.set_anthropic_beta([input_betas.as_str()]);
        let mut stream = provider.chat(req, &ctx).await.unwrap();
        while let Some(item) = stream.next().await { item.unwrap(); }
        assert!(seen.lock().unwrap().last().unwrap().0.is_none());
    }
    // No loaded template is also the legacy path, even when the mode is on.
    let no_template = DarioProvider::with_clients(DarioConfig {
        sidecar_url: supervisor.url.clone(), hub_url: supervisor.url.clone(), api_key: KEY.into(),
        cc_template_path: String::new(),
    }, client.clone(), client);
    let mut req = ChatRequest::from_anthropic_body(original);
    req.set_anthropic_beta([FLAGS]);
    assert_eq!(no_template.chat(req, &ctx).await.err().unwrap().status_code, Some(400));
    assert!(seen.lock().unwrap().last().unwrap().0.is_none());
    assert_eq!(seen.lock().unwrap().len(), 11, "one sidecar call per request; no retry amplification");
}
