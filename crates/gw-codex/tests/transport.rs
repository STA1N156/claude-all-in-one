use std::sync::{Arc, Mutex};

use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tungstenite::extensions::compression::deflate::DeflateConfig;
use tungstenite::extensions::ExtensionsConfig;

use gw_codex::rewrite::{rewrite, TargetTransport};
use gw_codex::transport::session::{
    CodexSessionManager, SessionEndpoints, SessionOutcome, SessionRequest, SessionTransport,
};
use gw_codex::transport::{TransportConfig, TransportError};
use gw_codex::CodexIdentity;

#[derive(Debug, Deserialize)]
struct CaptureRecord {
    kind: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
    body: Option<String>,
    text: Option<String>,
}

struct Fixture {
    records: Vec<CaptureRecord>,
    identity: CodexIdentity,
    headers: Vec<(String, String)>,
    account_id: String,
    access_token: String,
}

#[derive(Default)]
struct WsCapture {
    handshake: Vec<(String, String)>,
    frames: Vec<Value>,
    frame_texts: Vec<String>,
    negotiated_extensions: Option<String>,
}

#[tokio::test]
async fn s1_session_frames_and_handshake_match_golden() {
    run_ws_golden("s1_text_sol", 2).await;
}

#[tokio::test]
async fn s3_session_emits_tool_increment() {
    run_ws_golden("s3_tool_sol", 3).await;
}

#[tokio::test]
async fn s4_session_prewarms_base_message() {
    run_ws_golden("s4_text_gpt55", 2).await;
}

#[tokio::test]
async fn rejected_websocket_falls_back_to_golden_http() {
    let fixture = Fixture::load("s2_http_fallback_sol");
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_task = tokio::spawn(async move {
        let (mut stream, _) = ws_listener.accept().await.unwrap();
        let _headers = read_http_request(&mut stream).await;
        stream
            .write_all(
                b"HTTP/1.1 426 Upgrade Required\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    });

    let http_capture = Arc::new(Mutex::new(None));
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let capture = Arc::clone(&http_capture);
    let http_task = tokio::spawn(async move {
        let (mut stream, _) = http_listener.accept().await.unwrap();
        let (headers, body) = read_http_request(&mut stream).await;
        let body = zstd::bulk::decompress(&body, 1024 * 1024).unwrap();
        *capture.lock().unwrap() = Some((headers, body));
        let completed = r#"{"type":"response.completed","response":{"id":"resp_http","output":[],"usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":4},"output_tokens":3,"output_tokens_details":{"reasoning_tokens":2}}}}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nx-codex-turn-state: route-http\r\nx-codex-primary-used-percent: 12.5\r\nx-codex-primary-window-minutes: 300\r\nconnection: close\r\n\r\nevent: response.completed\ndata: {completed}\n\n"
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    });

    let body = fixture.request("http").body.clone().unwrap();
    let manager = Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
        test_config(),
        SessionEndpoints {
            websocket_url: format!("ws://{ws_addr}/backend-api/codex/responses"),
            http_url: format!("http://{http_addr}/backend-api/codex/responses"),
        },
    )));
    let mut request = fixture.session_request("s2_http_fallback_sol", Value::Null);
    request.body = body;
    let outcome = run_stream(&manager, request).await.unwrap();
    assert_eq!(outcome.transport, SessionTransport::Http);
    assert_eq!(outcome.turn_state.as_deref(), Some("route-http"));
    assert_eq!(outcome.usage.unwrap().cached_input_tokens, 4);
    assert_eq!(
        outcome.rate_limits[0]
            .primary
            .as_ref()
            .unwrap()
            .window_minutes,
        Some(300)
    );
    assert!(manager.lock().await.session_is_http_only(&fixture.account_id, "thread-s2_http_fallback_sol"));
    ws_task.await.unwrap();
    http_task.await.unwrap();

    let (headers, body) = http_capture.lock().unwrap().take().unwrap();
    let expected = fixture.request("http");
    let expected_body = rewrite(
        expected.body.as_deref().unwrap(),
        &expected.headers,
        TargetTransport::Http,
        &fixture.identity,
        &fixture.account_id,
        &fixture.access_token,
    )
    .unwrap();
    // 真 Codex 的 client_metadata 是 HashMap,键序每个请求都随机,网关也随机打乱;
    // 所以它之前的部分逐字节比对,它本身按语义比对(它是两边的最后一个顶层字段)。
    let actual = String::from_utf8(body).unwrap();
    let (actual_head, actual_metadata) = split_client_metadata(&actual);
    let (expected_head, mut expected_metadata) = split_client_metadata(&expected_body.body);
    // 0.177.3 golden fixture 含旧字段 `mcp_attribution`，0.178.0 协议已彻底移除并由出站白名单剥离。
    if let Some(obj) = expected_metadata.as_object_mut() {
        obj.remove("mcp_attribution");
    }
    assert_eq!(actual_head, expected_head);
    assert_eq!(actual_metadata, expected_metadata);
    let mut expected_header_names = header_names(&expected_body.headers);
    expected_header_names.push("host".to_owned());
    expected_header_names.push("content-length".to_owned());
    assert_eq!(header_names(&headers), expected_header_names);
    assert_eq!(header(&headers, "accept-encoding"), Some("zstd,gzip"));
    assert_eq!(
        header(&headers, "x-codex-installation-id"),
        Some(fixture.identity.installation_id.as_str())
    );
    assert!(header(&headers, "x-codex-exclude-stream-fields").is_some());
    assert!(header(&headers, "x-codex-exclude").is_some());
}

fn split_client_metadata(body: &str) -> (&str, Value) {
    let at = body.find(",\"client_metadata\":").expect("请求体带 client_metadata");
    let metadata = serde_json::from_str::<Value>(body).unwrap()["client_metadata"].clone();
    (&body[..at], metadata)
}

#[allow(clippy::result_large_err)]
async fn run_ws_golden(name: &str, expected_frame_count: usize) {
    let fixture = Fixture::load(name);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let capture = Arc::new(Mutex::new(WsCapture::default()));
    let server_capture = Arc::clone(&capture);
    let scenario_name = name.to_owned();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let callback_capture = Arc::clone(&server_capture);
        let mut socket = tokio_tungstenite::accept_hdr_async_with_config(
            stream,
            move |request: &Request, mut response: Response| {
                let headers = request
                    .headers()
                    .iter()
                    .map(|(name, value)| {
                        (
                            name.as_str().to_owned(),
                            String::from_utf8_lossy(value.as_bytes()).into_owned(),
                        )
                    })
                    .collect::<Vec<_>>();
                callback_capture.lock().unwrap().handshake = headers;
                callback_capture.lock().unwrap().negotiated_extensions = response
                    .headers()
                    .get("sec-websocket-extensions")
                    .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned());
                response
                    .headers_mut()
                    .insert("x-codex-turn-state", "route-ws".parse().unwrap());
                Ok(response)
            },
            Some(websocket_config()),
        )
        .await
        .unwrap();
        while let Some(message) = socket.next().await {
            let Message::Text(text) = message.unwrap() else {
                continue;
            };
            let request: Value = serde_json::from_str(&text).unwrap();
            let index = {
                let mut capture = server_capture.lock().unwrap();
                capture.frames.push(request.clone());
                capture.frame_texts.push(text.to_string());
                capture.frames.len()
            };
            let response_id = format!("resp_golden_{index:03}");
            let output = if scenario_name == "s3_tool_sol" && index == 2 {
                vec![serde_json::json!({
                    "id": "fc_golden_1",
                    "type": "function_call",
                    "status": "completed",
                    "call_id": "call_golden_1",
                    "name": "exec",
                    "arguments": "{}"
                })]
            } else {
                Vec::new()
            };
            let completed = serde_json::json!({
                "type": "response.completed",
                "response": {
                    "id": response_id,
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
            if index == expected_frame_count {
                break;
            }
        }
    });

    let logical = logical_from_prewarm_and_formal(&fixture);
    let manager = Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
        test_config(),
        SessionEndpoints {
            websocket_url: format!("ws://{addr}/backend-api/codex/responses"),
            http_url: format!("http://{addr}/unused"),
        },
    )));
    let first = run_stream(&manager, fixture.session_request(name, logical.clone()))
        .await
        .unwrap();
    assert_eq!(first.transport, SessionTransport::WebSocket);
    assert_eq!(first.turn_state.as_deref(), Some("route-ws"));
    assert_eq!(first.usage.unwrap().cached_input_tokens, 4);

    if expected_frame_count == 3 {
        let third = fixture.frames()[2].clone();
        let mut next = third.clone();
        let mut input = logical["input"].as_array().unwrap().clone();
        input.push(serde_json::json!({
            "id": "fc_golden_1",
            "type": "function_call",
            "status": "completed",
            "call_id": "call_golden_1",
            "name": "exec",
            "arguments": "{}"
        }));
        input.extend(third["input"].as_array().unwrap().clone());
        next["input"] = Value::Array(input);
        let next = without_ws_envelope(next);
        run_stream(&manager, fixture.session_request(name, next))
            .await
            .unwrap();
    }
    server.await.unwrap();
    let capture = capture.lock().unwrap();
    assert_eq!(capture.frames.len(), expected_frame_count);
    let expected = expected_01780_frames(&fixture);
    for (actual, expected) in capture.frames.iter().zip(&expected) {
        assert_eq!(normalized(actual), normalized(expected));
    }
    // 语义之外还要形态一致:顶层键序、turn-metadata 内部键序都照真 Codex(2026-11-19 前是字母序)。
    // 测试喂进去的逻辑请求体本身是字母序的,所以这也验证了网关会按真 Codex 结构体顺序重排。
    for (index, (actual, expected)) in capture.frame_texts.iter().zip(fixture.frame_texts()).enumerate() {
        assert_eq!(top_level_keys(actual), top_level_keys(&expected), "第 {index} 帧顶层键序");
        assert_eq!(turn_metadata_keys(actual), turn_metadata_keys(&expected), "第 {index} 帧 turn-metadata 键序");
    }
    assert_eq!(
        capture.negotiated_extensions.as_deref(),
        Some("permessage-deflate")
    );

    let golden_handshake = fixture.request("ws_handshake");
    let expected_ws = rewrite(
        &fixture.frame_texts()[0],
        &golden_handshake.headers,
        TargetTransport::WsHandshake,
        &fixture.identity,
        &fixture.account_id,
        &fixture.access_token,
    )
    .unwrap();
    let mut expected_ws_names = Vec::with_capacity(expected_ws.headers.len() + 2);
    expected_ws_names.push("host".to_owned());
    for (idx, (hname, _)) in expected_ws.headers.iter().enumerate() {
        if idx == 3 {
            expected_ws_names.push("sec-websocket-key".to_owned());
        }
        expected_ws_names.push(hname.to_ascii_lowercase());
    }
    // B19：无 cookie 首次建连按 `tungstenite` 5 次 `HeaderMap::swap_remove` 布局，
    // `x-codex-installation-id` 位于 `originator` 之后。
    if !expected_ws_names.iter().any(|n| n == "cookie") {
        if let (Some(orig), Some(inst)) = (
            expected_ws_names.iter().position(|n| n == "originator"),
            expected_ws_names
                .iter()
                .position(|n| n == "x-codex-installation-id"),
        ) {
            if inst > orig + 1 {
                let name = expected_ws_names.remove(inst);
                expected_ws_names.insert(orig + 1, name);
            }
        }
    }
    assert_eq!(header_names(&capture.handshake), expected_ws_names);
    for (name, expected_value) in &expected_ws.headers {
        if name.eq_ignore_ascii_case("x-codex-turn-metadata") {
            continue;
        }
        assert_eq!(
            header(&capture.handshake, name),
            Some(expected_value.as_str()),
            "握手头 {name} 不一致"
        );
    }
    let actual_turn = header(&capture.handshake, "x-codex-turn-metadata").unwrap();
    let expected_turn = header(&expected_ws.headers, "x-codex-turn-metadata").unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(actual_turn).unwrap(),
        serde_json::from_str::<Value>(expected_turn).unwrap()
    );
}

fn expected_01780_frames(fixture: &Fixture) -> Vec<Value> {
    let mut frames = fixture.frames();
    for frame in &mut frames {
        // 0.178.0 已彻底移除 `client_metadata.mcp_attribution`，0.177.3 抓包基线里的该键应被白名单剥离。
        if let Some(cm) = frame.get_mut("client_metadata").and_then(Value::as_object_mut) {
            cm.remove("mcp_attribution");
        }
        if let Some(meta_str) = frame
            .pointer("/client_metadata/x-codex-turn-metadata")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            if let Ok(mut meta) = serde_json::from_str::<Value>(&meta_str) {
                if let Some(obj) = meta.as_object_mut() {
                    if obj.get("turn_trigger").and_then(Value::as_str) == Some("exec") {
                        obj.insert("turn_trigger".to_owned(), Value::String("user".to_owned()));
                    }
                    if obj.get("thread_source").and_then(Value::as_str) == Some("exec") {
                        obj.insert("thread_source".to_owned(), Value::String("cli".to_owned()));
                    }
                }
                frame["client_metadata"]["x-codex-turn-metadata"] = Value::String(meta.to_string());
            }
        }
    }
    frames
}

fn logical_from_prewarm_and_formal(fixture: &Fixture) -> Value {
    let prewarm = &fixture.frames()[0];
    let formal = &fixture.frames()[1];
    let mut logical = without_ws_envelope(formal.clone());
    if !prewarm["input"].as_array().unwrap().is_empty() {
        let mut input = prewarm["input"].as_array().unwrap().clone();
        input.extend(logical["input"].as_array().unwrap().clone());
        logical["input"] = Value::Array(input);
    }
    logical
}

fn without_ws_envelope(mut value: Value) -> Value {
    let object = value.as_object_mut().unwrap();
    object.remove("type");
    object.remove("generate");
    object.remove("previous_response_id");
    object
        .get_mut("client_metadata")
        .and_then(Value::as_object_mut)
        .unwrap()
        .remove("x-codex-ws-stream-request-start-ms");
    value
}

fn normalized(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(metadata) = value["client_metadata"].as_object_mut() {
        metadata.remove("x-codex-ws-stream-request-start-ms");
        metadata.remove("x-codex-turn-state");
    }
    if let Some(turn) = value["client_metadata"]["x-codex-turn-metadata"].as_str() {
        let mut turn: Value = serde_json::from_str(turn).unwrap();
        if let Some(obj) = turn.as_object_mut() {
            obj.remove("analytics_enabled");
        }
        value["client_metadata"]["x-codex-turn-metadata"] = turn;
    }
    value
}

fn websocket_config() -> WebSocketConfig {
    let mut extensions = ExtensionsConfig::default();
    extensions.permessage_deflate = Some(DeflateConfig::default());
    let mut config = WebSocketConfig::default();
    config.extensions = extensions;
    config
}

fn test_config() -> TransportConfig {
    TransportConfig {
        connect_timeout: std::time::Duration::from_secs(2),
        idle_timeout: std::time::Duration::from_secs(2),
        ..TransportConfig::default()
    }
}

async fn run_stream(
    manager: &Arc<tokio::sync::Mutex<CodexSessionManager>>,
    request: SessionRequest,
) -> Result<SessionOutcome, TransportError> {
    let mut stream = CodexSessionManager::stream(manager.clone(), request).await?;
    while let Some(event) = stream.next().await {
        event?;
    }
    stream
        .take_outcome()
        .ok_or_else(|| TransportError::Protocol("生产流缺少完成状态".to_owned()))
}

impl Fixture {
    fn load(name: &str) -> Self {
        let raw = match name {
            "s1_text_sol" => include_str!("fixtures/s1_text_sol.jsonl"),
            "s2_http_fallback_sol" => include_str!("fixtures/s2_http_fallback_sol.jsonl"),
            "s3_tool_sol" => include_str!("fixtures/s3_tool_sol.jsonl"),
            "s4_text_gpt55" => include_str!("fixtures/s4_text_gpt55.jsonl"),
            _ => panic!("未知 fixture"),
        };
        let records: Vec<CaptureRecord> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let handshake = records
            .iter()
            .find(|record| record.kind == "ws_handshake")
            .unwrap();
        let turn: Value =
            serde_json::from_str(header(&handshake.headers, "x-codex-turn-metadata").unwrap())
                .unwrap();
        let account_id = header(&handshake.headers, "chatgpt-account-id")
            .unwrap()
            .to_owned();
        let access_token = header(&handshake.headers, "authorization")
            .unwrap()
            .strip_prefix("Bearer ")
            .unwrap()
            .to_owned();
        Self {
            identity: CodexIdentity {
                installation_id: turn["installation_id"].as_str().unwrap().to_owned(),
                originator: gw_codex::identity::DEFAULT_CODEX_ORIGINATOR.to_owned(),
                client_version: "0.177.3".to_owned(),
                os_type: "Debian".to_owned(),
                os_version: "13.0.0".to_owned(),
                arch: "x86_64".to_owned(),
                terminal: "xterm-256color".to_owned(),
                timezone: "Etc/UTC".to_owned(),
                home_dir: "/root".to_owned(),
            },
            headers: handshake.headers.clone(),
            account_id,
            access_token,
            records,
        }
    }

    fn request(&self, kind: &str) -> &CaptureRecord {
        self.records
            .iter()
            .find(|record| record.kind == kind)
            .unwrap()
    }

    fn frame_texts(&self) -> Vec<String> {
        self.records
            .iter()
            .filter(|record| record.kind == "ws_frame")
            .map(|record| record.text.clone().unwrap())
            .collect()
    }

    fn frames(&self) -> Vec<Value> {
        self.records
            .iter()
            .filter(|record| record.kind == "ws_frame")
            .map(|record| serde_json::from_str(record.text.as_deref().unwrap()).unwrap())
            .collect()
    }

    fn session_request(&self, name: &str, body: Value) -> SessionRequest {
        SessionRequest {
            account_id: self.account_id.clone(),
            thread_id: format!("thread-{name}"),
            turn_id: "turn-1".to_owned(),
            identity: self.identity.clone(),
            access_token: self.access_token.clone(),
            client_headers: self.headers.clone(),
            body: body.to_string(),
            wrapped_lite_function_names: Vec::new(),
            rendered_payload: None,
        }
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn header_names(headers: &[(String, String)]) -> Vec<String> {
    headers
        .iter()
        .map(|(name, _)| name.to_ascii_lowercase())
        .collect()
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
    (
        headers,
        raw[header_end..header_end + content_length].to_vec(),
    )
}

/// 按出现顺序取 JSON object 的顶层键(`serde_json::Value` 不保序,只能自己走一遍)。
fn top_level_keys(text: &str) -> Vec<String> {
    struct Keys(Vec<String>);
    impl<'de> serde::Deserialize<'de> for Keys {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct KeysVisitor;
            impl<'de> serde::de::Visitor<'de> for KeysVisitor {
                type Value = Keys;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("object")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Keys, A::Error> {
                    let mut keys = Vec::new();
                    while let Some((key, _)) = map.next_entry::<String, serde::de::IgnoredAny>()? {
                        keys.push(key);
                    }
                    Ok(Keys(keys))
                }
            }
            deserializer.deserialize_map(KeysVisitor)
        }
    }
    serde_json::from_str::<Keys>(text).unwrap().0
}

fn turn_metadata_keys(frame: &str) -> Vec<String> {
    let value: Value = serde_json::from_str(frame).unwrap();
    value["client_metadata"]["x-codex-turn-metadata"]
        .as_str()
        .map(top_level_keys)
        .unwrap_or_default()
}

#[tokio::test]
async fn account_transport_pool_reuses_http_connection_and_isolates_cookies_per_account() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let tcp_accepts = Arc::new(AtomicUsize::new(0));
    let seen_cookies = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let accepts_srv = Arc::clone(&tcp_accepts);
    let cookies_srv = Arc::clone(&seen_cookies);

    let server = tokio::spawn(async move {
        // 预期 2 条 TCP 连接（acct-a 复用 1 条跑 2 个请求，acct-b 另建 1 条跑 1 个请求）。
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let cookies_conn = Arc::clone(&cookies_srv);
            tokio::spawn(async move {
                loop {
                    let mut raw = Vec::new();
                    let mut buf = [0_u8; 4096];
                    let header_end = loop {
                        let n = match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&raw[..header_end]);
                    let hdrs: Vec<(String, String)> = head
                        .lines()
                        .skip(1)
                        .filter_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            Some((k.trim().to_owned(), v.trim().to_owned()))
                        })
                        .collect();
                    let tag = header(&hdrs, "x-test-acct").unwrap_or("").to_owned();
                    let cookie = header(&hdrs, "cookie").map(ToOwned::to_owned);
                    cookies_conn.lock().unwrap().push((tag.clone(), cookie));
                    let set_cookie = format!("__cf_bm=tok-{tag}; Path=/");
                    let body = format!("{{\"ok\":\"{tag}\"}}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nset-cookie: {set_cookie}\r\ncontent-length: {}\r\nconnection: keep-alive\r\n\r\n{body}",
                        body.len()
                    );
                    if stream.write_all(resp.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });

    let pool = Arc::new(gw_codex::transport::AccountTransportPool::new());
    let cfg = TransportConfig {
        pool: Some(Arc::clone(&pool)),
        ..TransportConfig::default()
    };
    let url = format!("http://{addr}/backend-api/wham/usage");

    // acct-a 第 1 次：拿 Set-Cookie
    let r1 = pool
        .http_get(
            "acct-a",
            &url,
            vec![("x-test-acct".to_owned(), "a1".to_owned())],
            &cfg,
        )
        .await
        .unwrap();
    assert_eq!(r1.status, 200);
    let _ = r1.into_bytes().await.unwrap();

    // acct-a 第 2 次：应复用同一条 TCP 连接并自动携带 __cf_bm=tok-a1
    let r2 = pool
        .http_get(
            "acct-a",
            &url,
            vec![("x-test-acct".to_owned(), "a2".to_owned())],
            &cfg,
        )
        .await
        .unwrap();
    assert_eq!(r2.status, 200);
    let _ = r2.into_bytes().await.unwrap();

    // acct-b：独立连接池与 Cookie Jar，绝不能看到 acct-a 的 cookie
    let r3 = pool
        .http_get(
            "acct-b",
            &url,
            vec![("x-test-acct".to_owned(), "b1".to_owned())],
            &cfg,
        )
        .await
        .unwrap();
    assert_eq!(r3.status, 200);
    let _ = r3.into_bytes().await.unwrap();

    server.await.unwrap();
    assert_eq!(
        tcp_accepts.load(Ordering::SeqCst),
        2,
        "acct-a 两次请求应复用同一条 HTTP/1.1 长连接，acct-b 应隔离新建"
    );
    let recorded = seen_cookies.lock().unwrap().clone();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0], ("a1".to_owned(), None));
    assert_eq!(
        recorded[1],
        ("a2".to_owned(), Some("__cf_bm=tok-a1".to_owned()))
    );
    assert_eq!(recorded[2], ("b1".to_owned(), None));

    // 代理变更应立即驱逐 acct-a
    assert!(pool.sync_account_proxy("acct-a", Some("http://127.0.0.1:19999")));
    assert_eq!(pool.account_count(), 1);
}

#[tokio::test]
async fn http_decodes_zstd_and_gzip_responses_end_to_end() {
    use std::io::Write;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let payload = r#"{"status":"ok","items":[1,2,3]}"#;
    let zstd_body = zstd::bulk::compress(payload.as_bytes(), 3).unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(payload.as_bytes()).unwrap();
    let gzip_body = gz.finish().unwrap();

    let zstd_srv = zstd_body.clone();
    let gzip_srv = gzip_body.clone();
    let server = tokio::spawn(async move {
        for (enc, body) in [("zstd", zstd_srv), ("gzip", gzip_srv)] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-encoding: {enc}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
        }
    });

    let cfg = test_config();
    let url = format!("http://{addr}/backend-api/codex/models");
    for _ in 0..2 {
        let resp = gw_codex::transport::http::get(
            &url,
            vec![("accept-encoding".to_owned(), "zstd,gzip".to_owned())],
            &cfg,
        )
        .await
        .unwrap();
        assert_eq!(resp.status, 200);
        let bytes = resp.into_bytes().await.unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), payload);
    }
    server.await.unwrap();
}

#[tokio::test]
async fn ws_idle_connection_answers_server_ping_and_detects_server_close() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let pong_received = Arc::new(Mutex::new(None::<Vec<u8>>));
    let pong_srv = Arc::clone(&pong_received);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        ws.send(Message::Ping(b"idle-ping".to_vec().into()))
            .await
            .unwrap();
        if let Some(Ok(Message::Pong(data))) = ws.next().await {
            *pong_srv.lock().unwrap() = Some(data.to_vec());
        }
        ws.send(Message::Close(None)).await.unwrap();
    });

    let headers = vec![
        ("Connection".to_owned(), "Upgrade".to_owned()),
        ("Upgrade".to_owned(), "websocket".to_owned()),
        ("Sec-WebSocket-Version".to_owned(), "13".to_owned()),
        ("user-agent".to_owned(), "codex-tui/0.177.3".to_owned()),
    ];
    let ws = gw_codex::transport::ws::WsConnection::connect(
        &format!("ws://{addr}/backend-api/codex/responses"),
        headers,
        &test_config(),
    )
    .await
    .unwrap();

    // 完全不调用 next_text()（模拟空闲态）：后台驱动必须自动回 Pong 并感知 Close。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !ws.is_closed() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    server.await.unwrap();
    assert_eq!(
        pong_received.lock().unwrap().as_deref(),
        Some(&b"idle-ping"[..])
    );
    assert!(ws.is_closed(), "服务端主动 Close 后空闲 WS 必须立即标记已关闭");
}

#[tokio::test]
async fn ws_without_deflate_negotiation_exchanges_uncompressed_text() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        // accept_async 不协商 permessage-deflate
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let Some(Ok(Message::Text(text))) = ws.next().await else {
            panic!("未收到未压缩文本帧");
        };
        assert_eq!(text.as_str(), r#"{"ping":"plain"}"#);
        ws.send(Message::Text(r#"{"pong":"plain"}"#.into()))
            .await
            .unwrap();
    });

    let headers = vec![
        ("Connection".to_owned(), "Upgrade".to_owned()),
        ("Upgrade".to_owned(), "websocket".to_owned()),
        ("Sec-WebSocket-Version".to_owned(), "13".to_owned()),
        (
            "sec-websocket-extensions".to_owned(),
            "permessage-deflate; client_max_window_bits".to_owned(),
        ),
    ];
    let mut ws = gw_codex::transport::ws::WsConnection::connect(
        &format!("ws://{addr}/backend-api/codex/responses"),
        headers,
        &test_config(),
    )
    .await
    .unwrap();
    ws.send_text(
        r#"{"ping":"plain"}"#.to_owned(),
        std::time::Duration::from_secs(2),
    )
    .await
    .unwrap();
    let reply = ws
        .next_text(std::time::Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(reply.as_deref(), Some(r#"{"pong":"plain"}"#));
    server.await.unwrap();
}

#[tokio::test]
async fn ws_non_101_reads_json_error_body_and_cf_mitigated_header() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let json_body = r#"{"error":{"code":"deactivated_workspace","message":"Payment Required"}}"#;

    let server = tokio::spawn(async move {
        // 第 1 次：402 + JSON 错误体
        let (mut s1, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s1).await;
        let r1 = format!(
            "HTTP/1.1 402 Payment Required\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{json_body}",
            json_body.len()
        );
        s1.write_all(r1.as_bytes()).await.unwrap();

        // 第 2 次：403 + cf-mitigated: challenge + 空体
        let (mut s2, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s2).await;
        s2.write_all(
            b"HTTP/1.1 403 Forbidden\r\ncf-mitigated: challenge\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    });

    let headers = vec![
        ("Connection".to_owned(), "Upgrade".to_owned()),
        ("Upgrade".to_owned(), "websocket".to_owned()),
        ("Sec-WebSocket-Version".to_owned(), "13".to_owned()),
        ("user-agent".to_owned(), "codex-tui/0.177.3".to_owned()),
    ];
    let url = format!("ws://{addr}/backend-api/codex/responses");

    let err1 = gw_codex::transport::ws::WsConnection::connect(&url, headers.clone(), &test_config())
        .await
        .err()
        .expect("402 应报错");
    assert_eq!(err1.status_code(), Some(402));
    match err1 {
        TransportError::UpstreamStatus { status, message, .. } => {
            assert_eq!(status, 402);
            assert_eq!(message, json_body);
        }
        other => panic!("预期 UpstreamStatus，实际 {other:?}"),
    }

    let err2 = gw_codex::transport::ws::WsConnection::connect(&url, headers, &test_config())
        .await
        .err()
        .expect("403 应报错");
    assert_eq!(err2.status_code(), Some(403));
    assert!(err2.is_cloudflare_mitigated());

    server.await.unwrap();
}

#[tokio::test]
async fn connect_tunnel_percent_decodes_proxy_basic_auth() {
    use base64::Engine;

    let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target_listener.local_addr().unwrap();
    let target_task = tokio::spawn(async move {
        let (mut stream, _) = target_listener.accept().await.unwrap();
        let _ = read_http_request(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
            .await
            .unwrap();
    });

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let captured_auth = Arc::new(Mutex::new(None::<String>));
    let auth_srv = Arc::clone(&captured_auth);
    let proxy_task = tokio::spawn(async move {
        let (mut client, _) = proxy_listener.accept().await.unwrap();
        let (headers, _) = read_http_request(&mut client).await;
        *auth_srv.lock().unwrap() = header(&headers, "proxy-authorization").map(ToOwned::to_owned);
        let mut upstream = TcpStream::connect(target_addr).await.unwrap();
        client
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .await
            .unwrap();
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    });

    let mut cfg = test_config();
    cfg.proxy_url = Some(format!("http://user%40org:p%3As%2Fw%25d@{proxy_addr}"));
    let resp = gw_codex::transport::http::get(
        &format!("http://{target_addr}/ping"),
        Vec::new(),
        &cfg,
    )
    .await
    .unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.into_bytes().await.unwrap(), b"ok");
    proxy_task.await.unwrap();
    target_task.await.unwrap();

    let raw_auth = captured_auth.lock().unwrap().clone().expect("缺少 Proxy-Authorization");
    let b64 = raw_auth.strip_prefix("Basic ").unwrap();
    let decoded = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
    assert_eq!(String::from_utf8(decoded).unwrap(), "user@org:p:s/w%d");
}

#[tokio::test]
async fn http_ttfb_timeout_is_post_submit_while_proxy_stall_is_pre_submit() {
    // 1. 服务端接收完 POST 请求后卡住不回响应头 -> TTFB 超时必须为 post-submit Timeout（!is_pre_submit_timeout）
    let ttfb_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ttfb_addr = ttfb_listener.local_addr().unwrap();
    let ttfb_task = tokio::spawn(async move {
        let (mut stream, _) = ttfb_listener.accept().await.unwrap();
        let _ = read_http_request(&mut stream).await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    });

    let mut cfg = test_config();
    cfg.ttfb_timeout = std::time::Duration::from_millis(60);
    let err = gw_codex::transport::http::post(
        &format!("http://{ttfb_addr}/backend-api/codex/responses"),
        vec![("content-type".to_owned(), "application/json".to_owned())],
        b"{}".to_vec(),
        &cfg,
    )
    .await
    .err()
    .expect("TTFB 超时应报错");
    assert!(matches!(err, TransportError::Timeout));
    assert!(
        !err.is_pre_submit_timeout(),
        "POST 已发出后的 TTFB 超时不得标记为 pre-submit"
    );
    assert!(
        !err.is_pre_submit_error(),
        "POST 已发出后的 TTFB 超时不得标记为 pre-submit 错误"
    );
    ttfb_task.abort();

    // 2. 代理 CONNECT 阶段卡住不回 200 -> 建连超时必须为 ConnectTimeout（is_pre_submit_timeout）
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_task = tokio::spawn(async move {
        let (_stream, _) = proxy_listener.accept().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    });

    let mut cfg = test_config();
    cfg.connect_timeout = std::time::Duration::from_millis(60);
    cfg.proxy_url = Some(format!("http://{proxy_addr}"));
    let err = gw_codex::transport::http::post(
        "http://127.0.0.1:9/backend-api/codex/responses",
        Vec::new(),
        b"{}".to_vec(),
        &cfg,
    )
    .await
    .err()
    .expect("CONNECT 建连超时应报错");
    assert!(matches!(err, TransportError::ConnectTimeout));
    assert!(
        err.is_pre_submit_timeout(),
        "建连/CONNECT 阶段超时应标记为 pre-submit"
    );
    assert!(
        err.is_pre_submit_error(),
        "建连/CONNECT 阶段超时应标记为 pre-submit 错误"
    );
    proxy_task.abort();
}

#[tokio::test]
async fn http_post_send_connection_reset_is_marked_request_written() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut stream).await;
        // 读完 POST 请求后不回任何字节直接关闭连接，模拟请求已写出后的上游断连/重置
        drop(stream);
    });

    let err = gw_codex::transport::http::post(
        &format!("http://{addr}/backend-api/codex/responses"),
        vec![("content-type".to_owned(), "application/json".to_owned())],
        br#"{"model":"gpt-5.4"}"#.to_vec(),
        &test_config(),
    )
    .await
    .err()
    .expect("提交后断连必须返回错误");
    assert!(
        matches!(err, TransportError::RequestWritten(ref inner) if matches!(inner.as_ref(), TransportError::Http(_))),
        "POST 已写出后的断连必须包装为 RequestWritten(Http)，实际：{err:?}"
    );
    assert!(
        !err.is_pre_submit_error(),
        "RequestWritten 绝不能标记为 pre-submit 错误"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn ws_handshake_rejects_nul_byte_header_value_before_sending() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    });

    let headers = vec![
        ("Connection".to_owned(), "Upgrade".to_owned()),
        ("Upgrade".to_owned(), "websocket".to_owned()),
        ("Sec-WebSocket-Version".to_owned(), "13".to_owned()),
        ("session-id".to_owned(), "group\0session".to_owned()),
    ];
    let err = gw_codex::transport::ws::WsConnection::connect(
        &format!("ws://{addr}/backend-api/codex/responses"),
        headers,
        &test_config(),
    )
    .await
    .err()
    .expect("含 NUL 字节的握手头必须被拒绝");
    assert!(matches!(err, TransportError::Protocol(_)));
    server.abort();
}

#[tokio::test]
async fn http_truncated_zstd_response_returns_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let compressed = zstd::bulk::compress(br#"{"status":"ok","items":[1,2,3]}"#, 3).unwrap();
    let truncated = compressed[..compressed.len() - 4].to_vec();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut stream).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-encoding: zstd\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            truncated.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&truncated).await.unwrap();
    });

    let resp = gw_codex::transport::http::get(
        &format!("http://{addr}/backend-api/codex/models"),
        vec![("accept-encoding".to_owned(), "zstd,gzip".to_owned())],
        &test_config(),
    )
    .await
    .unwrap();
    assert_eq!(resp.status, 200);
    let err = resp
        .into_bytes()
        .await
        .expect_err("截断的 zstd 响应体必须返回错误");
    assert!(matches!(err, TransportError::Http(_)));
    server.await.unwrap();
}

#[tokio::test]
async fn slice3_b19_ws_101_strict_validation_and_message_too_large_http_fallback() {
    use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    // 1) 101 响应缺少 Upgrade/Connection 或返回未提议扩展必须 fail-closed 拒绝
    for (label, bad_resp) in [
        ("missing_upgrade", "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {ACCEPT}\r\n\r\n"),
        ("missing_connection", "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {ACCEPT}\r\n\r\n"),
        ("unknown_extension", "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {ACCEPT}\r\nSec-WebSocket-Extensions: x-evil-ext\r\n\r\n"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tpl = bad_resp.to_owned();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (hdrs, _) = read_http_request(&mut sock).await;
            let key = header(&hdrs, "sec-websocket-key").unwrap();
            let accept = derive_accept_key(key.as_bytes());
            let raw = tpl.replace("{ACCEPT}", &accept);
            sock.write_all(raw.as_bytes()).await.unwrap();
        });
        let err = gw_codex::transport::ws::WsConnection::connect(
            &format!("ws://{addr}/backend-api/codex/responses"),
            vec![
                ("Connection".to_owned(), "Upgrade".to_owned()),
                ("Upgrade".to_owned(), "websocket".to_owned()),
                ("Sec-WebSocket-Version".to_owned(), "13".to_owned()),
            ],
            &test_config(),
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("bad 101 {label} 必须被拒绝"));
        assert!(matches!(err, TransportError::Protocol(_)), "{label}: {err:?}");
        srv.await.unwrap();
    }

    // 2) x-codex-websocket-max-message-bytes 超限：发帧前直接回退 zstd HTTP（WS 0 帧写出）
    let fixture = Fixture::load("s2_http_fallback_sol");
    let ws_frames_seen = Arc::new(Mutex::new(0usize));
    let ws_frames_seen_srv = Arc::clone(&ws_frames_seen);
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_srv = tokio::spawn(async move {
        let (mut sock, _) = ws_listener.accept().await.unwrap();
        let (hdrs, _) = read_http_request(&mut sock).await;
        let key = header(&hdrs, "sec-websocket-key").unwrap();
        let accept = derive_accept_key(key.as_bytes());
        // 仅允许极小 64 字节，迫使真实正式帧在发送前即触发 WebsocketMessageTooLarge
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nx-codex-websocket-max-message-bytes: 64\r\n\r\n"
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            sock,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        while let Some(Ok(msg)) = ws.next().await {
            if matches!(msg, Message::Text(_)) {
                *ws_frames_seen_srv.lock().unwrap() += 1;
            }
            if matches!(msg, Message::Close(_)) {
                break;
            }
        }
    });

    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let http_seen = Arc::new(Mutex::new(false));
    let http_seen_srv = Arc::clone(&http_seen);
    let http_srv = tokio::spawn(async move {
        let (mut sock, _) = http_listener.accept().await.unwrap();
        let (_hdrs, body) = read_http_request(&mut sock).await;
        // 顺带验证 B19 zstd::stream::encode_all 产出可被流式解压
        let decoded = zstd::stream::decode_all(&body[..]).unwrap();
        assert!(String::from_utf8(decoded).unwrap().contains("gpt-6.2-sol"));
        *http_seen_srv.lock().unwrap() = true;
        let completed = r#"{"type":"response.completed","response":{"id":"resp_size_http","output":[],"usage":{"input_tokens":5,"output_tokens":2}}}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\nevent: response.completed\ndata: {completed}\n\n"
        );
        sock.write_all(response.as_bytes()).await.unwrap();
    });

    let manager = Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
        test_config(),
        SessionEndpoints {
            websocket_url: format!("ws://{ws_addr}/backend-api/codex/responses"),
            http_url: format!("http://{http_addr}/backend-api/codex/responses"),
        },
    )));
    let mut req = fixture.session_request("s3_size_limit", Value::Null);
    req.body = fixture.request("http").body.clone().unwrap();
    // 使用 codex_exec 跳过 prewarm，直接测试正式帧触发 max-message-bytes 拦截
    req.identity.originator = "codex_exec".to_owned();
    let outcome = run_stream(&manager, req).await.unwrap();
    assert_eq!(outcome.transport, SessionTransport::Http);
    assert!(*http_seen.lock().unwrap());
    assert_eq!(*ws_frames_seen.lock().unwrap(), 0, "超限帧在写出任何 WS 字节前即应回退 HTTP");
    assert!(
        manager.lock().await.session_is_http_only(&fixture.account_id, "thread-s3_size_limit"),
        "超限回退 HTTP 应按官方 0.178.0 启动 5m 冷却，避免超大线程每轮重连预热震荡"
    );
    ws_srv.await.unwrap();
    http_srv.await.unwrap();

    // 3) 服务端在首帧前返回 CloseCode::Size (1009) -> 回退 HTTP 成功
    let ws2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws2_addr = ws2_listener.local_addr().unwrap();
    let ws2_srv = tokio::spawn(async move {
        let (stream, _) = ws2_listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let _ = ws.next().await; // 收到正式帧
        ws.send(Message::Close(Some(CloseFrame {
            code: CloseCode::Size,
            reason: "message too big".into(),
        })))
        .await
        .unwrap();
    });
    let http2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http2_addr = http2_listener.local_addr().unwrap();
    let http2_srv = tokio::spawn(async move {
        let (mut sock, _) = http2_listener.accept().await.unwrap();
        let _ = read_http_request(&mut sock).await;
        let completed = r#"{"type":"response.completed","response":{"id":"resp_1009_http","output":[],"usage":{"input_tokens":5,"output_tokens":2}}}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\nevent: response.completed\ndata: {completed}\n\n"
        );
        sock.write_all(response.as_bytes()).await.unwrap();
    });
    let manager2 = Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
        test_config(),
        SessionEndpoints {
            websocket_url: format!("ws://{ws2_addr}/backend-api/codex/responses"),
            http_url: format!("http://{http2_addr}/backend-api/codex/responses"),
        },
    )));
    let mut req2 = fixture.session_request("s3_close_1009", Value::Null);
    req2.body = fixture.request("http").body.clone().unwrap();
    req2.identity.originator = "codex_exec".to_owned();
    let outcome2 = run_stream(&manager2, req2).await.unwrap();
    assert_eq!(outcome2.transport, SessionTransport::Http);
    ws2_srv.await.unwrap();
    http2_srv.await.unwrap();
}
