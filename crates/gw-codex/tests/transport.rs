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
    let (expected_head, expected_metadata) = split_client_metadata(&expected_body.body);
    assert_eq!(actual_head, expected_head);
    assert_eq!(actual_metadata, expected_metadata);
    assert_eq!(header_names(&headers), header_names(&expected.headers));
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
    let expected = fixture.frames();
    for (actual, expected) in capture.frames.iter().zip(expected) {
        assert_eq!(normalized(actual), normalized(&expected));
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
    assert_eq!(
        header_names(&capture.handshake),
        header_names(&golden_handshake.headers)
    );
    for (name, expected_value) in &golden_handshake.headers {
        if name.eq_ignore_ascii_case("sec-websocket-key")
            || name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("x-codex-turn-metadata")
        {
            continue;
        }
        assert_eq!(
            header(&capture.handshake, name),
            Some(expected_value.as_str()),
            "握手头 {name} 不一致"
        );
    }
    let actual_turn = header(&capture.handshake, "x-codex-turn-metadata").unwrap();
    let expected_turn = header(&golden_handshake.headers, "x-codex-turn-metadata").unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(actual_turn).unwrap(),
        serde_json::from_str::<Value>(expected_turn).unwrap()
    );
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
        let turn: Value = serde_json::from_str(turn).unwrap();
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
                originator: "codex_exec".to_owned(),
                client_version: "0.170.0".to_owned(),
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
