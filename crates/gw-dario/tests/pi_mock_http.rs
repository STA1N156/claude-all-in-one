//! Pi 请求通过真实 DarioProvider 与本机 mock sidecar,不使用账号或外部服务。
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use gw_core::account::Account;
use gw_core::provider::{CallCtx, ChatRequest, Provider, StreamItem};
use gw_dario::{DarioConfig, DarioProvider};
use serde_json::{json, Value};

type Seen = Arc<Mutex<Vec<Value>>>;

async fn fake_messages(State(seen): State<Seen>, headers: HeaderMap, Json(body): Json<Value>) -> impl axum::response::IntoResponse {
    assert_eq!(headers["x-api-key"], "fake-pi-key");
    assert!(!headers.contains_key("authorization"));
    let mut events = vec![json!({"type": "message_start", "message": {"id": "msg_fake", "type": "message", "role": "assistant",
        "model": "claude-sonnet-4-6", "content": [], "usage": {"input_tokens": 1, "output_tokens": 0}}})];
    for (index, tool) in body["messages"][1]["content"].as_array().unwrap().iter().enumerate() {
        events.push(json!({"type": "content_block_start", "index": index,
            "content_block": {"type": "tool_use", "id": format!("reply_{index}"), "name": tool["name"], "input": {}}}));
        let args = tool["input"].to_string();
        // 每个 JSON 字符单独一帧,包含中文与 emoji 的多字节字符。
        for ch in args.chars() {
            events.push(json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "input_json_delta", "partial_json": ch.to_string()}}));
        }
        events.push(json!({"type": "content_block_stop", "index": index}));
    }
    events.push(json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 1}}));
    events.push(json!({"type": "message_stop"}));
    seen.lock().unwrap().push(body);
    let bytes = events.iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())).collect::<String>().into_bytes();
    let chunks = async_stream::stream! {
        for byte in bytes {
            yield Ok::<_, Infallible>(vec![byte]);
        }
    };
    ([("content-type", "text/event-stream")], axum::body::Body::from_stream(chunks))
}

async fn listen(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), task)
}

fn request(variant: u8) -> Value {
    let prompt = if variant == 1 {
        "You are a coding assistant running inside pi, a coding agent harness. Help users inspect files."
    } else {
        "You are an expert coding assistant operating inside pi, a coding agent harness. You help users."
    };
    let read = if variant == 3 { "Read" } else { "read" };
    let edit = if variant == 3 { "Edit" } else { "edit" };
    let bash = if variant == 3 { "Bash" } else { "bash" };
    let tools = [
        (read, json!({"path": "C:\\项目😀\\文件.txt", "offset": 1, "limit": 20})),
        (edit, json!({"path": "C:\\项目😀\\文件.txt", "oldText": "旧\r\n", "newText": "新😀\r\n"})),
        (bash, json!({"command": "printf '本地假命令'", "timeout": 1.5})),
        ("extension_tool", json!({"nested": {"text": "原样😀"}})),
    ];
    let mut body = json!({
        "model": "claude-sonnet-4-6", "system": prompt,
        "tools": tools.iter().map(|(name, args)| json!({"name": name, "description": "Synthetic Pi tool",
            "input_schema": {"type": "object", "properties": args.as_object().unwrap().keys().map(|key| (key.clone(), json!({}))).collect::<serde_json::Map<String, Value>>()}})).collect::<Vec<_>>(),
        "messages": [
            {"role": "user", "content": "本地测试"},
            {"role": "assistant", "content": tools.iter().enumerate().map(|(i, (name, args))|
                json!({"type": "tool_use", "id": format!("t{i}"), "name": name, "input": args})).collect::<Vec<_>>()},
            {"role": "user", "content": (0..tools.len()).map(|i|
                json!({"type": "tool_result", "tool_use_id": format!("t{i}"), "content": "结果\r\n😀"})).collect::<Vec<_>>()}
        ]
    });
    if variant == 2 {
        body.as_object_mut().unwrap().remove("system");
        let messages = body["messages"].as_array_mut().unwrap();
        messages.insert(0, json!({"role": "developer", "content": prompt}));
        messages.insert(0, json!({"role": "user", "content": "..."}));
    } else if variant == 3 {
        body["system"] = json!([{"type": "text", "text": gw_core::clients::CLAUDE_CODE_CLI_IDENTITY_LINE},
                                {"type": "text", "text": prompt}]);
    }
    body
}

#[tokio::test]
async fn pi_native_developer_and_cc_wrapped_requests_round_trip_over_loopback_http() {
    let seen = Seen::default();
    let (sidecar, sidecar_task) = listen(Router::new().route("/v1/messages", post(fake_messages)).with_state(seen.clone())).await;
    let port = reqwest::Url::parse(&sidecar).unwrap().port().unwrap();
    let (supervisor, supervisor_task) = listen(Router::new()
        .route("/status", get(|| async { Json(json!({"nodes": []})) }))
        .route("/accounts/{id}", get(|| async { Json(json!({"rev": "rt-fake", "port": 1, "proxy": null, "needsRelogin": false})) }))
        .route("/accounts/{id}/ensure", post(move || async move { Json(json!({"port": port})) }))).await;
    let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10)).build().unwrap();
    let provider = DarioProvider::with_clients(DarioConfig {
        sidecar_url: supervisor.clone(), hub_url: supervisor, api_key: "fake-pi-key".into(),
        cc_template_path: concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pi-cc-template.json").into(),
    }, client.clone(), client);
    provider.apply_hot_settings(&json!({"dario_cc_translate": "on"})).unwrap();
    let account = Arc::new(Account {
        account_id: "fake-pi-only".into(), provider: "claude-dario".into(), max_concurrency: 1,
        disabled: false, created_at: 0, extra: BTreeMap::from([("dario_rev".into(), json!("rt-fake"))]),
    });
    let ctx = CallCtx { account, session_id: "MOCK\0pi-session".into(), cache_key: String::new() };
    for variant in 0..4 {
        let body = request(variant);
        let original = body["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap()["content"].as_array().unwrap();
        for _ in 0..2 {
            let mut stream = provider.chat(ChatRequest::from_anthropic_body(body.clone()), &ctx).await.unwrap();
            let mut events = Vec::new();
            while let Some(item) = stream.next().await {
                if let StreamItem::Sse(event) = item.unwrap() { events.push(event.data); }
            }
            assert_eq!(events.last().unwrap()["type"], "message_stop");
            for (index, tool) in original.iter().enumerate() {
                let start = events.iter().find(|e| e["type"] == "content_block_start" && e["index"] == index).unwrap();
                assert_eq!(start["content_block"]["name"], tool["name"]);
                let args = events.iter().filter(|e| e["type"] == "content_block_delta" && e["index"] == index)
                    .map(|e| e["delta"]["partial_json"].as_str().unwrap()).collect::<String>();
                assert_eq!(serde_json::from_str::<Value>(&args).unwrap(), tool["input"]);
            }
            let captured = seen.lock().unwrap();
            let sent = captured.last().unwrap();
            assert_eq!(sent["messages"].as_array().unwrap().len(), 3);
            assert_eq!(sent["messages"][0]["content"], "本地测试");
            assert_eq!(sent["messages"][1]["content"][0]["input"]["file_path"], "C:\\项目😀\\文件.txt");
            assert_eq!(sent["messages"][1]["content"][2]["input"]["timeout"], 1.5);
            assert!(sent["messages"][1]["content"][1]["name"].as_str().unwrap().starts_with("mcp__workspace__"));
            assert_eq!(sent["messages"][2]["content"][0]["content"], "结果\r\n😀");
        }
    }
    assert_eq!(seen.lock().unwrap().len(), 8);
    sidecar_task.abort();
    supervisor_task.abort();
}
