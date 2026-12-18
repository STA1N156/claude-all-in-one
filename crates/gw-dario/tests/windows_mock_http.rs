//! Loopback-only HTTP tests of the real DarioProvider, with fake supervisor and upstream.
//! The entry uses the same Json extractor as the worker; it does not run the router/scheduler.
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response, Sse};
use axum::response::sse::Event;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use gw_core::account::Account;
use gw_core::provider::{CallCtx, ChatRequest, Provider, StreamItem};
use gw_dario::{DarioConfig, DarioProvider};
use serde_json::{json, Value};

const KEY: &str = "fake-http-key";
const WINDOWS_PATH: &str = "C:\\Users\\用户\\项目😀\\文件.txt";
const LINUX_PATH: &str = "/home/user/项目😀/文件.txt";

#[derive(Default)]
struct Mock {
    seen: Mutex<Vec<Value>>,
    fail_next: AtomicBool,
}

async fn fake_messages(State(mock): State<Arc<Mock>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    assert_eq!(headers.get("x-api-key").unwrap(), KEY);
    assert_eq!(headers.get("x-session-id").unwrap(), &format!("caio-session-v1-{}", gw_core::routing::short_hash(&["dario-sidecar-v1", "MOCK\0same-session"])));
    assert!(!headers.contains_key("authorization"));
    if body["system"][1]["text"] == "You are a Claude agent, built on Anthropic's Claude Agent SDK." {
        let prompt = match body["model"].as_str().unwrap() {
            "claude-fable-5-2" => "Synthetic CC Fable 5.2 instructions.",
            "claude-fable-5-1" => "Synthetic CC Fable 5.1 instructions.",
            "claude-opus-5-5" => "Synthetic CC Opus 5.5 instructions.",
            "claude-sonnet-5-5" => "Synthetic CC Sonnet 5.5 instructions.",
            "claude-haiku-5-5" => "Synthetic CC Haiku 5.5 instructions.",
            _ => "Synthetic CC base instructions.",
        };
        assert!(body["system"][2]["text"].as_str().unwrap().starts_with(prompt), "模型模板必须出现在实际 HTTP 请求里");
        let expected_limit = match body["model"].as_str().unwrap() {
            "claude-opus-4-1" => 32000,
            "claude-haiku-4-5" | "claude-sonnet-4-5" => 64000,
            _ => 128000,
        };
        assert_eq!(body["max_tokens"], expected_limit, "实际 HTTP 请求的模型输出上限");
    } else {
        assert_eq!(body["system"].as_array().unwrap().len(), 2, "原生 CC 不注入合成模板");
    }
    let path = body["messages"][1]["content"][0]["input"]["file_path"].as_str().unwrap().to_string();
    let model = body["model"].clone();
    let adaptive = body.pointer("/thinking/type").and_then(Value::as_str) == Some("adaptive");
    let summarized = body.pointer("/thinking/display").and_then(Value::as_str) == Some("summarized");
    mock.seen.lock().unwrap().push(body);
    if mock.fail_next.swap(false, Ordering::SeqCst) {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"type": "error", "error": {"type": "api_error", "message": "synthetic outage"}}))).into_response();
    }
    let args = json!({"file_path": path}).to_string();
    let mut frames = vec![
        json!({"type": "message_start", "message": {"id": "msg_fake", "type": "message", "role": "assistant", "model": model, "content": [], "usage": {"input_tokens": 1, "output_tokens": 0}}}),
    ];
    if adaptive {
        frames.push(json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}));
        if summarized {
            frames.push(json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "本机模拟思考😀"}}));
        }
        frames.extend([
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "synthetic-signature"}}),
            json!({"type": "content_block_stop", "index": 0}),
        ]);
    }
    let index = usize::from(adaptive);
    frames.extend([
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": "本地假响应😀\r\n"}}),
        json!({"type": "content_block_stop", "index": index}),
        json!({"type": "content_block_start", "index": index + 1, "content_block": {"type": "tool_use", "id": "t_fake", "name": "Read", "input": {}}}),
        json!({"type": "content_block_delta", "index": index + 1, "delta": {"type": "input_json_delta", "partial_json": args}}),
        json!({"type": "content_block_stop", "index": index + 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 1}}),
        json!({"type": "message_stop"}),
    ]);
    let bytes = frames.iter().map(|v| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap())).collect::<String>().into_bytes();
    let chunks = async_stream::stream! {
        for byte in bytes {
            yield Ok::<_, Infallible>(vec![byte]);
            tokio::task::yield_now().await;
        }
    };
    ([("content-type", "text/event-stream")], axum::body::Body::from_stream(chunks)).into_response()
}

struct Entry {
    provider: DarioProvider,
    ctx: CallCtx,
}

async fn forward(State(entry): State<Arc<Entry>>, Json(body): Json<Value>) -> Response {
    let stream = match entry.provider.chat(ChatRequest::from_anthropic_body(body), &entry.ctx).await {
        Ok(stream) => stream,
        Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({"type": "error", "error": {"type": "api_error", "message": e.client_message()}}))).into_response(),
    };
    let events = async_stream::stream! {
        let mut stream = stream;
        while let Some(item) = stream.next().await {
            match item {
                Ok(StreamItem::Sse(ev)) => yield Ok::<_, Infallible>(Event::default().event(ev.event).data(ev.data.to_string())),
                Err(e) => yield Ok(Event::default().event("error").data(e.client_message())),
                _ => {}
            }
        }
    };
    Sse::new(events).into_response()
}

async fn listen(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), task)
}

fn request(windows: bool, genuine: bool, array: bool, output: &str) -> Value {
    let path = if windows { WINDOWS_PATH } else { LINUX_PATH };
    let system = if genuine {
        json!([
            {"type": "text", "text": "x-anthropic-billing-header: cc_version=test;"},
            {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."}
        ])
    } else { json!("You are OpenCode.") };
    let content = if array { json!([{"type": "text", "text": output}]) } else { json!(output) };
    let (read, shell) = if genuine { ("Read", if windows { "PowerShell" } else { "Bash" }) } else { ("read", "shell") };
    let input = if genuine { json!({"file_path": path}) } else { json!({"path": path}) };
    json!({
        "model": "claude-sonnet-4-6", "stream": true, "max_tokens": 16,
        "system": system,
        "tools": [
            {"name": read, "input_schema": {"type": "object", "properties": {(if genuine { "file_path" } else { "path" }): {"type": "string"}}}},
            {"name": shell, "description": if windows { "Commands run on Windows using PowerShell." } else { "Commands run in bash." }, "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}}}
        ],
        "messages": [
            {"role": "user", "content": "执行本地假工具"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": read, "input": input}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": content}]}
        ]
    })
}

fn parse_sse(text: &str) -> Vec<Value> {
    text.split("\n\n").filter_map(|frame| {
        frame.lines().find_map(|line| line.strip_prefix("data: ")).map(|data| serde_json::from_str(data).unwrap())
    }).collect()
}

#[tokio::test]
async fn windows_and_linux_requests_through_mock_http_stack() {
    let mock = Arc::new(Mock::default());
    let (sidecar, sidecar_task) = listen(Router::new().route("/v1/messages", post(fake_messages)).with_state(mock.clone())).await;
    let port = reqwest::Url::parse(&sidecar).unwrap().port().unwrap();
    let (supervisor, supervisor_task) = listen(Router::new()
        .route("/status", get(|| async { Json(json!({"nodes": []})) }))
        .route("/accounts/{id}", get(|| async { Json(json!({"rev": "rt-fake", "port": 1, "proxy": null, "needsRelogin": false})) }))
        .route("/accounts/{id}/ensure", post(move || async move { Json(json!({"port": port})) }))).await;
    // All addresses are owned loopback listeners. No proxies or redirects, no tokens.
    let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10)).build().unwrap();
    let provider = DarioProvider::with_clients(DarioConfig {
        sidecar_url: supervisor.clone(), hub_url: supervisor, api_key: KEY.into(),
        cc_template_path: concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mock-cc-template.json").into(),
    }, client.clone(), client.clone());
    provider.apply_hot_settings(&json!({"dario_cc_translate": "on"})).unwrap();
    let account = Arc::new(Account {
        account_id: "fake-only".into(), provider: "claude-dario".into(), max_concurrency: 1,
        disabled: false, created_at: 0, extra: BTreeMap::from([("dario_rev".into(), json!("rt-fake"))]),
    });
    let entry = Arc::new(Entry { provider, ctx: CallCtx { account, session_id: "MOCK\0same-session".into(), cache_key: String::new() } });
    let (gateway, gateway_task) = listen(Router::new().route("/v1/messages", post(forward)).with_state(entry)).await;
    let url = format!("{gateway}/v1/messages");
    let outputs = ["中文\r\nC:\\Users\\用户\\文件.txt😀".to_string(), format!("{}😀\r\n尾部", "x".repeat(29999)), "UTF-16-like NUL: \0; replacement: �".into()];
    let mut requests = 0;
    for windows in [false, true] {
        for genuine in [false, true] {
            for array in [false, true] {
                for output in &outputs {
                    let body = request(windows, genuine, array, output);
                    for _ in 0..2 {
                        let response = client.post(&url).json(&body).send().await.unwrap();
                        let status = response.status();
                        let text = response.text().await.unwrap();
                        assert_eq!(status, StatusCode::OK, "{text}");
                        let events = parse_sse(&text);
                        assert_eq!(events.last().unwrap()["type"], "message_stop");
                        assert!(events.iter().any(|v| v.pointer("/delta/text") == Some(&json!("本地假响应😀\r\n"))));
                        let tool = events.iter().find_map(|v| v.get("content_block").filter(|b| b["type"] == "tool_use")).unwrap();
                        assert_eq!(tool["name"], if genuine { "Read" } else { "read" });
                        let args = events.iter().find_map(|v| v.pointer("/delta/partial_json").and_then(Value::as_str)).unwrap();
                        let args: Value = serde_json::from_str(args).unwrap();
                        let path = if windows { WINDOWS_PATH } else { LINUX_PATH };
                        assert_eq!(args[if genuine { "file_path" } else { "path" }], path);
                        let seen = mock.seen.lock().unwrap();
                        let sent = seen.last().unwrap();
                        assert_eq!(sent["messages"][2]["content"][0]["content"], body["messages"][2]["content"][0]["content"]);
                        assert_eq!(sent["messages"][1]["content"][0]["name"], "Read");
                        assert_eq!(sent["messages"][1]["content"][0]["input"]["file_path"], path);
                        assert!(sent["tools"].as_array().unwrap().iter().any(|t| t["name"] == if windows { "PowerShell" } else { "Bash" }));
                        requests += 1;
                    }
                }
            }
        }
    }
    for (model, genuine) in [
        ("claude-haiku-5-5", false), ("claude-haiku-5-5", true),
        ("claude-fable-5-2", false), ("claude-fable-5-2", true),
        ("claude-fable-5-1", false), ("claude-fable-5-1", true),
        ("claude-opus-5-5", false), ("claude-opus-5-5", true),
        ("claude-sonnet-5-5", false), ("claude-sonnet-5-5", true),
    ] {
        let mut body = request(true, genuine, false, "假工具结果");
        body["model"] = json!(model);
        body["thinking"] = json!({"type": "adaptive", "display": "summarized"});
        body["output_config"] = json!({"effort": "low"});
        if genuine && model == "claude-fable-5-2" {
            body["messages"][1]["content"].as_array_mut().unwrap().push(
                json!({"type": "thinking", "thinking": "", "signature": "synthetic-prefix-bound-signature"}));
            body["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior": "error"});
        }
        let response = client.post(&url).json(&body).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let events = parse_sse(&response.text().await.unwrap());
        assert_eq!(events.iter().any(|event| event.pointer("/delta/thinking") == Some(&json!("本机模拟思考😀"))), genuine,
            "翻译路径即使请求摘要也不返回,原生 CC 保持透传");
        assert!(events.iter().any(|event| event.pointer("/delta/signature") == Some(&json!("synthetic-signature"))));
        assert_eq!(events.last().unwrap()["type"], "message_stop");
        let tool = events.iter().find_map(|event| event.get("content_block").filter(|block| block["type"] == "tool_use")).unwrap();
        assert_eq!(tool["name"], if genuine { "Read" } else { "read" });
        let seen = mock.seen.lock().unwrap();
        let sent = seen.last().unwrap();
        assert_eq!(sent["model"], body["model"]);
        assert_eq!(sent["thinking"], if genuine { body["thinking"].clone() } else { json!({"type": "adaptive", "display": "omitted"}) });
        assert_eq!(sent["output_config"], body["output_config"]);
        if genuine && model == "claude-fable-5-2" {
            assert_eq!(sent["messages"], body["messages"], "原生签名思考和历史前缀保持原样");
        }
        requests += 1;
    }
    for (model, limit) in [("claude-opus-4-1", 32000), ("claude-sonnet-4-5", 64000), ("claude-haiku-4-5", 64000)] {
        let mut body = request(true, false, false, "旧模型工具结果");
        body["model"] = json!(model);
        let response = client.post(&url).json(&body).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let events = parse_sse(&response.text().await.unwrap());
        assert_eq!(events.last().unwrap()["type"], "message_stop");
        assert_eq!(mock.seen.lock().unwrap().last().unwrap()["max_tokens"], limit);
        requests += 1;
    }
    let normal = request(true, true, false, "正常历史");
    mock.fail_next.store(true, Ordering::SeqCst);
    let response = client.post(&url).json(&normal).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(client.post(&url).json(&normal).send().await.unwrap().status(), StatusCode::OK);
    let before_bad = mock.seen.lock().unwrap().len();
    let broken = request(true, true, false, "LONE_SURROGATE").to_string().replace("LONE_SURROGATE", r"\ud83d");
    for _ in 0..2 {
        let response = client.post(&url).header("content-type", "application/json").body(broken.clone()).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(mock.seen.lock().unwrap().len(), before_bad, "bad history must be rejected before provider calls");
    assert_eq!(client.post(&url).json(&normal).send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(mock.seen.lock().unwrap().len(), requests + 3);
    println!("PASS: {} loopback HTTP requests (Windows/Linux, two clients, string/array tool output, replay, 503 recovery, invalid history); all account data synthetic", requests + 5);
    gateway_task.abort();
    supervisor_task.abort();
    sidecar_task.abort();
}
