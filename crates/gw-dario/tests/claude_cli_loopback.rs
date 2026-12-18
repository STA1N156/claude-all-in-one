//! Opt-in installed Claude Code -> HTTP entry -> actual DarioProvider -> loopback mock.
//! The entry uses the production beta selector, not the full Unix-only router/worker.
//! --bare, fresh homes, fake keys and a deny-only proxy isolate personal auth and traffic.
use std::collections::BTreeMap;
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
use gw_core::provider::{control_beta_header, CallCtx, ChatRequest, Provider, StreamItem};
use gw_dario::{DarioConfig, DarioProvider};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const CLIENT_KEY: &str = "synthetic-claude-client-key";
const SIDECAR_KEY: &str = "synthetic-claude-sidecar-key";
const CONTROL: &str = "per-turn-control-2026-07-01";
const FILE_TEXT: &str = "CC_LOCAL_READ_TOKEN\r\nsecond line😀\r\n";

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

#[derive(Default)]
struct Captures {
    client: Mutex<Vec<Value>>,
    sidecar: Mutex<Vec<Value>>,
    denied: Arc<Mutex<Vec<String>>>,
}

struct Mock {
    captures: Arc<Captures>,
    file: PathBuf,
    tools: bool,
}

async fn mock_messages(State(mock): State<Arc<Mock>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    assert_eq!(headers["x-api-key"], SIDECAR_KEY);
    assert!(!headers.contains_key("authorization"));
    let beta = headers.get("anthropic-beta").and_then(|v| v.to_str().ok());
    let mut seen = mock.captures.sidecar.lock().unwrap();
    let round = seen.len();
    seen.push(json!({"beta": beta, "body": body}));
    drop(seen);
    if body["messages"].as_array().unwrap().iter().any(|m| m.get("output_config").is_some())
        && !beta.unwrap_or("").split(',').any(|flag| flag == CONTROL)
    {
        return (StatusCode::BAD_REQUEST, Json(json!({"type": "error", "error": {
            "type": "invalid_request_error", "message": "messages.1.output_config: Extra inputs are not permitted"
        }}))).into_response();
    }
    let tool = mock.tools && round == 0;
    let text = if !mock.tools { "CC_NO_TOOLS_OK" } else if round == 1 { "CC_TOOL_OK" } else { "CC_FOLLOWUP_OK" };
    let mut events = vec![json!({"type": "message_start", "message": {
        "id": format!("msg_cc_mock_{round}"), "type": "message", "role": "assistant", "model": body["model"],
        "content": [], "stop_reason": null, "stop_sequence": null,
        "usage": {"input_tokens": 10, "output_tokens": 0}
    }})];
    events.push(json!({"type": "content_block_start", "index": 0, "content_block": if tool {
        json!({"type": "tool_use", "id": "cc_read_local", "name": "Read", "input": {}})
    } else { json!({"type": "text", "text": ""}) }}));
    let delta = if tool {
        json!({"type": "input_json_delta", "partial_json": json!({"file_path": mock.file, "offset": 1, "limit": 10}).to_string()})
    } else { json!({"type": "text_delta", "text": text}) };
    events.push(json!({"type": "content_block_delta", "index": 0, "delta": delta}));
    events.push(json!({"type": "content_block_stop", "index": 0}));
    events.push(json!({"type": "message_delta", "delta": {
        "stop_reason": if tool { "tool_use" } else { "end_turn" }, "stop_sequence": null
    }, "usage": {"output_tokens": 5}}));
    events.push(json!({"type": "message_stop"}));
    let data = events.iter().map(|v| format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap())).collect::<String>();
    ([ ("content-type", "text/event-stream") ], data).into_response()
}

struct Entry {
    captures: Arc<Captures>,
    provider: DarioProvider,
    ctx: CallCtx,
}

async fn forward(State(entry): State<Arc<Entry>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    assert_eq!(headers["x-api-key"], CLIENT_KEY);
    let beta = headers.get_all("anthropic-beta").iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join(",");
    entry.captures.client.lock().unwrap().push(json!({
        "beta": beta, "user_agent": headers.get("user-agent").and_then(|v| v.to_str().ok()), "body": body
    }));
    let mut req = ChatRequest::from_anthropic_body(body);
    req.set_anthropic_beta([beta.as_str()]);
    let stream = match entry.provider.chat(req, &entry.ctx).await {
        Ok(stream) => stream,
        Err(error) => return (StatusCode::BAD_REQUEST, Json(json!({"type": "error", "error": {
            "type": "invalid_request_error", "message": error.client_message()
        }}))).into_response(),
    };
    let events = async_stream::stream! {
        let mut stream = stream;
        while let Some(item) = stream.next().await {
            match item {
                Ok(StreamItem::Sse(event)) => yield Ok::<_, std::convert::Infallible>(Event::default().event(event.event).data(event.data.to_string())),
                Err(error) => yield Ok(Event::default().event("error").data(json!({"type": "error", "error": {
                    "type": "api_error", "message": error.client_message()
                }}).to_string())),
                _ => {}
            }
        }
    };
    Sse::new(events).into_response()
}

async fn deny_proxy(denied: Arc<Mutex<Vec<String>>>) -> Listener {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let denied = denied.clone();
            tokio::spawn(async move {
                let mut bytes = [0; 8192];
                let n = socket.read(&mut bytes).await.unwrap_or(0);
                denied.lock().unwrap().push(String::from_utf8_lossy(&bytes[..n]).lines().next().unwrap_or("").to_owned());
                let _ = socket.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            });
        }
    });
    Listener { url, task }
}

fn command(cli: &Path, dir: &Path, gateway: &str, proxy: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(cli);
    command.env_clear();
    for name in ["PATH", "SystemRoot", "WINDIR", "ComSpec", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(value) = std::env::var_os(name) { command.env(name, value); }
    }
    for path in ["home", "config", "temp", "roaming", "local", "sandbox"] {
        std::fs::create_dir_all(dir.join(path)).unwrap();
    }
    command.env("HOME", dir.join("home")).env("USERPROFILE", dir.join("home"))
        .env("CLAUDE_CONFIG_DIR", dir.join("config"))
        .env("APPDATA", dir.join("roaming")).env("LOCALAPPDATA", dir.join("local"))
        .env("TEMP", dir.join("temp")).env("TMP", dir.join("temp"))
        .env("ANTHROPIC_API_KEY", CLIENT_KEY).env("ANTHROPIC_BASE_URL", gateway)
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1").env("DISABLE_AUTOUPDATER", "1")
        .env("DISABLE_TELEMETRY", "1").env("DISABLE_ERROR_REPORTING", "1").env("NO_COLOR", "1");
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
        command.env(name, proxy);
    }
    for name in ["NO_PROXY", "no_proxy"] { command.env(name, "127.0.0.1,localhost,::1"); }
    command.current_dir(dir.join("sandbox")).kill_on_drop(true);
    command
}

async fn send_user(stdin: &mut tokio::process::ChildStdin, session: &str, prompt: &str) {
    let line = json!({"type": "user", "session_id": session, "parent_tool_use_id": null,
        "message": {"role": "user", "content": prompt}}).to_string() + "\n";
    stdin.write_all(line.as_bytes()).await.unwrap();
    stdin.flush().await.unwrap();
}

async fn run_cli(cli: &Path, root: &Path, tools: bool) {
    let dir = root.join(if tools { "read-and-followup" } else { "no-tools" });
    let captures = Arc::new(Captures::default());
    let proxy = deny_proxy(captures.denied.clone()).await;
    let sidecar = Listener::start(Router::new().route("/v1/messages", post(mock_messages)).with_state(Arc::new(Mock {
        captures: captures.clone(), file: dir.join("sandbox/claude-本机😀.txt"), tools,
    }))).await;
    let port = reqwest::Url::parse(&sidecar.url).unwrap().port().unwrap();
    let supervisor = Listener::start(Router::new()
        .route("/status", get(|| async { Json(json!({"nodes": []})) }))
        .route("/accounts/{id}", get(|| async { Json(json!({"rev": "rt-fake", "port": 1, "proxy": null, "needsRelogin": false})) }))
        .route("/accounts/{id}/ensure", post(move || async move { Json(json!({"port": port})) }))).await;
    let http = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10)).build().unwrap();
    let provider = DarioProvider::with_clients(DarioConfig {
        sidecar_url: supervisor.url.clone(), hub_url: supervisor.url.clone(), api_key: SIDECAR_KEY.into(),
        cc_template_path: concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pi-cc-template.json").into(),
    }, http.clone(), http);
    provider.apply_hot_settings(&json!({"dario_cc_translate": "on"})).unwrap();
    let account = Arc::new(Account {
        account_id: "synthetic-local-claude".into(), provider: "claude-dario".into(), max_concurrency: 2,
        disabled: false, created_at: 0, extra: BTreeMap::from([("dario_rev".into(), json!("rt-fake"))]),
    });
    let entry = Arc::new(Entry { captures: captures.clone(), provider,
        ctx: CallCtx { account, session_id: "MOCK\0real-claude".into(), cache_key: String::new() } });
    let gateway = Listener::start(Router::new().route("/v1/messages", post(forward)).with_state(entry.clone())).await;
    let mut cmd = command(cli, &dir, &gateway.url, &proxy.url);
    std::fs::write(dir.join("sandbox/claude-本机😀.txt"), FILE_TEXT).unwrap();
    let version = command(cli, &dir, &gateway.url, &proxy.url).arg("--version").output().await.unwrap();
    assert!(version.status.success());
    std::fs::write(dir.join("claude-version.txt"), &version.stdout).unwrap();
    let session = uuid::Uuid::new_v4().to_string();
    cmd.args(["--bare", "--restricted", "--no-session-persistence", "--disable-slash-commands",
        "--strict-mcp-config", "--mcp-config", r#"{"mcpServers":{}}"#, "--setting-sources", "",
        "--permission-mode", "dontAsk", "--permission-prompts", "none", "--tools", if tools { "Read" } else { "" }]);
    if tools { cmd.args(["--allowedTools", "Read"]); }
    cmd.args(["--effort", "medium", "--model", "claude-opus-5-5", "--session-id", &session,
        "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--print"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut stdin = Some(child.stdin.take().unwrap());
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let stderr_task = tokio::spawn(async move { let mut bytes = Vec::new(); stderr.read_to_end(&mut bytes).await.unwrap(); bytes });
    send_user(stdin.as_mut().unwrap(), &session, if tools { "Read the local test fixture, then report the mock result." }
        else { "Return the local mock response." }).await;
    if !tools { drop(stdin.take()); }
    let mut events = Vec::new();
    let mut followup = false;
    let result = tokio::time::timeout(std::time::Duration::from_secs(45), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.trim().is_empty() { continue; }
            let event: Value = serde_json::from_str(&line).unwrap();
            let is_result = event["type"] == "result";
            events.push(event);
            if tools && is_result && !followup {
                followup = true;
                send_user(stdin.as_mut().unwrap(), &session, "Continue the same local test conversation.").await;
                drop(stdin.take());
            }
        }
        child.wait().await.unwrap()
    }).await;
    if result.is_err() { let _ = child.kill().await; }
    let stderr = stderr_task.await.unwrap();
    for (name, data) in [
        ("claude-events.json", json!(events)), ("client-requests.json", json!(*captures.client.lock().unwrap())),
        ("sidecar-requests.json", json!(*captures.sidecar.lock().unwrap())), ("denied-proxy-requests.json", json!(*captures.denied.lock().unwrap())),
    ] { std::fs::write(dir.join(name), serde_json::to_vec_pretty(&data).unwrap()).unwrap(); }
    std::fs::write(dir.join("claude-stderr.log"), &stderr).unwrap();
    assert!(result.expect("Claude Code timed out").success(), "Claude Code failed; artifacts: {}: {}", dir.display(), String::from_utf8_lossy(&stderr));
    let results: Vec<_> = events.iter().filter(|e| e["type"] == "result").collect();
    let init = events.iter().find(|e| e["type"] == "system" && e["subtype"] == "init").unwrap();
    assert_eq!(init["apiKeySource"], "ANTHROPIC_API_KEY");
    assert_eq!(init["analytics_disabled"], true);
    assert_eq!(init["per_turn_effort_active"], true);
    assert_eq!(init["mcp_servers"], json!([]));
    assert_eq!(results.len(), if tools { 2 } else { 1 }, "see {}", dir.display());
    assert!(results.iter().all(|e| e["is_error"] == false), "see {}", dir.display());
    assert_eq!(results[0]["result"], if tools { "CC_TOOL_OK" } else { "CC_NO_TOOLS_OK" });
    if tools { assert_eq!(results[1]["result"], "CC_FOLLOWUP_OK"); }
    let raw = captures.client.lock().unwrap().clone();
    let sent = captures.sidecar.lock().unwrap().clone();
    assert_eq!(raw.len(), if tools { 3 } else { 1 }, "unexpected auxiliary calls; see {}", dir.display());
    assert_eq!(raw.len(), sent.len(), "no extra requests or retries");
    for (raw, sent) in raw.iter().zip(&sent) {
        assert!(raw["user_agent"].as_str().unwrap().starts_with("claude-cli/"));
        assert_eq!(sent["body"]["messages"], raw["body"]["messages"]);
        assert_eq!(sent["body"]["output_config"], raw["body"]["output_config"]);
        assert_eq!(sent["beta"], json!(control_beta_header([raw["beta"].as_str().unwrap()])));
    }
    assert!(raw[0]["beta"].as_str().unwrap().split(',').any(|flag| flag == CONTROL));
    assert!(raw[0]["body"]["messages"].as_array().unwrap().iter().any(|m| m.get("output_config").is_some()),
        "installed CLI did not emit the reported fault shape");
    if tools {
        let results: Vec<_> = raw[1]["body"]["messages"].as_array().unwrap().iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .filter(|b| b["type"] == "tool_result" && b["tool_use_id"] == "cc_read_local").collect();
        assert_eq!(results.len(), 1);
        assert_ne!(results[0]["is_error"], true);
        assert!(results[0].to_string().contains("CC_LOCAL_READ_TOKEN"));
        assert!(results[0].to_string().contains("😀"));
    }
    // Reuse the ACTUAL client body, removing only header metadata to reproduce the old failure.
    let error = entry.provider.chat(ChatRequest::from_anthropic_body(raw[0]["body"].clone()), &entry.ctx).await.err().unwrap();
    assert_eq!(error.status_code, Some(400));
    assert!(error.message.contains("messages.1.output_config"));
    assert!(captures.denied.lock().unwrap().is_empty(), "CLI attempted a non-loopback proxy request; see {}", dir.display());
    let report = json!({"version": String::from_utf8_lossy(&version.stdout).trim(), "tools": tools,
        "client_requests": raw.len(), "successful_mock_requests": sent.len(), "old_missing_header_replay_status": 400,
        "client_betas": raw[0]["beta"], "forwarded_control_betas": sent[0]["beta"],
        "proxy_attempts": captures.denied.lock().unwrap().len(), "artifacts": dir});
    std::fs::write(dir.join("report.json"), serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    println!("PASS: {report}");
}

#[tokio::test]
#[ignore = "requires CLAUDE_TEST_CLI (installed native CLI) and CLAUDE_TEST_ROOT (isolated scratch directory)"]
async fn installed_claude_code_emits_native_betas_and_completes_read_and_followup() {
    let cli = PathBuf::from(std::env::var_os("CLAUDE_TEST_CLI").expect("set CLAUDE_TEST_CLI"));
    assert!(cli.is_file());
    let root = PathBuf::from(std::env::var_os("CLAUDE_TEST_ROOT").expect("set CLAUDE_TEST_ROOT")).join(uuid::Uuid::new_v4().to_string());
    run_cli(&cli, &root, false).await;
    run_cli(&cli, &root, true).await;
}
