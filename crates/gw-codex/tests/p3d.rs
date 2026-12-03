use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use futures::{SinkExt, StreamExt};
use gw_core::account::Account;
use gw_core::provider::{CallCtx, NativeItem, NativeRequest, Provider};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tungstenite::extensions::compression::deflate::DeflateConfig;
use tungstenite::extensions::ExtensionsConfig;

use gw_codex::config::CodexConfig;
use gw_codex::identity::CodexIdentity;
use gw_codex::provider::CodexProvider;

#[derive(Clone)]
enum Action {
    Complete,
    PreviousNotFound,
    ConnectionLimit,
    CreatedThenFailed,
    Stall,
    Close,
    SlowComplete(u64),
}

#[tokio::test]
async fn completed_then_drop_then_third_turn_is_full() {
    let (addr, server, forms) = spawn_ws(vec![
        vec![Action::Complete, Action::Stall],
        vec![Action::Complete],
    ])
    .await;
    let provider = Arc::new(test_provider(addr, 2_000));
    let ctx = test_context("drop-after-complete");
    run_turn(provider.clone(), ctx.clone()).await.unwrap();
    let mut stream = provider
        .chat_native(test_request(), &ctx)
        .await
        .unwrap();
    stream.next().await.unwrap().unwrap();
    stream.next().await.unwrap().unwrap();
    drop(stream);
    run_turn(provider, ctx).await.unwrap();
    let forms = forms.lock().unwrap().clone();
    assert_eq!(forms.len(), 3);
    assert_eq!(forms[2].2["input"].as_array().unwrap().len(), 1);
    assert_eq!(forms[2].2["previous_response_id"], "prewarm-2");
    server.await.unwrap();
}

#[tokio::test]
async fn same_thread_requests_are_serial() {
    let (addr, server, forms) = spawn_ws(vec![vec![
        Action::SlowComplete(500),
        Action::Complete,
    ]])
    .await;
    let provider = Arc::new(test_provider(addr, 2_000));
    let ctx = test_context("serial");
    let first = tokio::spawn(run_turn(provider.clone(), ctx.clone()));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let second = tokio::spawn(run_turn(provider, ctx));
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    let forms = forms.lock().unwrap().clone();
    assert_eq!(forms.len(), 2);
    assert!(forms[1].0 >= forms[0].0 + 400, "第二轮必须等第一轮完成");
    server.await.unwrap();
}

#[tokio::test]
async fn error_after_first_event_invalidates_incremental_state() {
    let (addr, server, forms) = spawn_ws(vec![
        vec![Action::Complete, Action::CreatedThenFailed],
        vec![Action::Complete],
    ])
    .await;
    let provider = Arc::new(test_provider(addr, 2_000));
    let ctx = test_context("stream-error");
    run_turn(provider.clone(), ctx.clone()).await.unwrap();
    let error = run_turn(provider.clone(), ctx.clone()).await.unwrap_err();
    assert!(error.delivery.may_have_executed());
    tokio::task::yield_now().await;
    run_turn(provider, ctx).await.unwrap();
    let forms = forms.lock().unwrap().clone();
    assert_eq!(forms[2].2["input"].as_array().unwrap().len(), 1);
    assert_eq!(forms[2].2["previous_response_id"], "prewarm-2");
    server.await.unwrap();
}

#[tokio::test]
async fn idle_sessions_and_lru_are_reclaimed() {
    let (addr, server, _) = spawn_ws(vec![
        vec![Action::Complete],
        vec![Action::Complete],
        vec![Action::Complete],
    ])
    .await;
    let mut config = test_config(addr);
    config.transport.idle_timeout = std::time::Duration::from_millis(40);
    config.session_reap_interval = std::time::Duration::ZERO;
    config.session_lru_limit = 2;
    let provider = Arc::new(CodexProvider::new(config));
    for thread in ["reap-a", "reap-b", "reap-c"] {
        run_turn(provider.clone(), test_context(thread)).await.unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    provider.reap_sessions_now();
    assert_eq!(provider.session_resource_counts_for_test(), (0, 0, 0));
    server.await.unwrap();
}

#[tokio::test]
async fn websocket_idle_timeout_after_first_event() {
    let (addr, server, _) = spawn_ws(vec![vec![Action::Stall], vec![Action::Complete]]).await;
    let provider = Arc::new(test_provider(addr, 40));
    let ctx = test_context("ws-idle");
    let mut stream = provider
        .chat_native(test_request(), &ctx)
        .await
        .unwrap();
    stream.next().await.unwrap().unwrap();
    stream.next().await.unwrap().unwrap();
    let error = tokio::time::timeout(std::time::Duration::from_millis(400), stream.next())
        .await
        .expect("首事件后必须触发超时")
        .unwrap()
        .unwrap_err();
    assert!(matches!(error.kind, gw_core::error::UpstreamErrorKind::Network));
    drop(stream);
    run_turn(provider, ctx).await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn http_idle_timeout_after_first_event() {
    let chunks = vec![
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n".to_owned(),
    ];
    let (addr, task) = spawn_http(chunks, "response.incomplete", 500).await;
    let provider = Arc::new(test_http_provider(addr, 40));
    let ctx = test_context("http-idle");
    let mut stream = provider
        .chat_native(test_request(), &ctx)
        .await
        .unwrap();
    stream.next().await.unwrap().unwrap();
    stream.next().await.unwrap().unwrap();
    let error = tokio::time::timeout(std::time::Duration::from_millis(400), stream.next())
        .await
        .expect("HTTP 首事件后必须触发超时")
        .unwrap()
        .unwrap_err();
    assert!(matches!(error.kind, gw_core::error::UpstreamErrorKind::Network));
    drop(stream);
    task.abort();
}

#[tokio::test]
async fn http_multiple_events_per_chunk_and_split_event_are_streamed() {
    let first = "event: response.created\ndata: {\"type\":\"response.created\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":".to_owned();
    let second = "{\"id\":\"resp-http\",\"output\":[],\"usage\":".to_owned();
    let third = "{\"input_tokens\":1,\"output_tokens\":1}}}\n\n".to_owned();
    let (addr, task) = spawn_http(vec![first, second, third], "response.completed", 0).await;
    let provider = Arc::new(test_http_provider(addr, 500));
    let items = run_turn(provider, test_context("http-chunks")).await.unwrap();
    let frames = items
        .iter()
        .filter(|item| matches!(item, NativeItem::Frame(_)))
        .count();
    assert_eq!(frames, 2);
    task.await.unwrap();
}

#[tokio::test]
async fn response_incomplete_is_terminal() {
    let body = "event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp-incomplete\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n".to_owned();
    let (addr, task) = spawn_http(vec![body], "response.incomplete", 0).await;
    let provider = Arc::new(test_http_provider(addr, 500));
    let items = run_turn(provider, test_context("incomplete")).await.unwrap();
    assert!(items.iter().any(|item| matches!(item, NativeItem::Usage(_))));
    assert!(items.iter().any(|item| matches!(item, NativeItem::Frame(_))));
    task.await.unwrap();
}

#[tokio::test]
async fn previous_response_not_found_retries_full_on_same_connection() {
    let (addr, server, forms) = spawn_ws(vec![vec![
        Action::Complete,
        Action::PreviousNotFound,
        Action::Complete,
    ]])
    .await;
    let provider = Arc::new(test_provider(addr, 2_000));
    let ctx = test_context("previous-not-found");
    run_turn(provider.clone(), ctx.clone()).await.unwrap();
    run_turn(provider, ctx).await.unwrap();
    let forms = forms.lock().unwrap().clone();
    assert_eq!(forms.len(), 3);
    assert!(forms[2].2["previous_response_id"].is_null());
    assert_eq!(forms[2].2["input"].as_array().unwrap().len(), 2);
    server.await.unwrap();
}

#[tokio::test]
async fn connection_limit_reconnects_and_sends_full() {
    let (addr, server, forms) = spawn_ws(vec![
        vec![Action::Complete, Action::ConnectionLimit],
        vec![Action::Complete],
    ])
    .await;
    let provider = Arc::new(test_provider(addr, 2_000));
    let ctx = test_context("connection-limit");
    run_turn(provider.clone(), ctx.clone()).await.unwrap();
    run_turn(provider, ctx).await.unwrap();
    let forms = forms.lock().unwrap().clone();
    assert_eq!(forms.len(), 3);
    assert_eq!(forms[2].2["previous_response_id"], "prewarm-2");
    assert_eq!(forms[2].2["input"].as_array().unwrap().len(), 1);
    server.await.unwrap();
}

#[tokio::test]
async fn formal_write_failure_does_not_replay_over_http() {
    let (addr, server, _) = spawn_ws(vec![vec![Action::Close]]).await;
    let (http_addr, http_task) = spawn_http(Vec::new(), "response.completed", 0).await;
    let mut config = test_config(addr);
    config.chatgpt_base_url = format!("http://{http_addr}/backend-api/");
    let provider = Arc::new(CodexProvider::new(config));
    let error = run_turn(provider, test_context("written-no-http"))
        .await
        .unwrap_err();
    assert!(error.delivery.may_have_executed());
    assert!(!http_task.is_finished(), "正式帧已写出后不得改走 HTTP");
    http_task.abort();
    server.await.unwrap();
}

#[tokio::test]
async fn concurrent_401_refreshes_only_once() {
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let refreshes = Arc::new(AtomicUsize::new(0));
    let refresh_count = refreshes.clone();
    let http_task = tokio::spawn(async move {
        for index in 0..3 {
            let (mut stream, _) = http_listener.accept().await.unwrap();
            let (headers, _) = read_http_request(&mut stream).await;
            let path = header(&headers, "x-unused");
            let _ = path;
            if index < 2 {
                write_http(&mut stream, 401, r#"{"error":{"code":"unauthorized"}}"#, "")
                    .await;
            } else {
                refresh_count.fetch_add(1, Ordering::SeqCst);
                write_http(
                    &mut stream,
                    200,
                    &json!({
                        "access_token": jwt(),
                        "refresh_token": "new-refresh",
                        "id_token": "new-id"
                    })
                    .to_string(),
                    "",
                )
                .await;
            }
        }
    });
    let ws_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = ws_listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .await
                .unwrap();
        }
        let mut workers = Vec::new();
        for index in 0..2 {
            let (stream, _) = ws_listener.accept().await.unwrap();
            workers.push(tokio::spawn(serve_ws(stream, index, vec![Action::Complete])));
        }
        for worker in workers {
            worker.await.unwrap();
        }
    });
    let mut config = test_config(ws_addr);
    config.chatgpt_base_url = format!("http://{http_addr}/backend-api/");
    config.auth_base_url = format!("http://{http_addr}");
    let provider = Arc::new(CodexProvider::new(config));
    let first = tokio::spawn(run_turn(provider.clone(), test_context("refresh-a")));
    let second = tokio::spawn(run_turn(provider, test_context("refresh-b")));
    let (first, second) = tokio::join!(first, second);
    first.unwrap().unwrap();
    second.unwrap().unwrap();
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    ws_task.await.unwrap();
    http_task.await.unwrap();
}

async fn run_turn(
    provider: Arc<CodexProvider>,
    ctx: CallCtx,
) -> Result<Vec<NativeItem>, gw_core::error::UpstreamError> {
    let mut stream = provider.chat_native(test_request(), &ctx).await?;
    let mut items = Vec::new();
    while let Some(item) = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
        .await
        .expect("读取上游事件超时")
    {
        items.push(item?);
    }
    Ok(items)
}

fn test_context(thread: &str) -> CallCtx {
    CallCtx {
        account: Arc::new(test_account(spawn_proxy())),
        session_id: thread.to_owned(),
        cache_key: String::new(),
    }
}

fn test_request() -> NativeRequest {
    NativeRequest::from_responses_body(
        json!({
            "model": "gpt-test",
            "stream": true,
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "developer"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "user"}]}
            ],
            "client_metadata": {"turn_id": "turn-test"}
        })
        .to_string(),
        Vec::new(),
    )
    .unwrap()
}

fn test_config(addr: std::net::SocketAddr) -> CodexConfig {
    CodexConfig {
        chatgpt_base_url: format!("http://{addr}/backend-api/"),
        websocket_url: Some(format!("ws://{addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    }
}

fn test_provider(addr: std::net::SocketAddr, idle_ms: u64) -> CodexProvider {
    let mut config = test_config(addr);
    config.transport.idle_timeout = std::time::Duration::from_millis(idle_ms.max(1));
    CodexProvider::new(config)
}

fn test_http_provider(addr: std::net::SocketAddr, idle_ms: u64) -> CodexProvider {
    let mut config = test_config(addr);
    config.websocket_url = Some("ws://127.0.0.1:1/unavailable".to_owned());
    config.transport.connect_timeout = std::time::Duration::from_millis(100);
    config.transport.idle_timeout = std::time::Duration::from_millis(idle_ms.max(1));
    CodexProvider::new(config)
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
    extra.insert("access_token".to_owned(), Value::String("fake-access".to_owned()));
    extra.insert("refresh_token".to_owned(), Value::String("fake-refresh".to_owned()));
    extra.insert("id_token".to_owned(), Value::String(jwt()));
    extra.insert("chatgpt_account_id".to_owned(), Value::String("acct-test".to_owned()));
    extra.insert("proxy".to_owned(), Value::String(format!("http://{proxy}")));
    Account {
        account_id: "codex-test".to_owned(),
        provider: "codex".to_owned(),
        max_concurrency: 8,
        disabled: false,
        created_at: 0,
        extra,
    }
}

fn jwt() -> String {
    let payload = URL_SAFE_NO_PAD.encode(r#"{"email":"test@example.com","exp":4102444800}"#);
    format!("x.{payload}.x")
}

async fn spawn_ws(
    scripts: Vec<Vec<Action>>,
) -> (
    std::net::SocketAddr,
    tokio::task::JoinHandle<()>,
    Arc<Mutex<Vec<(u128, usize, Value)>>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let forms = Arc::new(Mutex::new(Vec::new()));
    let server_forms = forms.clone();
    let task = tokio::spawn(async move {
        let mut workers = Vec::new();
        for (index, script) in scripts.into_iter().enumerate() {
            let (stream, _) = listener.accept().await.unwrap();
            let forms = server_forms.clone();
            workers.push(tokio::spawn(async move {
                serve_ws_with_forms(stream, index, script, forms).await;
            }));
        }
        for worker in workers {
            worker.await.unwrap();
        }
    });
    (addr, task, forms)
}

async fn serve_ws(stream: TcpStream, index: usize, actions: Vec<Action>) {
    let forms = Arc::new(Mutex::new(Vec::new()));
    serve_ws_with_forms(stream, index, actions, forms).await;
}

async fn serve_ws_with_forms(
    stream: TcpStream,
    index: usize,
    actions: Vec<Action>,
    forms: Arc<Mutex<Vec<(u128, usize, Value)>>>,
) {
    let started = std::time::Instant::now();
    let mut socket = tokio_tungstenite::accept_async_with_config(stream, Some(websocket_config()))
        .await
        .unwrap();
    let prewarm: Value = read_json_frame(&mut socket).await;
    assert_eq!(prewarm["generate"], false);
    send_json(
        &mut socket,
        &json!({
            "type": "response.completed",
            "response": {"id": format!("prewarm-{}", index + 1), "output": [], "usage": usage()}
        }),
    )
    .await;
    for (action_index, action) in actions.into_iter().enumerate() {
        let formal = read_json_frame(&mut socket).await;
        forms
            .lock()
            .unwrap()
            .push((started.elapsed().as_millis(), action_index, formal));
        match action {
            Action::Complete => send_completed(&mut socket, index).await,
            Action::SlowComplete(delay) => {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                send_completed(&mut socket, index).await;
            }
            Action::PreviousNotFound => {
                send_json(&mut socket, &error_event("previous_response_not_found", 400)).await;
            }
            Action::ConnectionLimit => {
                send_json(&mut socket, &error_event("websocket_connection_limit_reached", 400))
                    .await;
            }
            Action::CreatedThenFailed => {
                send_json(&mut socket, &json!({"type": "response.created"})).await;
                send_json(&mut socket, &error_event("server_error", 500)).await;
            }
            Action::Stall => {
                send_json(&mut socket, &json!({"type": "response.created"})).await;
                let _ = socket.next().await;
                return;
            }
            Action::Close => return,
        }
    }
}

fn error_event(code: &str, status: u16) -> Value {
    json!({
        "type": "error",
        "status": status,
        "error": {"type": "invalid_request_error", "code": code, "message": "test error"}
    })
}

async fn send_completed(
    socket: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    index: usize,
) {
    send_json(
        socket,
        &json!({
            "type": "response.completed",
            "response": {"id": format!("response-{}", index + 1), "output": [], "usage": usage()}
        }),
    )
    .await;
}

fn usage() -> Value {
    json!({
        "input_tokens": 10,
        "input_tokens_details": {"cached_tokens": 4},
        "output_tokens": 3,
        "output_tokens_details": {"reasoning_tokens": 2}
    })
}

async fn read_json_frame(
    socket: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
) -> Value {
    match socket.next().await.unwrap().unwrap() {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("非文本帧：{other:?}"),
    }
}

async fn send_json(
    socket: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    value: &Value,
) {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

fn websocket_config() -> WebSocketConfig {
    let mut extensions = ExtensionsConfig::default();
    extensions.permessage_deflate = Some(DeflateConfig::default());
    let mut config = WebSocketConfig::default();
    config.extensions = extensions;
    config
}

async fn spawn_http(
    chunks: Vec<String>,
    terminal_type: &str,
    trailing_delay_ms: u64,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let terminal_type = terminal_type.to_owned();
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut stream).await;
        let headers = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
        stream.write_all(headers.as_bytes()).await.unwrap();
        for chunk in &chunks {
            stream.write_all(chunk.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        if chunks.is_empty() {
            let body = format!("event: {terminal_type}\ndata: {{\"type\":\"{terminal_type}\",\"response\":{{\"id\":\"resp-http\",\"output\":[],\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}}}\n\n");
            let _ = body;
        }
        tokio::time::sleep(std::time::Duration::from_millis(trailing_delay_ms)).await;
    });
    (addr, task)
}

async fn write_http(stream: &mut TcpStream, status: u16, body: &str, content_type: &str) {
    let content_type = if content_type.is_empty() {
        "application/json"
    } else {
        content_type
    };
    let response = format!(
        "HTTP/1.1 {status} OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

async fn read_http_request(stream: &mut TcpStream) -> (Vec<(String, String)>, Vec<u8>) {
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
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect::<Vec<_>>();
    let content_length = header(&headers, "content-length")
        .map(|value| value.parse::<usize>().unwrap())
        .unwrap_or(0);
    while raw.len() < header_end + content_length {
        let read = stream.read(&mut buffer).await.unwrap();
        assert!(read > 0);
        raw.extend_from_slice(&buffer[..read]);
    }
    (headers, raw[header_end..header_end + content_length].to_vec())
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}


fn spawn_proxy() -> std::net::SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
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
