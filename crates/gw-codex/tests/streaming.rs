use std::sync::atomic::{AtomicBool, Ordering};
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

#[derive(Clone, Copy)]
enum Behavior {
    SlowFirst,
    Events,
    /// 正常答完这一轮,然后上游主动关掉这条连接(空闲连接被回收)。
    EventsThenClose,
    /// 本轮输出一个 custom_tool_call(只在 output_item.done 里出现,completed 的 output 为空),
    /// 然后在同一条连接上再收一轮请求。
    ToolCallThenAnother,
    /// 先推一条 codex.rate_limits,再报 websocket_connection_limit_reached(连接到龄),等客户端换连接。
    RateLimitsThenConnLimit,
    /// 预热帧就被上游以 400 invalid_request_error 拒掉(请求内容本身不合规)。
    PrewarmRejected,
    Cancel,
}

#[tokio::test]
async fn different_threads_run_in_parallel() {
    let (addr, server, _, _) = spawn_server(vec![Behavior::SlowFirst, Behavior::Events]).await;
    let provider = Arc::new(test_provider(addr));
    let slow = tokio::spawn(run_request(provider.clone(), "slow"));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let fast = tokio::spawn(run_request(provider, "fast"));
    let fast = tokio::time::timeout(std::time::Duration::from_secs(1), fast)
        .await
        .expect("快请求不应被另一个 thread 的慢请求阻塞")
        .unwrap();
    assert!(fast.total_ms < 1_000, "快请求耗时 {}ms", fast.total_ms);
    let slow = slow.await.unwrap();
    assert!(slow.total_ms >= 1_000, "慢请求应实际等待上游");
    server.await.unwrap();
}

#[tokio::test]
async fn first_frame_arrives_long_before_completion() {
    let (addr, server, _, _) = spawn_server(vec![Behavior::Events]).await;
    let provider = Arc::new(test_provider(addr));
    let timing = run_request(provider, "timing").await;
    assert!(
        timing.first_frame_ms < 250,
        "首帧不应等到整个响应收齐：{}ms",
        timing.first_frame_ms
    );
    assert!(
        timing.total_ms - timing.first_frame_ms >= 250,
        "后续事件应保持流式间隔：首帧 {}ms，完成 {}ms",
        timing.first_frame_ms,
        timing.total_ms
    );
    server.await.unwrap();
}

#[tokio::test]
async fn drop_closes_upstream_and_invalidates_incremental_state() {
    let (addr, server, closed, captures) = spawn_server(vec![Behavior::Cancel, Behavior::Events]).await;
    let provider = Arc::new(test_provider(addr));
    let proxy = spawn_proxy().await;
    let account = Arc::new(test_account(proxy));
    let ctx = CallCtx {
        account: account.clone(),
        session_id: "cancel-thread".to_owned(),
        cache_key: String::new(),
    };
    let mut stream = provider
        .chat_native(test_request(), &ctx)
        .await
        .unwrap();
    assert!(matches!(
        stream.next().await.unwrap().unwrap(),
        NativeItem::ResponseHeaders(_)
    ));
    assert!(matches!(
        stream.next().await.unwrap().unwrap(),
        NativeItem::Frame(_)
    ));
    drop(stream);
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !closed.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("drop 应关闭上游 WebSocket");

    let second = run_request_with_context(provider, ctx).await;
    assert!(second.total_ms < 1_000);
    {
        let captures = captures.lock().unwrap();
        let formal = &captures[1];
        assert_eq!(formal["input"].as_array().unwrap().len(), 1, "断开后必须发全量");
        assert_eq!(formal["previous_response_id"], "prewarm-2");
    }
    server.await.unwrap();
}

/// 2026-11-20 线上:复用的连接已被上游关闭,请求 2ms 就 502 给了客户端。要换新连接重发,客户端无感。
#[tokio::test]
async fn stale_reused_websocket_reconnects_and_resends() {
    let (addr, server, closed, captures) =
        spawn_server(vec![Behavior::EventsThenClose, Behavior::Events]).await;
    let provider = Arc::new(test_provider(addr));
    let proxy = spawn_proxy().await;
    let account = Arc::new(test_account(proxy));
    let ctx = || CallCtx {
        account: account.clone(),
        session_id: "stale-thread".to_owned(),
        cache_key: String::new(),
    };
    run_request_with_context(provider.clone(), ctx()).await;
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !closed.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("上游应已关闭第一条连接");
    // 让关闭帧和 FIN 先到客户端,确保下一轮确实撞上死连接
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    run_request_with_context(provider, ctx()).await;
    {
        let captures = captures.lock().unwrap();
        assert_eq!(captures.len(), 2, "第二轮必须在新连接上完成");
        assert_eq!(captures[1]["input"].as_array().unwrap().len(), 1, "新连接要发全量");
        assert_eq!(captures[1]["previous_response_id"], "prewarm-2", "新连接先预热再发正式请求");
    }
    server.await.unwrap();
}

/// 2026-11-20 线上:上游 completed 的 output 为空,客户端把同一份请求原样重发,
/// 网关误判为「历史连续、无新增」,带 previous_response_id 发空 input,
/// 上游回 400 "No tool output found for custom tool call"。原样重发必须发全量、不挂 previous_response_id。
#[tokio::test]
async fn identical_resend_after_tool_call_sends_full_input() {
    let (addr, server, _, captures) = spawn_server(vec![Behavior::ToolCallThenAnother]).await;
    let provider = Arc::new(test_provider(addr));
    let proxy = spawn_proxy().await;
    let account = Arc::new(test_account(proxy));
    let ctx = || CallCtx {
        account: account.clone(),
        session_id: "resend-thread".to_owned(),
        cache_key: String::new(),
    };
    run_request_with_context(provider.clone(), ctx()).await;
    run_request_with_context(provider, ctx()).await;
    server.await.unwrap();
    let captures = captures.lock().unwrap();
    assert_eq!(captures.len(), 2);
    let resend = &captures[1];
    assert!(
        resend.get("previous_response_id").is_none(),
        "上一轮输出了工具调用、本次没带它的结果,不能接在上一轮后面: {resend}"
    );
    assert_eq!(resend["input"].as_array().unwrap().len(), 2, "原样重发要发全量");
}

/// 2026-11-20 线上 panic「流未完成时传输必须存在」:上游先推 codex.rate_limits(被当首个事件交出去),
/// 再报连接到龄;旧代码在 poll_next 里重连,重连 await 一挂起 future 就被丢掉,连接已被取走 → 下次读 panic。
/// 要求:换新连接重发,请求正常完成,不 panic。
#[tokio::test]
async fn connection_limit_after_rate_limits_reconnects_without_panic() {
    let (addr, server, closed, captures) =
        spawn_server(vec![Behavior::RateLimitsThenConnLimit, Behavior::Events]).await;
    let provider = Arc::new(test_provider(addr));
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), run_request(provider, "connlimit-thread"))
        .await
        .expect("请求应在换连接后完成");
    assert!(result.total_ms < 5_000);
    assert!(closed.load(Ordering::SeqCst), "旧连接应被关闭");
    server.await.unwrap();
    assert_eq!(captures.lock().unwrap().len(), 2, "新连接上要重发正式请求");
}

/// 2026-11-21 线上:上游在 WS 上判定请求无效(json_object 却没写 json),旧代码退回 HTTP 再发一遍,
/// 客户端只拿到「请检查请求参数」。要求:不再发 HTTP(服务端只接一条连接,多连一次测试就挂),
/// 报错里带上上游原因。
#[tokio::test]
async fn request_rejected_upstream_is_returned_without_http_fallback() {
    let (addr, server, _, captures) = spawn_server(vec![Behavior::PrewarmRejected]).await;
    let provider = Arc::new(test_provider(addr));
    let proxy = spawn_proxy().await;
    let ctx = CallCtx {
        account: Arc::new(test_account(proxy)),
        session_id: "rejected-thread".to_owned(),
        cache_key: String::new(),
    };
    let error = match tokio::time::timeout(std::time::Duration::from_secs(5), provider.chat_native(test_request(), &ctx))
        .await
        .expect("应立即失败")
    {
        Ok(_) => panic!("上游拒绝的请求不应成功"),
        Err(error) => error,
    };
    assert_eq!(error.status_code, Some(400), "{error:?}");
    let shown = error.client_message();
    assert!(shown.contains("must contain the word 'json'"), "上游原因要带给客户端: {shown}");
    server.await.unwrap();
    assert_eq!(captures.lock().unwrap().len(), 1, "只发了一次预热,没有退回 HTTP 重发");
}

struct RequestResult {
    first_frame_ms: u128,
    total_ms: u128,
}

async fn run_request(provider: Arc<CodexProvider>, thread: &str) -> RequestResult {
    let proxy = spawn_proxy().await;
    let account = Arc::new(test_account(proxy));
    let ctx = CallCtx {
        account,
        session_id: thread.to_owned(),
        cache_key: String::new(),
    };
    run_request_with_context(provider, ctx).await
}

async fn run_request_with_context(
    provider: Arc<CodexProvider>,
    ctx: CallCtx,
) -> RequestResult {
    let started_at = std::time::Instant::now();
    let mut stream = provider.chat_native(test_request(), &ctx).await.unwrap();
    let mut first_frame_ms = None;
    while let Some(item) = stream.next().await {
        match item.unwrap() {
            NativeItem::ResponseHeaders(_) => {}
            NativeItem::Frame(_) => {
                first_frame_ms.get_or_insert_with(|| started_at.elapsed().as_millis());
            }
            NativeItem::Usage(_) => {}
        }
    }
    RequestResult {
        first_frame_ms: first_frame_ms.expect("至少一个上游事件"),
        total_ms: started_at.elapsed().as_millis(),
    }
}

async fn spawn_server(
    behaviors: Vec<Behavior>,
) -> (
    std::net::SocketAddr,
    tokio::task::JoinHandle<()>,
    Arc<AtomicBool>,
    Arc<Mutex<Vec<Value>>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let closed = Arc::new(AtomicBool::new(false));
    let server_closed = closed.clone();
    let captures = Arc::new(Mutex::new(Vec::new()));
    let server_captures = captures.clone();
    let task = tokio::spawn(async move {
        let mut workers = Vec::new();
        for (index, behavior) in behaviors.into_iter().enumerate() {
            let (stream, _) = listener.accept().await.unwrap();
            let closed = server_closed.clone();
            let captures = server_captures.clone();
            workers.push(tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async_with_config(
                    stream,
                    Some(websocket_config()),
                )
                .await
                .unwrap();
                let prewarm: Value = read_json_frame(&mut socket).await;
                assert_eq!(prewarm["generate"], false);
                if matches!(behavior, Behavior::PrewarmRejected) {
                    send_json(&mut socket, &json!({
                        "type": "error", "status": 400,
                        "error": {"type": "invalid_request_error", "code": null, "param": "input",
                                  "message": "Response input messages must contain the word 'json' in some form to use 'text.format' of type 'json_object'."}
                    }))
                    .await;
                    captures.lock().unwrap().push(prewarm.clone());
                    return prewarm;
                }
                send_json(
                    &mut socket,
                    &json!({
                        "type": "response.completed",
                        "response": {
                            "id": format!("prewarm-{}", index + 1),
                            "output": [],
                            "usage": usage(),
                        }
                    }),
                )
                .await;
                let formal = read_json_frame(&mut socket).await;
                assert_eq!(formal["type"], "response.create");
                match behavior {
                    Behavior::SlowFirst => {
                        tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
                        send_json(&mut socket, &json!({"type": "response.created"})).await;
                        send_completed(&mut socket, index).await;
                    }
                    Behavior::Events => {
                        send_json(&mut socket, &json!({"type": "response.created"})).await;
                        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                        send_completed(&mut socket, index).await;
                    }
                    Behavior::EventsThenClose => {
                        send_json(&mut socket, &json!({"type": "response.created"})).await;
                        send_completed(&mut socket, index).await;
                        socket.close(None).await.unwrap();
                        closed.store(true, Ordering::SeqCst);
                    }
                    Behavior::ToolCallThenAnother => {
                        send_json(&mut socket, &json!({"type": "response.created"})).await;
                        send_json(
                            &mut socket,
                            &json!({
                                "type": "response.output_item.done",
                                "output_index": 0,
                                "item": {
                                    "type": "custom_tool_call", "id": "ctc_1", "call_id": "call_1",
                                    "name": "exec", "input": "ls", "status": "completed"
                                }
                            }),
                        )
                        .await;
                        send_completed(&mut socket, index).await;
                        captures.lock().unwrap().push(formal.clone());
                        let second = read_json_frame(&mut socket).await;
                        assert_eq!(second["type"], "response.create");
                        send_json(&mut socket, &json!({"type": "response.created"})).await;
                        send_completed(&mut socket, index).await;
                        captures.lock().unwrap().push(second);
                        return formal;
                    }
                    Behavior::RateLimitsThenConnLimit => {
                        send_json(&mut socket, &json!({"type": "codex.rate_limits"})).await;
                        send_json(
                            &mut socket,
                            &json!({
                                "type": "error",
                                "status": 400,
                                "error": {"type": "invalid_request_error", "code": "websocket_connection_limit_reached",
                                          "message": "connection limit reached"}
                            }),
                        )
                        .await;
                        let next = socket.next().await;
                        assert!(next.is_none() || matches!(next, Some(Err(_)) | Some(Ok(Message::Close(_)))));
                        closed.store(true, Ordering::SeqCst);
                    }
                    Behavior::PrewarmRejected => unreachable!("预热阶段已返回"),
                    Behavior::Cancel => {
                        send_json(&mut socket, &json!({"type": "response.created"})).await;
                        let next = socket.next().await;
                        assert!(next.is_none() || matches!(next, Some(Err(_)) | Some(Ok(Message::Close(_)))));
                        closed.store(true, Ordering::SeqCst);
                    }
                }
                captures.lock().unwrap().push(formal.clone());
                formal
            }));
        }
        for worker in workers {
            worker.await.unwrap();
        }
    });
    (addr, task, closed, captures)
}

async fn send_completed(
    socket: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    index: usize,
) {
    send_json(
        socket,
        &json!({
            "type": "response.completed",
            "response": {
                "id": format!("response-{}", index + 1),
                "output": [],
                "usage": usage(),
            }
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

fn test_provider(addr: std::net::SocketAddr) -> CodexProvider {
    CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{addr}/backend-api/"),
        websocket_url: Some(format!("ws://{addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    })
}

fn test_request() -> NativeRequest {
    NativeRequest::from_responses_body(
        json!({
            "model": "gpt-test",
            "stream": true,
            "input": [
                {
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": "secret-developer-content"}]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "secret-user-content"}]
                }
            ],
            "client_metadata": {"turn_id": "turn-test"}
        })
        .to_string(),
        Vec::new(),
    )
    .unwrap()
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
    let payload = URL_SAFE_NO_PAD.encode(r#"{"email":"test@example.com","exp":4102444800}"#);
    extra.insert("id_token".to_owned(), Value::String(format!("x.{payload}.x")));
    extra.insert(
        "chatgpt_account_id".to_owned(),
        Value::String("acct-test".to_owned()),
    );
    extra.insert("proxy".to_owned(), Value::String(format!("http://{proxy}")));
    Account {
        account_id: "codex-test".to_owned(),
        provider: "codex".to_owned(),
        max_concurrency: 4,
        disabled: false,
        created_at: 0,
        extra,
    }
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
