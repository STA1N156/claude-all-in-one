//! Opt-in real Pi CLI test: Pi -> HTTP entry -> actual DarioProvider -> local mock.
//! No router/scheduler, real dario process, OAuth credentials or external model is used.
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::Event;
use axum::response::{IntoResponse, Response, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use gw_core::account::Account;
use gw_core::provider::{CallCtx, ChatRequest, Provider, StreamItem};
use gw_dario::{DarioConfig, DarioProvider};
use serde_json::{json, Value};

const FILE: &str = "pi-客户端😀.txt";
const BEFORE: &str = "before\r\nsecond😀\r\n";
const AFTER: &str = "after\r\nsecond😀\r\n";

struct Mock {
    seen: Mutex<Vec<Value>>,
    no_tools: bool,
    file: String,
}

async fn fake_messages(State(mock): State<Arc<Mock>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    assert_eq!(headers["x-api-key"], "fake-sidecar-key");
    assert!(!headers.contains_key("authorization"));
    let mut seen = mock.seen.lock().unwrap();
    let round = seen.len();
    seen.push(body);
    let (name, args) = match round {
        0 => ("Write", json!({"file_path": mock.file, "content": BEFORE})),
        1 | 4 => ("Read", json!({"file_path": mock.file, "offset": 1, "limit": 10})),
        2 => ("mcp__workspace__edit", json!({"path": mock.file, "edits": [{"oldText": "before", "newText": "after"}]})),
        3 => ("mcp__workspace__bash", json!({"command": "printf PI_BASH_OK", "timeout": 5})),
        _ => ("", Value::Null),
    };
    let text = if mock.no_tools { "PI_NO_TOOLS_OK" } else if round == 5 { "PI_CLI_OK" } else { "PI_FOLLOWUP_OK" };
    let tool = !mock.no_tools && round < 5;
    drop(seen);
    let mut events = vec![json!({"type": "message_start", "message": {
        "id": format!("msg_fake_{round}"), "type": "message", "role": "assistant", "model": "claude-sonnet-4-6",
        "content": [], "stop_reason": null, "usage": {"input_tokens": 10, "output_tokens": 0}
    }})];
    let block = if tool { json!({"type": "tool_use", "id": format!("tool_{round}"), "name": name, "input": {}}) }
        else { json!({"type": "text", "text": ""}) };
    events.push(json!({"type": "content_block_start", "index": 0, "content_block": block}));
    if tool {
        for ch in args.to_string().chars() {
            events.push(json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": ch.to_string()}}));
        }
    } else {
        events.push(json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}));
    }
    events.push(json!({"type": "content_block_stop", "index": 0}));
    events.push(json!({"type": "message_delta", "delta": {"stop_reason": if tool { "tool_use" } else { "end_turn" }, "stop_sequence": null}, "usage": {"output_tokens": 5}}));
    events.push(json!({"type": "message_stop"}));
    let bytes = events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect::<String>().into_bytes();
    let chunks = async_stream::stream! {
        for chunk in bytes.chunks(7) { yield Ok::<_, Infallible>(chunk.to_vec()); }
    };
    ([("content-type", "text/event-stream")], axum::body::Body::from_stream(chunks)).into_response()
}

struct Entry {
    provider: DarioProvider,
    ctx: CallCtx,
    raw: Mutex<Vec<Value>>,
}

async fn forward(State(entry): State<Arc<Entry>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    assert_eq!(headers["x-api-key"], "fake-pi-client-key");
    entry.raw.lock().unwrap().push(body.clone());
    let stream = match entry.provider.chat(ChatRequest::from_anthropic_body(body), &entry.ctx).await {
        Ok(stream) => stream,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"type": "error", "error": {"type": "invalid_request_error", "message": e.client_message()}}))).into_response(),
    };
    let events = async_stream::stream! {
        let mut stream = stream;
        while let Some(item) = stream.next().await {
            match item {
                Ok(StreamItem::Sse(ev)) => yield Ok::<_, Infallible>(Event::default().event(ev.event).data(ev.data.to_string())),
                Err(e) => yield Ok(Event::default().event("error").data(json!({"type": "error", "error": {"type": "api_error", "message": e.client_message()}}).to_string())),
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

async fn run_cli(cli: &Path, root: &Path, no_tools: bool) {
    let dir = root.join(if no_tools { "no-tools" } else { "tool-rounds" });
    let work = dir.join("sandbox");
    let home = dir.join("home");
    let agent = dir.join("agent");
    for path in [&work, &home, &agent, &dir.join("temp")] { std::fs::create_dir_all(path).unwrap(); }
    let template = dir.join("cc-template.json");
    std::fs::write(&template, json!({
        "_version": "pi-cli-test", "agent_identity": gw_core::clients::CLAUDE_AGENT_SDK_IDENTITY_LINE,
        "system_prompt": "Synthetic CC base instructions.",
        "tools": [
            {"name": "Read", "description": "Read a file", "input_schema": {"type": "object", "properties": {"file_path": {"type": "string"}, "offset": {"type": "number"}, "limit": {"type": "number"}}, "required": ["file_path"]}},
            {"name": "Write", "description": "Write a file", "input_schema": {"type": "object", "properties": {"file_path": {"type": "string"}, "content": {"type": "string"}}, "required": ["file_path", "content"]}}
        ],
        "body_field_order": ["model", "messages", "system", "tools", "metadata", "max_tokens", "thinking", "context_management", "output_config", "stream"]
    }).to_string()).unwrap();
    let mock = Arc::new(Mock { seen: Mutex::new(Vec::new()), no_tools, file: work.join(FILE).to_string_lossy().into_owned() });
    let (sidecar, sidecar_task) = listen(Router::new().route("/v1/messages", post(fake_messages)).with_state(mock.clone())).await;
    let port = reqwest::Url::parse(&sidecar).unwrap().port().unwrap();
    let (supervisor, supervisor_task) = listen(Router::new()
        .route("/status", get(|| async { Json(json!({"nodes": []})) }))
        .route("/accounts/{id}", get(|| async { Json(json!({"rev": "rt-fake", "port": 1, "proxy": null, "needsRelogin": false})) }))
        .route("/accounts/{id}/ensure", post(move || async move { Json(json!({"port": port})) }))).await;
    let http = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(20)).build().unwrap();
    let provider = DarioProvider::with_clients(DarioConfig {
        sidecar_url: supervisor.clone(), hub_url: supervisor, api_key: "fake-sidecar-key".into(),
        cc_template_path: template.to_string_lossy().into_owned(),
    }, http.clone(), http);
    provider.apply_hot_settings(&json!({"dario_cc_translate": "on"})).unwrap();
    let account = Arc::new(Account {
        account_id: "fake-pi-only".into(), provider: "claude-dario".into(), max_concurrency: 1,
        disabled: false, created_at: 0, extra: BTreeMap::from([("dario_rev".into(), json!("rt-fake"))]),
    });
    let entry = Arc::new(Entry { provider, ctx: CallCtx { account, session_id: "MOCK\0pi-cli".into(), cache_key: String::new() }, raw: Mutex::new(Vec::new()) });
    let (gateway, gateway_task) = listen(Router::new().route("/v1/messages", post(forward)).with_state(entry.clone())).await;
    std::fs::write(agent.join("models.json"), json!({"providers": {"local-mock": {
        "baseUrl": gateway, "api": "anthropic-messages", "apiKey": "fake-pi-client-key",
        "models": [{"id": "claude-sonnet-4-6", "reasoning": false, "contextWindow": 200000, "maxTokens": 8192}]
    }}}).to_string()).unwrap();
    std::fs::write(agent.join("settings.json"), r#"{"compaction":{"enabled":false},"retry":{"enabled":false}}"#).unwrap();
    let mut command = tokio::process::Command::new("node");
    command.env_clear();
    for name in ["PATH", "SystemRoot", "ComSpec", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(value) = std::env::var_os(name) { command.env(name, value); }
    }
    command.env("HOME", &home).env("USERPROFILE", &home)
        .env("APPDATA", home.join("AppData/Roaming")).env("LOCALAPPDATA", home.join("AppData/Local"))
        .env("TEMP", dir.join("temp")).env("TMP", dir.join("temp"))
        .env("PI_CODING_AGENT_DIR", &agent).env("PI_OFFLINE", "1").env("PI_TELEMETRY", "0")
        .env("PI_TEST_GATEWAY", &gateway).env("NO_COLOR", "1")
        .arg("--import").arg(reqwest::Url::from_file_path(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pi-loopback-only.mjs")).unwrap().as_str())
        .arg(cli).args(["--offline", "--no-session", "--no-extensions", "--no-skills", "--no-prompt-templates", "--no-themes", "--no-context-files",
            "--provider", "local-mock", "--model", "claude-sonnet-4-6", "--api-key", "fake-pi-client-key", "--thinking", "off", "--mode", "json"])
        .current_dir(&work).stdin(Stdio::null()).kill_on_drop(true);
    if no_tools { command.arg("--no-tools"); }
    command.args(["--print", "Run the isolated local tool test."]);
    if !no_tools { command.arg("Verify the follow-up round."); }
    let output = tokio::time::timeout(std::time::Duration::from_secs(60), command.output()).await.unwrap().unwrap();
    std::fs::write(dir.join("pi-events.jsonl"), &output.stdout).unwrap();
    std::fs::write(dir.join("pi-stderr.log"), &output.stderr).unwrap();
    std::fs::write(dir.join("client-requests.json"), serde_json::to_vec_pretty(&*entry.raw.lock().unwrap()).unwrap()).unwrap();
    std::fs::write(dir.join("sidecar-requests.json"), serde_json::to_vec_pretty(&*mock.seen.lock().unwrap()).unwrap()).unwrap();
    gateway_task.abort();
    supervisor_task.abort();
    sidecar_task.abort();
    assert!(output.status.success(), "Pi failed: {}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let events: Vec<Value> = stdout.lines().filter(|s| !s.trim().is_empty()).map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!(!events.iter().any(|e| e.pointer("/message/stopReason").and_then(Value::as_str) == Some("error")), "Pi reported an error; see {}", dir.display());
    let raw = entry.raw.lock().unwrap();
    let seen = mock.seen.lock().unwrap();
    assert_eq!(raw.len(), if no_tools { 1 } else { 7 }, "Unexpected request count; see {}", dir.display());
    assert_eq!(raw.len(), seen.len(), "Every Pi request must reach the local mock");
    let tpl_text = std::fs::read_to_string(&template).unwrap();
    assert_eq!(gw_dario::cc_replay(&raw[0], &tpl_text).unwrap()["client"], "pi_agent");
    if no_tools {
        assert!(seen[0].get("tools").is_none());
        assert!(stdout.contains("PI_NO_TOOLS_OK"));
    } else {
        assert!(stdout.contains("PI_CLI_OK") && stdout.contains("PI_FOLLOWUP_OK"));
        let ends: Vec<_> = events.iter().filter(|e| e["type"] == "tool_execution_end").collect();
        assert_eq!(ends.len(), 5);
        assert!(ends.iter().all(|e| e["isError"] == false), "Pi tool failed; see {}", dir.display());
        assert_eq!(std::fs::read_to_string(work.join(FILE)).unwrap(), AFTER);
        assert!(seen[4].to_string().contains("PI_BASH_OK"));
        assert!(seen[5].to_string().contains("after"));
        let names: Vec<_> = seen[0]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"Read") && names.contains(&"Write") && names.contains(&"mcp__workspace__edit") && names.contains(&"mcp__workspace__bash"));
    }
    println!("PASS: real Pi CLI {}, {} loopback requests; artifacts: {}", if no_tools { "without tools" } else { "write/read/edit/bash/read + follow-up" }, raw.len(), dir.display());
}

#[tokio::test]
#[ignore = "requires PI_TEST_CLI (installed Pi dist/cli.js) and PI_TEST_ROOT (scratch directory)"]
async fn real_pi_cli_executes_tools_and_follow_up_through_dario_translation() {
    let cli = PathBuf::from(std::env::var_os("PI_TEST_CLI").expect("set PI_TEST_CLI"));
    assert!(cli.is_file());
    let root = PathBuf::from(std::env::var_os("PI_TEST_ROOT").expect("set PI_TEST_ROOT")).join(uuid::Uuid::new_v4().to_string());
    run_cli(&cli, &root, false).await;
    run_cli(&cli, &root, true).await;
}
