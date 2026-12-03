use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use futures::{SinkExt, StreamExt};
use gw_core::account::Account;
use gw_core::provider::{CallCtx, NativeItem, NativeRequest, Provider};
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tungstenite::extensions::compression::deflate::DeflateConfig;
use tungstenite::extensions::ExtensionsConfig;

use gw_codex::config::CodexConfig;
use gw_codex::identity::CodexIdentity;
use gw_codex::provider::CodexProvider;

#[derive(Debug, Deserialize)]
struct CaptureRecord {
    kind: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
    text: Option<String>,
}

#[derive(Clone, Debug)]
struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[tokio::test]
async fn native_stream_and_companion_match_golden() {
    let logical = logical_request();
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, ws_frames) = spawn_ws_server(3, Arc::clone(&ws_capture), false).await;
    let http_capture = Arc::new(Mutex::new(Vec::new()));
    let (http_addr, http_task) = spawn_http_server(Arc::clone(&http_capture), false, 5).await;
    let proxy_addr = spawn_proxy().await;
    let account = test_account(proxy_addr);
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{http_addr}/backend-api/"),
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        ..CodexConfig::default()
    });
    let account = Arc::new(account);
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "thread-s3".to_owned(),
        cache_key: "cache-s3".to_owned(),
    };
    let request =
        NativeRequest::from_responses_body(logical.to_string(), golden_headers()).unwrap();
    let mut stream = provider.chat_native(request.clone(), &ctx).await.unwrap();
    let mut items = Vec::new();
    while let Some(item) = stream.next().await {
        items.push(item.unwrap());
    }
    assert!(matches!(items[0], NativeItem::ResponseHeaders(_)));
    assert!(items
        .iter()
        .any(|item| matches!(item, NativeItem::Frame(_))));
    let usage = items
        .iter()
        .find_map(|item| match item {
            NativeItem::Usage(usage) => Some(usage),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.input_tokens, 10);
    assert_eq!(usage.cache_read_tokens, 4);
    assert_eq!(usage.output_tokens, 3);
    let rendered = provider
        .render_native_upstream_payload(&request, &account)
        .expect("请求日志应拿到实际上游帧");
    assert!(!rendered.contains("fake-access"));
    assert!(!rendered.contains("input_text"));
    let rendered: Value = serde_json::from_str(&rendered).unwrap();
    assert!(rendered["previous_response_id"].is_string());
    assert!(rendered["input"]["count"].is_number());
    assert!(rendered["input"]["types"].is_array());

    let third = fixture_records()
        .into_iter()
        .filter(|record| record.kind == "ws_frame")
        .nth(2)
        .unwrap();
    let mut next = serde_json::from_str::<Value>(third.text.as_deref().unwrap()).unwrap();
    let mut input = logical["input"].as_array().unwrap().clone();
    input.push(serde_json::json!({
        "type": "function_call",
        "id": "fc",
        "call_id": "call_golden_1",
        "name": "exec",
        "arguments": "{}"
    }));
    input.extend(next["input"].as_array().unwrap().clone());
    next["input"] = Value::Array(input);
    let object = next.as_object_mut().unwrap();
    object.remove("type");
    object.remove("generate");
    object.remove("previous_response_id");
    let next_request =
        NativeRequest::from_responses_body(next.to_string(), golden_headers()).unwrap();
    let mut next_stream = provider.chat_native(next_request, &ctx).await.unwrap();
    while let Some(item) = next_stream.next().await {
        item.unwrap();
    }

    tokio::time::timeout(std::time::Duration::from_secs(2), http_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ws_frames.lock().unwrap().len(), 3);
    let requests = http_capture.lock().unwrap();
    let paths = requests
        .iter()
        .map(|request| request.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            "/backend-api/wham/accounts/check",
            "/backend-api/codex/models?client_version=0.170.0",
            "/backend-api/codex/analytics-events/events",
            "/backend-api/codex/analytics-events/events",
            "/backend-api/codex/analytics-events/events"
        ]
    );
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[2].method, "POST");
    assert_eq!(
        header(&requests[0].headers, "user-agent"),
        golden_user_agent()
    );
    assert_eq!(
        header(&requests[0].headers, "chatgpt-account-id"),
        "acct-golden-0000"
    );
    assert_eq!(header(&requests[1].headers, "version"), "0.170.0");
    let initialized: Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(
        initialized["events"][0]["event_type"],
        "codex_thread_initialized"
    );
    assert_eq!(
        initialized["events"][0]["event_params"]["thread_id"],
        "01a1eec7-2355-73c0-ad40-f85a56ae3ad6"
    );
    let turn: Value = serde_json::from_slice(&requests[3].body).unwrap();
    assert_eq!(turn["events"][0]["event_type"], "codex_turn_event");
    assert_eq!(turn["events"][0]["event_params"]["cached_input_tokens"], 4);
}

#[tokio::test]
async fn unauthorized_refreshes_rotates_and_retries() {
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, ws_frames) = spawn_ws_server(2, Arc::clone(&ws_capture), true).await;
    let http_capture = Arc::new(Mutex::new(Vec::new()));
    let (http_addr, _http_task) = spawn_http_server(Arc::clone(&http_capture), true, 2).await;
    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{http_addr}/backend-api/"),
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        auth_base_url: format!("http://{http_addr}"),
        companion_enabled: false,
        ..CodexConfig::default()
    });
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "thread-s3".to_owned(),
        cache_key: "cache-s3".to_owned(),
    };
    let request =
        NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
            .unwrap();
    let mut stream = provider.chat_native(request.clone(), &ctx).await.unwrap();
    while let Some(item) = stream.next().await {
        item.unwrap();
    }
    assert_eq!(ws_frames.lock().unwrap().len(), 2);
    let requests = http_capture.lock().unwrap();
    let refresh = requests
        .iter()
        .find(|request| request.path == "/oauth/token")
        .unwrap();
    let body: Value = serde_json::from_slice(&refresh.body).unwrap();
    assert_eq!(body["client_id"], "app_EMoamEEZ73f0CkXaXp7hrann");
    assert_eq!(body["refresh_reason"], "unauthorized_recovery");
    let updates = provider.poll_token_updates();
    assert!(updates.iter().any(|(_, extra)| {
        extra.get("refresh_token").and_then(Value::as_str) == Some("new-refresh")
    }));
}

fn logical_request() -> Value {
    let records = fixture_records();
    let frames = records
        .iter()
        .filter(|record| record.kind == "ws_frame")
        .collect::<Vec<_>>();
    let prewarm: Value = serde_json::from_str(frames[0].text.as_deref().unwrap()).unwrap();
    let formal: Value = serde_json::from_str(frames[1].text.as_deref().unwrap()).unwrap();
    let mut logical = formal.clone();
    let object = logical.as_object_mut().unwrap();
    object.remove("type");
    object.remove("generate");
    object.remove("previous_response_id");
    let mut input = prewarm["input"].as_array().unwrap().clone();
    input.extend(object["input"].as_array().unwrap().clone());
    object.insert("input".to_owned(), Value::Array(input));
    logical
}

fn fixture_records() -> Vec<CaptureRecord> {
    include_str!("fixtures/s3_tool_sol.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn golden_headers() -> Vec<(String, String)> {
    fixture_records()
        .into_iter()
        .find(|record| record.kind == "ws_handshake")
        .unwrap()
        .headers
}

fn test_account(proxy: std::net::SocketAddr) -> Account {
    let identity = CodexIdentity {
        installation_id: "0cc826ea-0d19-44bd-8a8f-6adbe61bfc80".to_owned(),
        originator: "codex_exec".to_owned(),
        client_version: "0.170.0".to_owned(),
        os_type: "Debian".to_owned(),
        os_version: "13.0.0".to_owned(),
        arch: "x86_64".to_owned(),
        terminal: "xterm-256color".to_owned(),
        timezone: "Etc/UTC".to_owned(),
        home_dir: "/root".to_owned(),
    };
    let mut extra = identity
        .to_extra()
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    extra.insert(
        "access_token".to_owned(),
        Value::String("fake-access".to_owned()),
    );
    extra.insert(
        "refresh_token".to_owned(),
        Value::String("fake-refresh".to_owned()),
    );
    extra.insert("id_token".to_owned(), Value::String(jwt()));
    extra.insert(
        "chatgpt_account_id".to_owned(),
        Value::String("acct-golden-0000".to_owned()),
    );
    extra.insert("proxy".to_owned(), Value::String(format!("http://{proxy}")));
    Account {
        account_id: "codex-test".to_owned(),
        provider: "codex".to_owned(),
        max_concurrency: 2,
        disabled: false,
        created_at: 0,
        extra,
    }
}

fn jwt() -> String {
    let payload = URL_SAFE_NO_PAD.encode(r#"{"email":"golden@example.com","exp":4102444800}"#);
    format!("x.{payload}.x")
}

fn golden_user_agent() -> &'static str {
    "codex_exec/0.170.0 (Debian 13.0.0; x86_64) xterm-256color (codex_exec; 0.170.0)"
}

fn websocket_config() -> WebSocketConfig {
    let mut extensions = ExtensionsConfig::default();
    extensions.permessage_deflate = Some(DeflateConfig::default());
    let mut config = WebSocketConfig::default();
    config.extensions = extensions;
    config
}

async fn spawn_ws_server(
    expected: usize,
    capture: Arc<Mutex<Vec<Value>>>,
    reject_first: bool,
) -> (std::net::SocketAddr, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task_capture = Arc::clone(&capture);
    tokio::spawn(async move {
        if reject_first {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        }
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket =
            tokio_tungstenite::accept_async_with_config(stream, Some(websocket_config()))
                .await
                .unwrap();
        for index in 1..=expected {
            let text = match socket.next().await {
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(other)) => panic!("WS 非文本消息：{other:?}"),
                Some(Err(error)) => panic!("WS 读取错误：{error}"),
                None => panic!("WS 提前结束"),
            };
            let value: Value = serde_json::from_str(&text).unwrap();
            task_capture.lock().unwrap().push(value);
            let output = if index == 2 {
                vec![
                    serde_json::json!({"type": "function_call", "id": "fc", "call_id": "call_golden_1", "name": "exec", "arguments": "{}"}),
                ]
            } else {
                Vec::new()
            };
            let completed = serde_json::json!({
                "type": "response.completed",
                "response": {
                    "id": format!("resp_golden_{index:03}"),
                    "output": output,
                    "usage": {
                        "input_tokens": 10,
                        "input_tokens_details": {"cached_tokens": 4},
                        "output_tokens": 3,
                        "output_tokens_details": {"reasoning_tokens": 2}
                    }
                }
            });
            socket
                .send(Message::Text(completed.to_string().into()))
                .await
                .unwrap();
        }
    });
    (addr, capture)
}

async fn spawn_http_server(
    capture: Arc<Mutex<Vec<HttpRequest>>>,
    reject_first: bool,
    expected: usize,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        for index in 0..expected {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let request = read_http_request(&mut stream).await;
            let path = request.path.clone();
            capture.lock().unwrap().push(request);
            let (status, content_type, body) = if reject_first && index == 0 {
                (
                    401,
                    "application/json",
                    r#"{"error":{"code":"unauthorized"}}"#.to_owned(),
                )
            } else if path == "/oauth/token" {
                (
                    200,
                    "application/json",
                    serde_json::json!({
                        "access_token": jwt(),
                        "refresh_token": "new-refresh",
                        "id_token": "new-id"
                    })
                    .to_string(),
                )
            } else if path.ends_with("/responses") {
                (200, "text/event-stream", "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_http\",\"output\":[],\"usage\":{\"input_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":4},\"output_tokens\":3,\"output_tokens_details\":{\"reasoning_tokens\":2}}}}\n\n".to_owned())
            } else {
                (200, "application/json", "{}".to_owned())
            };
            let response = format!(
                "HTTP/1.1 {status} OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nx-codex-turn-state: route\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    (addr, task)
}

async fn spawn_proxy() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buffer = [0_u8; 1024];
                while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = client.read(&mut buffer).await.unwrap();
                    if read == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buffer[..read]);
                }
                let target = String::from_utf8(raw)
                    .unwrap()
                    .split(' ')
                    .nth(1)
                    .unwrap()
                    .to_owned();
                let mut upstream = TcpStream::connect(target).await.unwrap();
                client
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await
                    .unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });
    addr
}

async fn read_http_request(stream: &mut TcpStream) -> HttpRequest {
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut buffer).await.unwrap();
        assert!(read > 0);
        raw.extend_from_slice(&buffer[..read]);
        if let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let head = String::from_utf8(raw[..header_end].to_vec()).unwrap();
    let mut lines = head.lines();
    let mut first = lines.next().unwrap().split(' ');
    let method = first.next().unwrap().to_owned();
    let path = first.next().unwrap().to_owned();
    let headers = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect::<Vec<_>>();
    let content_length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    while raw.len() < header_end + content_length {
        let read = stream.read(&mut buffer).await.unwrap();
        assert!(read > 0);
        raw.extend_from_slice(&buffer[..read]);
    }
    HttpRequest {
        method,
        path,
        headers,
        body: raw[header_end..header_end + content_length].to_vec(),
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> &'a str {
    headers
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .unwrap()
}
