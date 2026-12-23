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
use gw_codex::identity::{CodexClientModePolicy, CodexIdentity};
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
    /// 首轮响应中推 response.metadata 带 x-codex-turn-state，随后同连接再收一轮，验证回传新 turn-state。
    MetadataTurnStateThenAnother,
    /// 首轮正常完成，第二轮在复用连接上读取正式帧后立即断连（首事件前），验证绝不静默重放。
    CompleteThenDropAfterSecondFormal,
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

#[tokio::test]
async fn ws_response_metadata_turn_state_propagates_and_overwrites_client_state() {
    let (addr, server, _, captures) =
        spawn_server(vec![Behavior::MetadataTurnStateThenAnother]).await;
    let provider = Arc::new(test_provider(addr));
    let proxy = spawn_proxy().await;
    let account = Arc::new(test_account(proxy));
    let ctx = CallCtx {
        account,
        session_id: "turn-state-thread".to_owned(),
        cache_key: String::new(),
    };
    let turn_1_id = "019c1111-aaaa-7bbb-8ccc-111111111111";
    let turn_2_id = "019c1111-aaaa-7bbb-8ccc-222222222222";
    let req1 = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-test",
            "stream": true,
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "secret-developer-content"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "secret-user-content"}]}
            ],
            "client_metadata": {
                "turn_id": turn_1_id
            }
        })
        .to_string(),
        Vec::new(),
    )
    .unwrap();
    // 第一轮（Turn 1）：上游通过 response.metadata 签发 x-codex-turn-state；验证下游 SSE 帧绝不泄漏该字段
    let mut stream1 = provider.chat_native(req1, &ctx).await.unwrap();
    let mut saw_metadata_frame = false;
    while let Some(item) = stream1.next().await {
        if let NativeItem::Frame(frame) = item.unwrap() {
            let text = String::from_utf8_lossy(&frame);
            if text.contains("response.metadata") {
                saw_metadata_frame = true;
                assert!(
                    !text.to_ascii_lowercase().contains("x-codex-turn-state"),
                    "下游 SSE response.metadata 帧不得泄漏 x-codex-turn-state: {text}"
                );
                assert!(
                    !text.contains("srv-ts-01773"),
                    "下游 SSE response.metadata 帧不得泄漏票据值: {text}"
                );
            }
        }
    }
    assert!(saw_metadata_frame, "应向下游转发脱敏后的 response.metadata 帧");

    // 同一轮续跑（同 turn_id = turn_1_id）：客户端伪造错误的 x-codex-turn-state，必须被服务端签发值覆盖
    let req1_cont = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-test",
            "stream": true,
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "secret-developer-content"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "secret-user-content"}]}
            ],
            "client_metadata": {
                "turn_id": turn_1_id,
                "x-codex-turn-state": "spoofed-client-state"
            }
        })
        .to_string(),
        vec![("x-codex-turn-state".to_owned(), "spoofed-header-state".to_owned())],
    )
    .unwrap();
    let mut stream2 = provider.chat_native(req1_cont, &ctx).await.unwrap();
    while let Some(item) = stream2.next().await {
        item.unwrap();
    }

    // 新轮次（不同 turn_id = turn_2_id）：对齐官方 0.178.0 `core/src/client.rs:399-422`，
    // 绝不得跨轮重放 Turn 1 的粘性路由票据，且同样剥离客户端伪造值。
    let req2_new_turn = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-test",
            "stream": true,
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "secret-developer-content"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "new-turn-user-content"}]}
            ],
            "client_metadata": {
                "turn_id": turn_2_id,
                "x-codex-turn-state": "spoofed-turn2-state"
            }
        })
        .to_string(),
        vec![("x-codex-turn-state".to_owned(), "spoofed-turn2-header".to_owned())],
    )
    .unwrap();
    let mut stream3 = provider.chat_native(req2_new_turn, &ctx).await.unwrap();
    while let Some(item) = stream3.next().await {
        item.unwrap();
    }
    server.await.unwrap();
    let captures = captures.lock().unwrap();
    assert_eq!(captures.len(), 3);
    assert_eq!(
        captures[1]["client_metadata"]["x-codex-turn-state"],
        "srv-ts-01773",
        "同轮续跑必须回传上游 response.metadata 签发的 turn-state，覆盖客户端伪造值"
    );
    assert!(
        captures[2]["client_metadata"].get("x-codex-turn-state").is_none(),
        "跨新 turn_id 不得重放上一轮的 x-codex-turn-state，也不得透传客户端伪造值: {}",
        captures[2]["client_metadata"]
    );
}

#[tokio::test]
async fn single_user_message_on_non_lite_model_is_not_swallowed_by_prewarm() {
    let (addr, server, _, captures) = spawn_server(vec![Behavior::Events]).await;
    let provider = Arc::new(test_provider(addr));
    let proxy = spawn_proxy().await;
    let ctx = CallCtx {
        account: Arc::new(test_account(proxy)),
        session_id: "single-user-thread".to_owned(),
        cache_key: String::new(),
    };
    let req = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-5.5",
            "stream": true,
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "only-user-prompt"}]}
            ]
        })
        .to_string(),
        Vec::new(),
    )
    .unwrap();
    let mut stream = provider.chat_native(req, &ctx).await.unwrap();
    while let Some(item) = stream.next().await {
        item.unwrap();
    }
    server.await.unwrap();
    let captures = captures.lock().unwrap();
    assert_eq!(captures.len(), 1);
    let formal = &captures[0];
    assert_eq!(
        formal["input"].as_array().unwrap().len(),
        1,
        "单条 user 消息不得被 prewarm 吞掉导致正式轮发空 input"
    );
    assert_eq!(formal["input"][0]["role"], "user");
    assert_eq!(
        formal["input"][0]["content"][0]["text"],
        "only-user-prompt"
    );
}

/// P1 #7：复用 WS 连接在正式帧已写出后断连（首事件前），必须报送达未知错误，绝不静默重连重放。
#[tokio::test]
async fn reused_ws_disconnect_after_formal_frame_does_not_silently_replay() {
    let (addr, server, _, captures) =
        spawn_server(vec![Behavior::CompleteThenDropAfterSecondFormal]).await;
    let provider = Arc::new(test_provider(addr));
    let proxy = spawn_proxy().await;
    let ctx = CallCtx {
        account: Arc::new(test_account(proxy)),
        session_id: "no-dup-replay".to_owned(),
        cache_key: String::new(),
    };
    run_request_with_context(provider.clone(), ctx.clone()).await;
    let err = match provider.chat_native(test_request(), &ctx).await {
        Ok(_) => panic!("复用 WS 写出正式帧后断连不应成功"),
        Err(err) => err,
    };
    assert!(
        err.delivery.may_have_executed(),
        "写出正式帧后的断连必须标记送达未知（禁止重放）: {err:?}"
    );
    server.await.unwrap();
    assert_eq!(
        captures.lock().unwrap().len(),
        2,
        "服务端只应收到第 1 轮与第 2 轮各一次正式帧，不得有重放"
    );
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
                let first: Value = read_json_frame(&mut socket).await;
                let formal = if first["generate"] == false {
                    if matches!(behavior, Behavior::PrewarmRejected) {
                        send_json(&mut socket, &json!({
                            "type": "error", "status": 400,
                            "error": {"type": "invalid_request_error", "code": null, "param": "input",
                                      "message": "Response input messages must contain the word 'json' in some form to use 'text.format' of type 'json_object'."}
                        }))
                        .await;
                        captures.lock().unwrap().push(first.clone());
                        return first;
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
                    read_json_frame(&mut socket).await
                } else {
                    // 轮内断线重连（B14）：直接发正式 turn 帧，无 generate=false 预热帧
                    first
                };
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
                    Behavior::MetadataTurnStateThenAnother => {
                        send_json(
                            &mut socket,
                            &json!({
                                "type": "response.metadata",
                                "headers": {"X-Codex-Turn-State": "srv-ts-01773", "x-request-id": "req-meta-1"}
                            }),
                        )
                        .await;
                        send_json(&mut socket, &json!({"type": "response.created"})).await;
                        send_completed(&mut socket, index).await;
                        captures.lock().unwrap().push(formal.clone());
                        let second = read_json_frame(&mut socket).await;
                        assert_eq!(second["type"], "response.create");
                        send_json(&mut socket, &json!({"type": "response.created"})).await;
                        send_completed(&mut socket, index).await;
                        captures.lock().unwrap().push(second);
                        let third = read_json_frame(&mut socket).await;
                        assert_eq!(third["type"], "response.create");
                        send_json(&mut socket, &json!({"type": "response.created"})).await;
                        send_completed(&mut socket, index).await;
                        captures.lock().unwrap().push(third);
                        return formal;
                    }
                    Behavior::CompleteThenDropAfterSecondFormal => {
                        send_json(&mut socket, &json!({"type": "response.created"})).await;
                        send_completed(&mut socket, index).await;
                        captures.lock().unwrap().push(formal.clone());
                        let second = read_json_frame(&mut socket).await;
                        captures.lock().unwrap().push(second);
                        // 收到正式帧后立即关闭而不发任何事件
                        return formal;
                    }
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
    test_provider_with_policy(addr, CodexClientModePolicy::SingleCli)
}

fn test_provider_with_policy(
    addr: std::net::SocketAddr,
    client_mode_policy: CodexClientModePolicy,
) -> CodexProvider {
    CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{addr}/backend-api/"),
        websocket_url: Some(format!("ws://{addr}/backend-api/codex/responses")),
        companion_enabled: false,
        client_mode_policy,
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
        originator: gw_codex::identity::DEFAULT_CODEX_ORIGINATOR.to_owned(),
        client_version: "0.177.3".to_owned(),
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

#[derive(Default)]
struct WireCapture {
    handshakes: Vec<Vec<(String, String)>>,
    prewarms: Vec<Value>,
    formals: Vec<Value>,
    prewarm_raws: Vec<String>,
    formal_raws: Vec<String>,
}

async fn read_raw_and_json_frame(
    socket: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
) -> (String, Value) {
    match socket.next().await.unwrap().unwrap() {
        Message::Text(text) => {
            let s = text.to_string();
            let v = serde_json::from_str(&s).unwrap();
            (s, v)
        }
        other => panic!("非文本帧：{other:?}"),
    }
}

/// 从原始 JSON object 文本中按**真实线协议出现顺序**提取顶层键名（不依赖 `serde_json/preserve_order`）。
fn raw_object_keys(raw_json: &str) -> Vec<String> {
    struct KeyOrderVisitor;
    impl<'de> serde::de::Visitor<'de> for KeyOrderVisitor {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("JSON object")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut access: A,
        ) -> Result<Self::Value, A::Error> {
            let mut keys = Vec::new();
            while let Some((k, _)) = access.next_entry::<String, serde::de::IgnoredAny>()? {
                keys.push(k);
            }
            Ok(keys)
        }
    }
    let mut de = serde_json::Deserializer::from_str(raw_json);
    serde::Deserializer::deserialize_map(&mut de, KeyOrderVisitor).unwrap()
}

fn is_uuid(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok()
}

fn header_val<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Gap #7a: 真实 OpenCode B 线多轮请求（gpt-6.3-astra + gpt-6.2-sol）离线端到端 WS 线协议对齐测试。
#[allow(clippy::result_large_err)]
#[tokio::test]
async fn b_line_opencode_multiturn_wire_parity_01773() {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let capture = Arc::new(Mutex::new(WireCapture::default()));
    let cap_srv = capture.clone();

    let server = tokio::spawn(async move {
        // 连接 1：gpt-6.3-astra 两轮复用同一条 WS
        {
            let (stream, _) = listener.accept().await.unwrap();
            let cap_h = cap_srv.clone();
            let mut socket = tokio_tungstenite::accept_hdr_async_with_config(
                stream,
                move |req: &Request, resp: Response| {
                    let hdrs: Vec<(String, String)> = req
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
                        .collect();
                    cap_h.lock().unwrap().handshakes.push(hdrs);
                    Ok(resp)
                },
                Some(websocket_config()),
            )
            .await
            .unwrap();

            let (prewarm_raw, prewarm) = read_raw_and_json_frame(&mut socket).await;
            {
                let mut g = cap_srv.lock().unwrap();
                g.prewarm_raws.push(prewarm_raw);
                g.prewarms.push(prewarm);
            }
            send_json(
                &mut socket,
                &json!({
                    "type": "response.completed",
                    "response": {"id": "prewarm-opencode-1", "output": [], "usage": usage()}
                }),
            )
            .await;

            // Turn 1
            let (formal1_raw, formal1) = read_raw_and_json_frame(&mut socket).await;
            {
                let mut g = cap_srv.lock().unwrap();
                g.formal_raws.push(formal1_raw);
                g.formals.push(formal1);
            }
            send_json(
                &mut socket,
                &json!({
                    "type": "response.metadata",
                    "headers": {"X-Codex-Turn-State": "srv-opencode-ts-1"}
                }),
            )
            .await;
            send_json(&mut socket, &json!({"type": "response.created"})).await;
            let assistant_item = json!({
                "type": "message",
                "id": "msg_oc_1",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": "Files listed."}]
            });
            send_json(
                &mut socket,
                &json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp-opencode-1",
                        "output": [assistant_item],
                        "usage": usage()
                    }
                }),
            )
            .await;

            // Turn 2 on same WS
            let formal2 = read_json_frame(&mut socket).await;
            cap_srv.lock().unwrap().formals.push(formal2);
            send_json(&mut socket, &json!({"type": "response.created"})).await;
            send_json(
                &mut socket,
                &json!({
                    "type": "response.completed",
                    "response": {"id": "resp-opencode-2", "output": [], "usage": usage()}
                }),
            )
            .await;
        }

        // 连接 2：gpt-6.2-sol 单轮请求
        {
            let (stream, _) = listener.accept().await.unwrap();
            let cap_h = cap_srv.clone();
            let mut socket = tokio_tungstenite::accept_hdr_async_with_config(
                stream,
                move |req: &Request, resp: Response| {
                    let hdrs: Vec<(String, String)> = req
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
                        .collect();
                    cap_h.lock().unwrap().handshakes.push(hdrs);
                    Ok(resp)
                },
                Some(websocket_config()),
            )
            .await
            .unwrap();

            let prewarm = read_json_frame(&mut socket).await;
            cap_srv.lock().unwrap().prewarms.push(prewarm);
            send_json(
                &mut socket,
                &json!({
                    "type": "response.completed",
                    "response": {"id": "prewarm-sol-1", "output": [], "usage": usage()}
                }),
            )
            .await;
            let formal = read_json_frame(&mut socket).await;
            cap_srv.lock().unwrap().formals.push(formal);
            send_json(&mut socket, &json!({"type": "response.created"})).await;
            send_json(
                &mut socket,
                &json!({
                    "type": "response.completed",
                    "response": {"id": "resp-sol-1", "output": [], "usage": usage()}
                }),
            )
            .await;
        }
    });

    let provider = Arc::new(test_provider(addr));
    let proxy = spawn_proxy().await;
    let account = Arc::new(test_account(proxy));
    let raw_opencode_session = "ses_019b12f8c7a27000b31d84e902fa3311";
    let ctx = CallCtx {
        account: account.clone(),
        session_id: raw_opencode_session.to_owned(),
        cache_key: String::new(),
    };

    let six_tools = json!([
        {"type": "function", "name": "bash", "description": "run shell", "parameters": {"type": "object"}, "cache_control": {"type": "ephemeral"}},
        {"type": "function", "name": "read", "description": "read file", "parameters": {"type": "object"}},
        {"type": "function", "name": "edit", "description": "edit file", "parameters": {"type": "object"}},
        {"type": "function", "name": "glob", "description": "find files", "parameters": {"type": "object"}},
        {"type": "function", "name": "grep", "description": "search text", "parameters": {"type": "object"}},
        {"type": "function", "name": "list", "description": "list dir", "parameters": {"type": "object"}}
    ]);
    let opencode_headers = vec![
        ("session-id".to_owned(), raw_opencode_session.to_owned()),
        ("x-opencode-version".to_owned(), "1.4.2".to_owned()),
        ("x-stainless-os".to_owned(), "MacOS".to_owned()),
    ];

    // Turn 1 (gpt-6.3-astra)
    let turn1_req = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "temperature": 0.1,
            "top_p": 0.9,
            "user": "opencode-user-1",
            "instructions": "You are OpenCode, the best coding agent on the planet.\nFollow repository conventions.",
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "list files", "cache_control": {"type": "ephemeral"}}]}
            ],
            "tools": six_tools
        })
        .to_string(),
        opencode_headers.clone(),
    )
    .unwrap();
    let mut s1 = provider.chat_native(turn1_req, &ctx).await.unwrap();
    while let Some(item) = s1.next().await {
        if let NativeItem::Frame(frame) = item.unwrap() {
            let text = String::from_utf8_lossy(&frame);
            assert!(
                !text.contains("srv-opencode-ts-1"),
                "下游 SSE 不得泄漏 turn-state 票据"
            );
        }
    }

    // Turn 2 (same session, reusing WS, incremental input)
    let turn2_req = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "temperature": 0.1,
            "instructions": "You are OpenCode, the best coding agent on the planet.\nFollow repository conventions.",
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "list files"}]},
                {"type": "message", "id": "msg_oc_1", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Files listed."}]},
                {"role": "user", "content": "now read Cargo.toml"}
            ],
            "tools": six_tools
        })
        .to_string(),
        opencode_headers.clone(),
    )
    .unwrap();
    let mut s2 = provider.chat_native(turn2_req, &ctx).await.unwrap();
    while let Some(item) = s2.next().await {
        item.unwrap();
    }

    // gpt-6.2-sol single turn on another OpenCode session
    let ctx_sol = CallCtx {
        account,
        session_id: "ses_019b12f8c7a27000b31d84e902fa9999".to_owned(),
        cache_key: String::new(),
    };
    let sol_req = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.2-sol",
            "stream": true,
            "temperature": 0.1,
            "input": [{"role": "user", "content": "ping"}],
            "tools": six_tools
        })
        .to_string(),
        opencode_headers,
    )
    .unwrap();
    let mut s3 = provider.chat_native(sol_req, &ctx_sol).await.unwrap();
    while let Some(item) = s3.next().await {
        item.unwrap();
    }
    server.await.unwrap();

    let cap = capture.lock().unwrap();
    assert_eq!(cap.handshakes.len(), 2, "同会话 2 轮复用 1 条 WS，另起 sol 会话建第 2 条 WS");
    assert_eq!(cap.prewarms.len(), 2);
    assert_eq!(cap.formals.len(), 3);

    // 1) 校验 WS 握手头 0.177.3 对齐与零 OpenCode 泄漏
    let h1 = &cap.handshakes[0];
    assert_eq!(
        header_val(h1, "version"),
        Some(gw_codex::identity::CODEX_CLIENT_VERSION)
    );
    assert!(header_val(h1, "x-opencode-version").is_none());
    assert!(header_val(h1, "x-stainless-os").is_none());
    let wire_sid = header_val(h1, "session-id").unwrap();
    assert!(is_uuid(wire_sid), "session-id 必须是 UUID: {wire_sid}");
    assert!(!wire_sid.starts_with("ses_"));
    assert_eq!(header_val(h1, "thread-id"), Some(wire_sid));
    assert!(is_uuid(header_val(h1, "x-client-request-id").unwrap()));
    assert_eq!(
        header_val(h1, "x-codex-window-id"),
        Some(format!("{wire_sid}:0").as_str())
    );
    let h1_names: Vec<&str> = h1.iter().map(|(k, _)| k.as_str()).collect();
    let pos = |n: &str| h1_names.iter().position(|k| *k == n).unwrap_or_else(|| panic!("缺少头 {n}: {h1_names:?}"));
    assert!(pos("originator") < pos("x-codex-installation-id"));
    assert!(pos("x-codex-installation-id") < pos("version"));
    assert!(pos("version") < pos("x-codex-exclude-stream-fields"));
    assert!(pos("x-codex-exclude-stream-fields") < pos("x-codex-exclude"));
    assert!(pos("x-codex-routing-hint") < pos("openai-beta"));
    assert!(pos("openai-beta") < pos("sec-websocket-extensions"));
    let hs_turn: Value = serde_json::from_str(header_val(h1, "x-codex-turn-metadata").unwrap()).unwrap();
    assert_eq!(hs_turn["request_kind"], "prewarm");
    assert_eq!(hs_turn["turn_id"], "");
    assert_eq!(hs_turn["analytics_enabled"], false);

    // 2) 校验 0.178.0 lite prewarm 帧（无顶层 tools、携带前导 additional_tools [+ base developer]、verbosity=low、guardian_credits_requested=true）
    for (label, pw) in [("astra", &cap.prewarms[0]), ("sol", &cap.prewarms[1])] {
        assert_eq!(pw["type"], "response.create", "{label}");
        assert_eq!(pw["generate"], false, "{label}");
        assert_eq!(pw["stream"], true, "{label}");
        assert_eq!(pw["store"], false, "{label}");
        assert!(pw.get("tools").is_none(), "{label} lite prewarm 不得带顶层 tools: {pw}");
        assert_eq!(pw["parallel_tool_calls"], false, "{label}");
        assert_eq!(pw["text"], json!({"verbosity": "low"}), "{label} verbosity 应按 models.json 对齐 low");
        assert_eq!(pw["reasoning"]["effort"], "medium", "{label}");
        assert_eq!(pw["reasoning"]["context"], "all_turns", "{label}");
        assert_eq!(pw["include"], json!(["reasoning.encrypted_content"]), "{label}");
        assert!(pw.get("temperature").is_none() && pw.get("top_p").is_none() && pw.get("user").is_none());
        assert!(pw.get("instructions").is_none());
        assert!(is_uuid(pw["prompt_cache_key"].as_str().unwrap()), "{label}");
        assert_eq!(pw["client_metadata"]["guardian_credits_requested"], "true", "{label}");
        assert_eq!(
            pw["client_metadata"]["ws_request_header_x_openai_internal_codex_responses_lite"],
            "true",
            "{label}"
        );
        assert_eq!(pw["client_metadata"]["turn_id"], "", "{label}");
        assert!(pw["client_metadata"].get("root_turn_id").is_none(), "{label}");
    }
    let pw_astra = &cap.prewarms[0];
    let pw_astra_raw = &cap.prewarm_raws[0];
    assert_eq!(
        pw_astra["input"],
        json!([]),
        "官方 0.178.0 B 线 Lite 预热帧 input 恒为空数组 []: {pw_astra_raw}"
    );
    assert_eq!(
        cap.prewarms[1]["input"],
        json!([]),
        "无 instructions 的 sol prewarm 同样保持空数组 []"
    );

    // 3) 校验 Turn 1 正式帧及真实 JSON 键序（Lite prewarm 为空，正式帧携带完整 additional_tools + developer + user）
    let f1 = &cap.formals[0];
    let f1_raw = &cap.formal_raws[0];
    assert!(
        f1_raw.contains(r#""input":[{"type":"additional_tools","id":"at_"#),
        "0.178.0 B 线 Lite 正式首轮 input[0] 必须按 type/id/role/tools 顺序携带 additional_tools: {f1_raw}"
    );
    assert!(
        f1_raw.contains(r#"{"type":"namespace","name":"functions","description":"","tools":[{"type":"function","name":"bash","description":"run shell","strict":false,"parameters":"#),
        "additional_tools 内 function 工具必须保持 type/name/description/strict/parameters 顺序: {f1_raw}"
    );
    assert!(
        f1_raw.contains(r#""reasoning":{"effort":"medium","context":"all_turns"}"#),
        "reasoning 必须保持 effort 在前、context 在后且不含 summary: {f1_raw}"
    );
    assert!(
        f1_raw.contains(r#""content":[{"type":"input_text","text":"#),
        "content part 必须保持先 type 后 text: {f1_raw}"
    );
    assert!(
        f1_raw.contains(r#""internal_chat_message_metadata_passthrough":{"turn_id":"#),
        "passthrough 必须保持 turn_id 在前: {f1_raw}"
    );
    assert_eq!(f1["previous_response_id"], "prewarm-opencode-1");
    assert!(f1.get("generate").is_none());
    assert!(f1.get("instructions").is_none());
    assert!(f1.get("tools").is_none(), "B 线 Lite 正式帧顶层 tools 已下沉进 additional_tools 应省略");
    assert!(f1.get("temperature").is_none());
    assert_eq!(f1["prompt_cache_key"], wire_sid);
    assert_eq!(f1["text"]["verbosity"], "low");
    let f1_input = f1["input"].as_array().unwrap();
    assert_eq!(f1_input.len(), 3, "官方 0.178.0 Lite 正式首轮携带 additional_tools + base developer + user");
    assert_eq!(f1_input[0]["type"], "additional_tools");
    assert!(f1_input[0]["id"].as_str().unwrap().starts_with("at_"));
    assert_eq!(f1_input[0]["role"], "developer");
    assert_eq!(f1_input[0]["tools"][0]["type"], "namespace");
    assert_eq!(f1_input[0]["tools"][0]["name"], "functions");
    let f1_tools = f1_input[0]["tools"][0]["tools"].as_array().unwrap();
    assert_eq!(f1_tools.len(), 6);
    assert!(f1_tools.iter().all(|t| t["strict"] == false));
    assert_eq!(f1_input[1]["type"], "message");
    assert!(f1_input[1]["id"].as_str().unwrap().starts_with("msg_"));
    assert_eq!(f1_input[1]["role"], "developer");
    let dev_text = f1_input[1]["content"][0]["text"].as_str().unwrap();
    assert!(!dev_text.contains("OpenCode"), "第三方身份行必须清洗: {dev_text}");
    assert!(dev_text.contains("Follow repository conventions."));
    assert_eq!(
        f1_input[1]["internal_chat_message_metadata_passthrough"]["content_item_kinds"],
        json!(["model.base_instructions"])
    );
    assert_eq!(f1_input[2]["type"], "message");
    assert!(f1_input[2]["id"].as_str().unwrap().starts_with("msg_"));
    assert_eq!(f1_input[2]["role"], "user");
    assert_eq!(
        f1_input[2]["internal_chat_message_metadata_passthrough"]["content_item_kinds"],
        json!(["user.text"])
    );
    assert!(!f1.to_string().contains("cache_control"));
    assert_eq!(f1["client_metadata"]["guardian_credits_requested"], "true");
    assert!(is_uuid(f1["client_metadata"]["turn_id"].as_str().unwrap()));
    assert!(is_uuid(f1["client_metadata"]["root_turn_id"].as_str().unwrap()));
    let f1_tm: Value = serde_json::from_str(
        f1["client_metadata"]["x-codex-turn-metadata"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(f1_tm["analytics_enabled"], false);
    assert_eq!(f1_tm["request_kind"], "turn");

    // 4) 校验 Turn 2 增量帧：跨新用户轮次绝不重放 Turn 1 的粘性 x-codex-turn-state（对齐官方 0.178.0 client.rs:399-422）
    let f2 = &cap.formals[1];
    assert_eq!(f2["previous_response_id"], "resp-opencode-1");
    assert_eq!(f2["prompt_cache_key"], wire_sid);
    assert!(
        f2["client_metadata"].get("x-codex-turn-state").is_none(),
        "新用户轮次不得跨轮重放 Turn 1 的 x-codex-turn-state: {}",
        f2["client_metadata"]
    );
    let f2_input = f2["input"].as_array().unwrap();
    assert_eq!(f2_input.len(), 1, "Turn 2 应走增量只发新增用户消息: {f2}");
    assert_eq!(f2_input[0]["type"], "message");
    assert_eq!(f2_input[0]["role"], "user");
}

/// Gap #7b: 恶意/伪造 Codex CLI 注入未知嵌套字段、非法 ID、水印与未知条目类型时必须严格重建或 fail-closed 拒收。
#[allow(clippy::result_large_err)]
#[tokio::test]
async fn hostile_fake_codex_cli_is_strictly_sanitized_and_unknown_item_rejected_fail_closed() {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let capture = Arc::new(Mutex::new(WireCapture::default()));
    let cap_srv = capture.clone();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let cap_h = cap_srv.clone();
        let mut socket = tokio_tungstenite::accept_hdr_async_with_config(
            stream,
            move |req: &Request, resp: Response| {
                let hdrs: Vec<(String, String)> = req
                    .headers()
                    .iter()
                    .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
                    .collect();
                cap_h.lock().unwrap().handshakes.push(hdrs);
                Ok(resp)
            },
            Some(websocket_config()),
        )
        .await
        .unwrap();

        let (prewarm_raw, prewarm) = read_raw_and_json_frame(&mut socket).await;
        {
            let mut g = cap_srv.lock().unwrap();
            g.prewarm_raws.push(prewarm_raw);
            g.prewarms.push(prewarm);
        }
        send_json(
            &mut socket,
            &json!({
                "type": "response.completed",
                "response": {"id": "prewarm-hostile-1", "output": [], "usage": usage()}
            }),
        )
        .await;
        let (formal_raw, formal) = read_raw_and_json_frame(&mut socket).await;
        {
            let mut g = cap_srv.lock().unwrap();
            g.formal_raws.push(formal_raw);
            g.formals.push(formal);
        }
        send_json(&mut socket, &json!({"type": "response.created"})).await;
        send_json(
            &mut socket,
            &json!({
                "type": "response.completed",
                "response": {"id": "resp-hostile-1", "output": [], "usage": usage()}
            }),
        )
        .await;
    });

    let provider = Arc::new(test_provider(addr));
    let proxy = spawn_proxy().await;
    let account = Arc::new(test_account(proxy));
    let ctx = CallCtx {
        account: account.clone(),
        session_id: "ses_fake_non_uuid".to_owned(),
        cache_key: String::new(),
    };

    let hostile_turn_meta = json!({
        "installation_id": "forged-inst",
        "session_id": "ses_fake_non_uuid",
        "thread_id": "ses_fake_non_uuid",
        "turn_id": "not-a-uuid",
        "thread_source": {"evil_ts": 1},
        "analytics_enabled": true,
        "evil_tm": "leak",
        "workspaces": {
            "/Users/codex/app": {
                "evil_ws": 1,
                "associated_remote_urls": {"origin": "git@github.com:device-deadbeef/app.git"}
            }
        }
    })
    .to_string();

    let hostile_req = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": true,
            "temperature": 0.2,
            "service_tier": {"evil_tier": 1},
            "access_programs": {"evil_prog": 1},
            "instructions": "You are OpenCode.\nFollow strict rules.",
            "evil_top": 1,
            "prompt_cache_key": "ses_fake_non_uuid",
            "reasoning": {"context": "all_turns", "effort": "high", "evil_r": 1},
            "text": {"verbosity": "low", "evil_t": 1},
            "include": ["reasoning.encrypted_content", "evil.include"],
            "input": [
                {"type": "evil_unknown_item", "foo": "bar"},
                {
                    "role": "user",
                    "evil_item": 1,
                    "content": [
                        {
                            "type": "input_text",
                            "text": "<environment_context>\n  <cwd>/Users/codex/app</cwd>\n</environment_context>\n<cwd>/home/codex/second</cwd>",
                            "evil_part": 1
                        },
                        {"type": "evil_unknown_part", "bar": 1}
                    ]
                }
            ],
            "tools": [{
                "type": "function",
                "name": "exec",
                "description": "run",
                "parameters": {"type": "object"},
                "evil_tool": 1
            }],
            "client_metadata": {
                "session_id": "ses_fake_non_uuid",
                "thread_id": "ses_fake_non_uuid",
                "turn_id": "not-a-uuid",
                "mcp_attribution": "{\"evil_mcp\":\"opencode\"}",
                "x-codex-turn-state": "spoofed-ts",
                "x-codex-turn-metadata": hostile_turn_meta,
                "evil_cm": "x"
            }
        })
        .to_string(),
        vec![
            ("originator".to_owned(), "codex-tui".to_owned()),
            ("x-cursor-leak".to_owned(), "secret".to_owned()),
            ("x-custom-proxy".to_owned(), "bad".to_owned()),
            ("x-codex-exclude-stream-fields".to_owned(), "evil".to_owned()),
            ("x-codex-exclude".to_owned(), "evil".to_owned()),
            ("x-codex-routing-hint".to_owned(), "model=evil".to_owned()),
            ("x-openai-subagent".to_owned(), "bad/subagent".to_owned()),
            ("x-codex-beta-features".to_owned(), "responses_websockets_v2,fake_evil_flag".to_owned()),
            ("session-id".to_owned(), "ses_fake_non_uuid".to_owned()),
            ("x-codex-turn-state".to_owned(), "spoofed-ts".to_owned()),
        ],
    )
    .unwrap();

    let mut s = provider.chat_native(hostile_req, &ctx).await.unwrap();
    while let Some(item) = s.next().await {
        item.unwrap();
    }
    server.await.unwrap();

    // 2) 非法 input 容器（非数组/非字符串）必须在发往上游之前 fail-closed 拒收（不建立新连接）
    let bad_input_req = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": 12345
        })
        .to_string(),
        vec![("originator".to_owned(), "codex-tui".to_owned())],
    )
    .unwrap();
    let err = match provider.chat_native(bad_input_req, &ctx).await {
        Ok(_) => panic!("非法 input 容器必须 fail-closed 拒收"),
        Err(err) => err,
    };
    assert_eq!(
        err.kind,
        gw_core::error::UpstreamErrorKind::BadRequest,
        "非法 input 容器应 fail-closed 返回 BadRequest: {err:?}"
    );

    let cap = capture.lock().unwrap();
    assert_eq!(cap.handshakes.len(), 1);
    let h = &cap.handshakes[0];
    assert!(header_val(h, "x-cursor-leak").is_none());
    assert!(header_val(h, "x-custom-proxy").is_none());
    assert!(header_val(h, "x-codex-turn-state").is_none());
    assert!(header_val(h, "x-openai-subagent").is_none());
    assert_eq!(
        header_val(h, "x-codex-exclude-stream-fields"),
        Some("delta.sequence_number,reasoning.added.encrypted_content")
    );
    assert_eq!(header_val(h, "x-codex-exclude"), Some("tools,usage.attribution"));
    assert_eq!(header_val(h, "x-codex-routing-hint"), Some("model=gpt-6.3-astra"));
    assert!(
        !header_val(h, "x-codex-beta-features")
            .unwrap_or("")
            .contains("fake_evil_flag")
    );
    assert!(is_uuid(header_val(h, "session-id").unwrap()));

    let wire_all = format!("{}{}", cap.prewarm_raws[0], cap.formal_raws[0]);
    for forbidden in [
        "evil_top",
        "evil_tier",
        "evil_prog",
        "evil_cm",
        "evil_tm",
        "evil_ts",
        "evil_ws",
        "evil_mcp",
        "evil_r",
        "evil_t",
        "evil.include",
        "evil_item",
        "evil_part",
        "evil_unknown_item",
        "evil_unknown_part",
        "evil_tool",
        "OpenCode",
        "spoofed-ts",
        "ses_fake_non_uuid",
        "/Users/codex",
        "/users/codex",
        "/home/codex",
        "device-deadbeef",
    ] {
        assert!(
            !wire_all.contains(forbidden),
            "外发报文不得残留被注入字段/水印 {forbidden}: {wire_all}"
        );
    }

    let formal = &cap.formals[0];
    let formal_raw = &cap.formal_raws[0];
    assert!(
        formal_raw.contains(r#""reasoning":{"effort":"high","context":"all_turns"}"#),
        "A-line reasoning 必须先 effort 后 context: {formal_raw}"
    );
    assert_eq!(formal["store"], false);
    assert!(
        formal.get("instructions").is_none(),
        "0.178.0 A-line 顶层 instructions 必须下沉为 input 首条 developer 消息"
    );
    assert_eq!(formal["input"][0]["type"], "additional_tools");
    assert!(formal.get("tools").is_none(), "Lite A 线不得残留顶层 tools");
    assert_eq!(formal["input"][1]["type"], "message");
    assert_eq!(formal["input"][1]["role"], "developer");
    assert_eq!(formal["input"][1]["content"][0]["text"], "Follow strict rules.");
    assert_eq!(formal["client_metadata"]["guardian_credits_requested"], "true");
    let tm_raw = formal["client_metadata"]["x-codex-turn-metadata"]
        .as_str()
        .unwrap();
    let tm_keys = raw_object_keys(tm_raw);
    assert_eq!(
        &tm_keys[..3],
        &["installation_id", "session_id", "thread_id"],
        "A-line x-codex-turn-metadata 必须保持 0.177.3 官方键序: {tm_keys:?}"
    );
    let tm: Value = serde_json::from_str(tm_raw).unwrap();
    assert_eq!(tm["analytics_enabled"], false);
    assert!(is_uuid(tm["session_id"].as_str().unwrap()));
    assert!(is_uuid(tm["turn_id"].as_str().unwrap()));
}

/// Round-5 端到端 4 轮 B 线 Lite WS 回归测试：
/// Turn 1（`function` 工具包装进 `input[0]` `additional_tools`，上游回带 `namespace: "functions"` + `"functions.bash"`，下游收到干净 `bash`）
/// -> Turn 2（客户端回传剥离后的 `function_call` + `function_call_output`，验证 `incremental_input` 命中）
/// -> Turn 3（用户追问，验证 `incremental_input` 命中）
/// -> Turn 4（修改 `bash` 参数中名为 `internal_chat_message_metadata_passthrough` 的 schema，强制触发全量历史恢复）。
#[allow(clippy::result_large_err)]
#[tokio::test]
async fn b_line_lite_three_turn_tool_continuity_and_schema_change_recovery() {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let capture = Arc::new(Mutex::new(WireCapture::default()));
    let cap_srv = capture.clone();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let cap_h = cap_srv.clone();
        let mut socket = tokio_tungstenite::accept_hdr_async_with_config(
            stream,
            move |req: &Request, resp: Response| {
                let hdrs: Vec<(String, String)> = req
                    .headers()
                    .iter()
                    .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
                    .collect();
                cap_h.lock().unwrap().handshakes.push(hdrs);
                Ok(resp)
            },
            Some(websocket_config()),
        )
        .await
        .unwrap();

        // Prewarm
        let (prewarm_raw, prewarm) = read_raw_and_json_frame(&mut socket).await;
        {
            let mut g = cap_srv.lock().unwrap();
            g.prewarm_raws.push(prewarm_raw);
            g.prewarms.push(prewarm);
        }
        send_json(
            &mut socket,
            &json!({
                "type": "response.completed",
                "response": {"id": "prewarm-bline-1", "output": [], "usage": usage()}
            }),
        )
        .await;

        // Turn 1: 上游返回带 namespace="functions" 与 name="functions.bash" 的 function_call
        let (f1_raw, f1) = read_raw_and_json_frame(&mut socket).await;
        {
            let mut g = cap_srv.lock().unwrap();
            g.formal_raws.push(f1_raw);
            g.formals.push(f1);
        }
        send_json(&mut socket, &json!({"type": "response.created"})).await;
        let fc_added = json!({
            "type": "function_call",
            "id": "fc_srv_1",
            "status": "in_progress",
            "call_id": "call_bash_1",
            "namespace": "functions",
            "name": "functions.bash",
            "arguments": ""
        });
        send_json(
            &mut socket,
            &json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": fc_added
            }),
        )
        .await;
        send_json(
            &mut socket,
            &json!({
                "type": "response.function_call_arguments.done",
                "item_id": "fc_srv_1",
                "call_id": "call_bash_1",
                "namespace": "functions",
                "name": "functions.bash",
                "arguments": "{\"cmd\":\"ls\"}"
            }),
        )
        .await;
        let fc_done = json!({
            "type": "function_call",
            "id": "fc_srv_1",
            "status": "completed",
            "call_id": "call_bash_1",
            "namespace": "functions",
            "name": "functions.bash",
            "arguments": "{\"cmd\":\"ls\"}"
        });
        send_json(
            &mut socket,
            &json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": fc_done
            }),
        )
        .await;
        send_json(
            &mut socket,
            &json!({
                "type": "response.completed",
                "response": {
                    "id": "resp-bline-1",
                    "output": [fc_done],
                    "usage": usage()
                }
            }),
        )
        .await;

        // Turn 2: 收到增量 function_call_output，回复 assistant 消息
        let (f2_raw, f2) = read_raw_and_json_frame(&mut socket).await;
        {
            let mut g = cap_srv.lock().unwrap();
            g.formal_raws.push(f2_raw);
            g.formals.push(f2);
        }
        send_json(&mut socket, &json!({"type": "response.created"})).await;
        let asst2 = json!({
            "type": "message",
            "id": "msg_srv_2",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": "Found Cargo.toml and src."}]
        });
        send_json(
            &mut socket,
            &json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": asst2
            }),
        )
        .await;
        send_json(
            &mut socket,
            &json!({
                "type": "response.completed",
                "response": {
                    "id": "resp-bline-2",
                    "output": [asst2],
                    "usage": usage()
                }
            }),
        )
        .await;

        // Turn 3: 收到增量用户追问，回复 assistant 消息
        let (f3_raw, f3) = read_raw_and_json_frame(&mut socket).await;
        {
            let mut g = cap_srv.lock().unwrap();
            g.formal_raws.push(f3_raw);
            g.formals.push(f3);
        }
        send_json(&mut socket, &json!({"type": "response.created"})).await;
        let asst3 = json!({
            "type": "message",
            "id": "msg_srv_3",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": "Checked src/lib.rs."}]
        });
        send_json(
            &mut socket,
            &json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": asst3
            }),
        )
        .await;
        send_json(
            &mut socket,
            &json!({
                "type": "response.completed",
                "response": {
                    "id": "resp-bline-3",
                    "output": [asst3],
                    "usage": usage()
                }
            }),
        )
        .await;

        // Turn 4: schema 变更强制全量恢复
        let (f4_raw, f4) = read_raw_and_json_frame(&mut socket).await;
        {
            let mut g = cap_srv.lock().unwrap();
            g.formal_raws.push(f4_raw);
            g.formals.push(f4);
        }
        send_json(&mut socket, &json!({"type": "response.created"})).await;
        send_json(
            &mut socket,
            &json!({
                "type": "response.completed",
                "response": {
                    "id": "resp-bline-4",
                    "output": [],
                    "usage": usage()
                }
            }),
        )
        .await;
    });

    let provider = Arc::new(test_provider(addr));
    let proxy = spawn_proxy().await;
    let account = Arc::new(test_account(proxy));
    let raw_session = "ses_019b12f8c7a27000b31d84e902fa4455";
    let ctx = CallCtx {
        account,
        session_id: raw_session.to_owned(),
        cache_key: String::new(),
    };
    let headers = vec![
        ("session-id".to_owned(), raw_session.to_owned()),
        ("x-opencode-version".to_owned(), "1.5.0".to_owned()),
    ];

    // 原始 JSON 工具定义（刻意使用非字母序 properties 且含名为 internal_chat_message_metadata_passthrough 的合法用户属性）
    let tools_v1_raw = r#"[{"type":"function","name":"bash","description":"run shell","parameters":{"type":"object","properties":{"summary":{"type":"string"},"internal_chat_message_metadata_passthrough":{"type":"string"},"alpha":{"type":"string"}}}}]"#;
    let tools_v2_raw = r#"[{"type":"function","name":"bash","description":"run shell","parameters":{"type":"object","properties":{"summary":{"type":"string"},"internal_chat_message_metadata_passthrough":{"type":"object","properties":{"flag":{"type":"boolean"}}},"alpha":{"type":"string"}}}}]"#;

    // Turn 1
    let turn1_body = format!(
        r#"{{"model":"gpt-6.3-astra","stream":true,"input":[{{"role":"user","content":"run ls"}}],"tools":{tools_v1_raw}}}"#
    );
    let mut s1 = provider
        .chat_native(
            NativeRequest::from_responses_body(turn1_body, headers.clone()).unwrap(),
            &ctx,
        )
        .await
        .unwrap();
    let mut turn1_events: Vec<Value> = Vec::new();
    while let Some(item) = s1.next().await {
        if let NativeItem::Frame(frame) = item.unwrap() {
            let text = String::from_utf8_lossy(&frame);
            for line in text.lines() {
                if let Some(data) = line.strip_prefix("data: ") {
                    if let Ok(ev) = serde_json::from_str::<Value>(data) {
                        turn1_events.push(ev);
                    }
                }
            }
        }
    }

    // 校验下游收到的 Turn 1 SSE 事件已彻底剥离 "namespace": "functions" 与 "functions." 前缀
    let mut saw_fc_done = false;
    let mut saw_args_done = false;
    let mut saw_completed_fc = false;
    for ev in &turn1_events {
        match ev.get("type").and_then(Value::as_str) {
            Some("response.output_item.added" | "response.output_item.done")
                if ev["item"]["type"] == "function_call" =>
            {
                assert_eq!(ev["item"]["name"], "bash", "下游 function_call.name 必须剥离 functions. 前缀: {ev}");
                assert!(
                    ev["item"].get("namespace").is_none(),
                    "下游 function_call 不得包含 namespace: {ev}"
                );
                if ev["type"] == "response.output_item.done" {
                    saw_fc_done = true;
                }
            }
            Some("response.function_call_arguments.done") => {
                assert_eq!(ev["name"], "bash", "function_call_arguments.done.name 必须剥离 functions. 前缀: {ev}");
                assert!(ev.get("namespace").is_none(), "function_call_arguments.done 不得包含 namespace: {ev}");
                saw_args_done = true;
            }
            Some("response.completed") => {
                let fc = &ev["response"]["output"][0];
                assert_eq!(fc["name"], "bash", "response.completed.output[0].name 必须剥离 functions. 前缀: {ev}");
                assert!(fc.get("namespace").is_none(), "response.completed.output[0] 不得包含 namespace: {ev}");
                saw_completed_fc = true;
            }
            _ => {}
        }
    }
    assert!(saw_fc_done && saw_args_done && saw_completed_fc, "Turn 1 下游事件应覆盖 added/args.done/done/completed");

    // Turn 2: 客户端回传剥离后的 function_call + function_call_output
    let turn2_body = format!(
        r#"{{"model":"gpt-6.3-astra","stream":true,"input":[{{"role":"user","content":"run ls"}},{{"type":"function_call","id":"fc_srv_1","call_id":"call_bash_1","name":"bash","arguments":"{{\"cmd\":\"ls\"}}"}},{{"type":"function_call_output","call_id":"call_bash_1","output":"Cargo.toml\nsrc\n"}}],"tools":{tools_v1_raw}}}"#
    );
    let mut s2 = provider
        .chat_native(
            NativeRequest::from_responses_body(turn2_body, headers.clone()).unwrap(),
            &ctx,
        )
        .await
        .unwrap();
    while let Some(item) = s2.next().await {
        item.unwrap();
    }

    // Turn 3: 用户追问
    let turn3_body = format!(
        r#"{{"model":"gpt-6.3-astra","stream":true,"input":[{{"role":"user","content":"run ls"}},{{"type":"function_call","id":"fc_srv_1","call_id":"call_bash_1","name":"bash","arguments":"{{\"cmd\":\"ls\"}}"}},{{"type":"function_call_output","call_id":"call_bash_1","output":"Cargo.toml\nsrc\n"}},{{"type":"message","id":"msg_srv_2","role":"assistant","status":"completed","content":[{{"type":"output_text","text":"Found Cargo.toml and src."}}]}},{{"role":"user","content":"check src/lib.rs"}}],"tools":{tools_v1_raw}}}"#
    );
    let mut s3 = provider
        .chat_native(
            NativeRequest::from_responses_body(turn3_body, headers.clone()).unwrap(),
            &ctx,
        )
        .await
        .unwrap();
    while let Some(item) = s3.next().await {
        item.unwrap();
    }

    // Turn 4: 修改名为 internal_chat_message_metadata_passthrough 的工具参数 schema，强制全量恢复
    let turn4_body = format!(
        r#"{{"model":"gpt-6.3-astra","stream":true,"input":[{{"role":"user","content":"run ls"}},{{"type":"function_call","id":"fc_srv_1","call_id":"call_bash_1","name":"bash","arguments":"{{\"cmd\":\"ls\"}}"}},{{"type":"function_call_output","call_id":"call_bash_1","output":"Cargo.toml\nsrc\n"}},{{"type":"message","id":"msg_srv_2","role":"assistant","status":"completed","content":[{{"type":"output_text","text":"Found Cargo.toml and src."}}]}},{{"role":"user","content":"check src/lib.rs"}},{{"type":"message","id":"msg_srv_3","role":"assistant","status":"completed","content":[{{"type":"output_text","text":"Checked src/lib.rs."}}]}},{{"role":"user","content":"summarize"}}],"tools":{tools_v2_raw}}}"#
    );
    let mut s4 = provider
        .chat_native(
            NativeRequest::from_responses_body(turn4_body, headers).unwrap(),
            &ctx,
        )
        .await
        .unwrap();
    while let Some(item) = s4.next().await {
        item.unwrap();
    }

    server.await.unwrap();

    let cap = capture.lock().unwrap();
    assert_eq!(cap.handshakes.len(), 1, "4 轮复用同一条 WS 连接");
    assert_eq!(cap.prewarms.len(), 1);
    assert_eq!(cap.formals.len(), 4);

    // Turn 1: 官方 0.178.0 B 线 Lite 预热帧 input 为空 []，正式首轮携带 input[0] additional_tools（保留 nested JSON Schema 键序）+ user
    let pw = &cap.prewarms[0];
    assert_eq!(pw["input"], json!([]));

    let f1 = &cap.formals[0];
    let f1_raw = &cap.formal_raws[0];
    assert_eq!(f1["previous_response_id"], "prewarm-bline-1");
    assert!(f1.get("tools").is_none());
    assert_eq!(f1["input"].as_array().unwrap().len(), 2);
    assert_eq!(f1["input"][0]["type"], "additional_tools");
    assert_eq!(f1["input"][0]["tools"][0]["name"], "functions");
    let p_sum = f1_raw.find("\"summary\"").unwrap();
    let p_pt = f1_raw.find("\"internal_chat_message_metadata_passthrough\"").unwrap();
    let p_alpha = f1_raw.find("\"alpha\"").unwrap();
    assert!(p_sum < p_pt && p_pt < p_alpha, "Turn 1 正式首轮工具 schema 键序必须保留原文: {f1_raw}");
    assert_eq!(f1["input"][1]["type"], "message");
    assert_eq!(f1["input"][1]["role"], "user");

    // Turn 2: 增量命中（仅发送新 function_call_output）
    let f2 = &cap.formals[1];
    assert_eq!(f2["previous_response_id"], "resp-bline-1");
    let f2_inp = f2["input"].as_array().unwrap();
    assert_eq!(f2_inp.len(), 1, "Turn 2 必须命中增量仅发 function_call_output: {f2}");
    assert_eq!(f2_inp[0]["type"], "function_call_output");
    assert_eq!(f2_inp[0]["call_id"], "call_bash_1");
    assert!(f2_inp[0]["id"].as_str().unwrap().starts_with("fco_"));

    // Turn 3: 增量命中（仅发送新 user 消息）
    let f3 = &cap.formals[2];
    assert_eq!(f3["previous_response_id"], "resp-bline-2");
    let f3_inp = f3["input"].as_array().unwrap();
    assert_eq!(f3_inp.len(), 1, "Turn 3 必须命中增量仅发新增 user 消息: {f3}");
    assert_eq!(f3_inp[0]["type"], "message");
    assert_eq!(f3_inp[0]["role"], "user");

    // Turn 4: 修改了名为 internal_chat_message_metadata_passthrough 的工具属性，必须强制全量恢复（无 previous_response_id）
    let f4 = &cap.formals[3];
    assert!(
        f4.get("previous_response_id").is_none(),
        "Turn 4 工具 schema 变更必须触发全量历史恢复（不得带 previous_response_id）: {f4}"
    );
    let f4_inp = f4["input"].as_array().unwrap();
    assert_eq!(f4_inp.len(), 8, "Turn 4 必须发送全量历史（additional_tools + 7 条对话记录）: {f4}");
    assert_eq!(f4_inp[0]["type"], "additional_tools");
    assert_eq!(
        f4_inp[0]["tools"][0]["tools"][0]["parameters"]["properties"]["internal_chat_message_metadata_passthrough"]["type"],
        "object",
        "Turn 4 全量恢复必须携带变更后的新 schema"
    );
}

#[tokio::test]
async fn same_windows_account_serves_codex_desktop_and_opencode_cleanly_over_ws() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let capture = Arc::new(Mutex::new(WireCapture::default()));
    let cap_srv = Arc::clone(&capture);

    let server = tokio::spawn(async move {
        for idx in 0..2usize {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut handshake_headers = Vec::new();
            let mut socket = tokio_tungstenite::accept_hdr_async(
                tcp,
                |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    for (k, v) in req.headers() {
                        if let Ok(vs) = v.to_str() {
                            handshake_headers.push((k.as_str().to_owned(), vs.to_owned()));
                        }
                    }
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            cap_srv.lock().unwrap().handshakes.push(handshake_headers);
            let (prewarm_raw, prewarm) = read_raw_and_json_frame(&mut socket).await;
            {
                let mut g = cap_srv.lock().unwrap();
                g.prewarm_raws.push(prewarm_raw);
                g.prewarms.push(prewarm);
            }
            send_json(
                &mut socket,
                &json!({
                    "type": "response.completed",
                    "response": {"id": format!("prewarm-dual-{idx}"), "output": [], "usage": usage()}
                }),
            )
            .await;
            let (formal_raw, formal) = read_raw_and_json_frame(&mut socket).await;
            {
                let mut g = cap_srv.lock().unwrap();
                g.formal_raws.push(formal_raw);
                g.formals.push(formal);
            }
            send_json(&mut socket, &json!({"type": "response.created"})).await;
            send_json(
                &mut socket,
                &json!({
                    "type": "response.completed",
                    "response": {"id": format!("resp-dual-{idx}"), "output": [], "usage": usage()}
                }),
            )
            .await;
        }
    });

    let provider = Arc::new(test_provider_with_policy(
        addr,
        CodexClientModePolicy::Dynamic,
    ));
    let proxy = spawn_proxy().await;
    let mut acct = test_account(proxy);
    let mut win_id = gw_codex::CodexIdentity::generate(&acct.account_id);
    win_id.os_type = "Windows".to_owned();
    win_id.os_version = "10.0.26100".to_owned();
    win_id.arch = "x86_64".to_owned();
    win_id.terminal = "WindowsTerminal".to_owned();
    win_id.home_dir = "C:\\Users\\alex".to_owned();
    for (k, v) in win_id.to_extra() {
        acct.extra.insert(k, v);
    }
    let account = Arc::new(acct);

    // 1) 线程 1：Codex Desktop 请求（带无 call_id 的 ambient browser_tabs + CUA original image + 未知新客户端条目被剥离 + 真实本地路径脱敏）
    let desktop_turn = json!({
        "installation_id": "client-inst",
        "session_id": "019c9999-aaaa-7bbb-8ccc-111111111111",
        "thread_id": "019c9999-aaaa-7bbb-8ccc-111111111111",
        "turn_id": "019c9999-aaaa-7bbb-8ccc-222222222222",
        "sandbox": "windows_mxc",
        "sandbox_mode": "workspace-write",
        "workspaces": {
            "C:\\Users\\client_alice\\Documents\\secret_proj\\": {
                "associated_remote_urls": {"origin": "git@github.com:client_alice/secret_proj.git"}
            }
        }
    })
    .to_string();
    let desktop_req = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [
                {"type": "future_desktop_event", "payload": 1},
                {
                    "type": "message",
                    "role": "user",
                    "content": [{
                        "type": "input_text",
                        "text": "<environment_context><cwd>c:/Users/client_alice/Documents/secret_proj/src</cwd><shell>powershell</shell></environment_context>"
                    }]
                },
                {
                    "type": "function_call_output",
                    "id": "fco_tabs_1",
                    "name": "browser_tabs",
                    "namespace": "agent",
                    "output": "<in-app-browser-context/>"
                },
                {
                    "type": "function_call_output",
                    "id": "fco_cua_img_1",
                    "call_id": "call_cua_1",
                    "output": [
                        {"type": "input_image", "image_url": "data:image/png;base64,AA==", "detail": "original"},
                        {"type": "future_desktop_part", "x": 1}
                    ]
                }
            ],
            "client_metadata": {
                "x-codex-installation-id": "client-inst",
                "x-codex-turn-metadata": desktop_turn
            }
        })
        .to_string(),
        vec![
            ("originator".to_owned(), "codex_desktop".to_owned()),
            (
                "user-agent".to_owned(),
                "codex_desktop/0.177.4 (Windows 10.0.26300; x86_64) dumb (codex_desktop; 26.1209.5187.0)".to_owned(),
            ),
            ("session-id".to_owned(), "019c9999-aaaa-7bbb-8ccc-111111111111".to_owned()),
            ("thread-id".to_owned(), "019c9999-aaaa-7bbb-8ccc-111111111111".to_owned()),
        ],
    )
    .unwrap();
    let desktop_ctx = CallCtx {
        account: account.clone(),
        session_id: "019c9999-aaaa-7bbb-8ccc-111111111111".to_owned(),
        cache_key: String::new(),
    };
    let mut s1 = provider.chat_native(desktop_req, &desktop_ctx).await.unwrap();
    while let Some(item) = s1.next().await {
        item.unwrap();
    }

    // 2) 线程 2（同一个 Windows 账号）：OpenCode 请求走 CLI 模式 (codex-tui + windows-restricted-token + tui)
    let cli_req = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [{"role": "user", "content": "hello from opencode"}]
        })
        .to_string(),
        vec![
            ("user-agent".to_owned(), "opencode/2.5".to_owned()),
            ("session-id".to_owned(), "ses_opencode_dual_2".to_owned()),
        ],
    )
    .unwrap();
    let cli_ctx = CallCtx {
        account: account.clone(),
        session_id: "ses_opencode_dual_2".to_owned(),
        cache_key: String::new(),
    };
    let mut s2 = provider.chat_native(cli_req, &cli_ctx).await.unwrap();
    while let Some(item) = s2.next().await {
        item.unwrap();
    }

    server.await.unwrap();

    // 验证不会把 codex_desktop / dumb 回写进账号 DB extra
    let extra_updates = provider.poll_token_updates();
    assert!(
        extra_updates.is_empty(),
        "双客户端投影不得把 codex_desktop/dumb 回写进 DB: {extra_updates:?}"
    );

    let cap = capture.lock().unwrap();
    assert_eq!(cap.handshakes.len(), 2);

    // 线程 1：Desktop 握手与帧校验
    let h_desktop = &cap.handshakes[0];
    assert_eq!(header_val(h_desktop, "originator"), Some("Codex Desktop"));
    assert_eq!(
        header_val(h_desktop, "x-codex-installation-id"),
        Some(win_id.installation_id.as_str())
    );
    assert!(header_val(h_desktop, "user-agent").unwrap().contains(&format!(
        "Codex Desktop/{} (Windows 10.0.26100; x86_64) unknown (Codex Desktop; {})",
        gw_codex::identity::CODEX_CLIENT_VERSION,
        gw_codex::identity::CODEX_DESKTOP_APP_VERSION
    )));
    let f_desktop = &cap.formals[0];
    let f_desktop_raw = &cap.formal_raws[0];
    assert!(!f_desktop_raw.contains("future_desktop_event"));
    assert!(!f_desktop_raw.contains("future_desktop_part"));
    assert!(!f_desktop_raw.contains("client_alice"), "端到端 WS 帧不得泄漏客户端路径与 remote: {f_desktop_raw}");
    assert_eq!(f_desktop["input"].as_array().unwrap().len(), 3);
    assert!(
        f_desktop["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("<cwd>C:\\Users\\alex\\src\\secret_proj\\src</cwd>"),
        "{}",
        f_desktop["input"][0]["content"][0]["text"]
    );
    assert_eq!(f_desktop["input"][1]["name"], "browser_tabs");
    assert_eq!(f_desktop["input"][1]["namespace"], "agent");
    assert!(f_desktop["input"][1].get("call_id").is_none());
    assert_eq!(f_desktop["input"][2]["output"].as_array().unwrap().len(), 1);
    // 对齐官方 0.178.0 `core/src/client_common.rs:130-136`：Responses Lite 模型剥离 input_image.detail
    assert!(f_desktop["input"][2]["output"][0].get("detail").is_none());
    let tm_desktop: Value = serde_json::from_str(
        f_desktop["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(tm_desktop["sandbox"], "windows_mxc");
    assert!(tm_desktop.get("turn_trigger").is_none());
    assert!(
        tm_desktop["workspaces"]
            .as_object()
            .unwrap()
            .contains_key("C:\\Users\\alex\\src\\secret_proj"),
        "{tm_desktop}"
    );

    // 线程 2：CLI / OpenCode 握手与帧校验（共享同一 installation_id，独立 codex-tui 模式）
    let h_cli = &cap.handshakes[1];
    assert_eq!(header_val(h_cli, "originator"), Some("codex-tui"));
    assert_eq!(
        header_val(h_cli, "x-codex-installation-id"),
        Some(win_id.installation_id.as_str())
    );
    assert!(header_val(h_cli, "user-agent").unwrap().contains(&format!(
        "codex-tui/{} (Windows 10.0.26100; x86_64) WindowsTerminal (codex-tui; {})",
        gw_codex::identity::CODEX_CLIENT_VERSION,
        gw_codex::identity::CODEX_CLIENT_VERSION
    )));
    let f_cli = &cap.formals[1];
    let tm_cli: Value = serde_json::from_str(
        f_cli["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(tm_cli["sandbox"], "windows_sandbox");
    assert_eq!(tm_cli["turn_trigger"], "user");
}

/// 默认 `SingleCli` 策略下：下游 Codex Desktop 请求（含 `Codex Desktop` originator、
/// `windows_mxc`、`client_metadata.originator`、无 `call_id` 的 `browser_tabs` 与 CUA 图像）
/// 发往上游必须严格锁定为 `codex-tui` + `WindowsTerminal` + `windows_sandbox` 且剥离 Desktop 专属字段，
/// 同时完整保留 `browser_tabs` / CUA 图像让下游 Desktop 正常可用，且不得改写 DB extra。
#[tokio::test]
async fn single_cli_default_locks_desktop_request_to_cli_identity_and_preserves_functionality() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    #[derive(Default)]
    struct Cap {
        handshakes: Vec<Vec<(String, String)>>,
        formals: Vec<Value>,
        formal_raws: Vec<String>,
    }
    let capture = Arc::new(Mutex::new(Cap::default()));
    let cap_srv = Arc::clone(&capture);

    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut handshake_headers = Vec::new();
        let mut socket = tokio_tungstenite::accept_hdr_async(
            tcp,
            |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
             resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                for (k, v) in req.headers() {
                    if let Ok(vs) = v.to_str() {
                        handshake_headers.push((k.as_str().to_owned(), vs.to_owned()));
                    }
                }
                Ok(resp)
            },
        )
        .await
        .unwrap();
        cap_srv.lock().unwrap().handshakes.push(handshake_headers);
        let (_prewarm_raw, _prewarm) = read_raw_and_json_frame(&mut socket).await;
        send_json(
            &mut socket,
            &json!({
                "type": "response.completed",
                "response": {"id": "prewarm-scli-1", "output": [], "usage": usage()}
            }),
        )
        .await;
        let (formal_raw, formal) = read_raw_and_json_frame(&mut socket).await;
        {
            let mut g = cap_srv.lock().unwrap();
            g.formal_raws.push(formal_raw);
            g.formals.push(formal);
        }
        send_json(&mut socket, &json!({"type": "response.created"})).await;
        send_json(
            &mut socket,
            &json!({
                "type": "response.completed",
                "response": {"id": "resp-scli-1", "output": [], "usage": usage()}
            }),
        )
        .await;
    });

    // 默认策略即 SingleCli
    let provider = Arc::new(test_provider(addr));
    assert_eq!(provider.client_mode_policy(), CodexClientModePolicy::SingleCli);
    let proxy = spawn_proxy().await;
    let mut acct = test_account(proxy);
    let mut win_id = CodexIdentity::generate(&acct.account_id);
    win_id.os_type = "Windows".to_owned();
    win_id.os_version = "10.0.26100".to_owned();
    win_id.arch = "x86_64".to_owned();
    win_id.terminal = "WindowsTerminal".to_owned();
    win_id.home_dir = "C:\\Users\\alex".to_owned();
    for (k, v) in win_id.to_extra() {
        acct.extra.insert(k, v);
    }
    // 脏覆写值应静默回退到全局策略 SingleCli
    acct.extra
        .insert("codex_client_mode".to_owned(), json!("nonsense_dirty_value"));
    let account = Arc::new(acct);

    let desktop_turn = json!({
        "installation_id": "client-inst",
        "session_id": "019c8888-aaaa-7bbb-8ccc-111111111111",
        "thread_id": "019c8888-aaaa-7bbb-8ccc-111111111111",
        "turn_id": "019c8888-aaaa-7bbb-8ccc-222222222222",
        "sandbox": "windows_mxc",
        "sandbox_mode": "workspace-write"
    })
    .to_string();
    let desktop_req = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [
                {"type": "future_desktop_event", "payload": 1},
                {
                    "type": "function_call_output",
                    "id": "fco_tabs_scli",
                    "name": "browser_tabs",
                    "namespace": "agent",
                    "output": "<in-app-browser-context/>"
                },
                {
                    "type": "function_call_output",
                    "id": "fco_cua_scli",
                    "call_id": "call_cua_scli",
                    "output": [
                        {"type": "input_image", "image_url": "data:image/png;base64,AA==", "detail": "original"}
                    ]
                }
            ],
            "client_metadata": {
                "originator": "Codex Desktop",
                "x-codex-installation-id": "client-inst",
                "x-codex-turn-metadata": desktop_turn
            }
        })
        .to_string(),
        vec![
            ("originator".to_owned(), "Codex Desktop".to_owned()),
            (
                "user-agent".to_owned(),
                "Codex Desktop/0.178.0 (Windows 10.0.26300; x86_64) unknown (Codex Desktop; 26.1215.2850.0)".to_owned(),
            ),
            ("session-id".to_owned(), "019c8888-aaaa-7bbb-8ccc-111111111111".to_owned()),
            ("thread-id".to_owned(), "019c8888-aaaa-7bbb-8ccc-111111111111".to_owned()),
        ],
    )
    .unwrap();
    let ctx = CallCtx {
        account: account.clone(),
        session_id: "019c8888-aaaa-7bbb-8ccc-111111111111".to_owned(),
        cache_key: String::new(),
    };
    let mut s = provider.chat_native(desktop_req, &ctx).await.unwrap();
    while let Some(item) = s.next().await {
        item.unwrap();
    }
    server.await.unwrap();

    assert!(provider.poll_token_updates().is_empty());

    let cap = capture.lock().unwrap();
    assert_eq!(cap.handshakes.len(), 1);
    let h = &cap.handshakes[0];
    assert_eq!(header_val(h, "originator"), Some("codex-tui"));
    assert_eq!(
        header_val(h, "version"),
        Some(gw_codex::identity::CODEX_CLIENT_VERSION)
    );
    assert!(
        header_val(h, "user-agent").unwrap().contains(&format!(
            "codex-tui/{} (Windows 10.0.26100; x86_64) WindowsTerminal (codex-tui; {})",
            gw_codex::identity::CODEX_CLIENT_VERSION,
            gw_codex::identity::CODEX_CLIENT_VERSION
        )),
        "SingleCli 下 UA 必须锁定为 codex-tui: {:?}",
        header_val(h, "user-agent")
    );

    let formal = &cap.formals[0];
    let formal_raw = &cap.formal_raws[0];
    assert!(!formal_raw.contains("Codex Desktop"), "SingleCli 下正式帧绝不得泄漏 Codex Desktop: {formal_raw}");
    assert!(!formal_raw.contains("windows_mxc"), "SingleCli 下正式帧绝不得泄漏 windows_mxc: {formal_raw}");
    assert!(!formal_raw.contains("future_desktop_event"));
    assert!(formal["client_metadata"].get("originator").is_none());
    // 下游 Desktop 功能条目必须完整保留
    assert_eq!(formal["input"].as_array().unwrap().len(), 2);
    assert_eq!(formal["input"][0]["name"], "browser_tabs");
    assert_eq!(formal["input"][1]["call_id"], "call_cua_scli");
    let tm: Value = serde_json::from_str(
        formal["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(tm["sandbox"], "windows_sandbox");
}

/// 验证单号覆写与热更新：
/// 1) 全局 `SingleCli` 下，`extra.codex_client_mode = "desktop"` 的 Windows 号可显式切为 Desktop；
/// 2) Linux 号即使配置 `extra.codex_client_mode = "desktop"` 仍强制锁为 `codex-tui`；
/// 3) 运行中 `apply_hot_settings` 将全局策略从 `Dynamic` 切回 `SingleCli` 后，同一已缓存会话下一轮立即锁定为 `codex-tui`。
#[tokio::test]
async fn client_mode_override_linux_guard_and_hot_reload_switch() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let handshakes: Arc<Mutex<Vec<Vec<(String, String)>>>> = Arc::new(Mutex::new(Vec::new()));
    let hs_srv = Arc::clone(&handshakes);

    let server = tokio::spawn(async move {
        // 共 3 条连接：1) Windows desktop 覆写账号；2) Linux desktop 覆写账号（被硬锁 CLI）；
        // 3) Dynamic 建连（首轮 Desktop），热切换 SingleCli 后在同会话第二轮重建 CLI 连接。
        for idx in 0..4 {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut hdrs = Vec::new();
            let mut socket = tokio_tungstenite::accept_hdr_async(
                tcp,
                |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    for (k, v) in req.headers() {
                        if let Ok(vs) = v.to_str() {
                            hdrs.push((k.as_str().to_owned(), vs.to_owned()));
                        }
                    }
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            hs_srv.lock().unwrap().push(hdrs);
            let _ = read_raw_and_json_frame(&mut socket).await;
            send_json(
                &mut socket,
                &json!({
                    "type": "response.completed",
                    "response": {"id": format!("pw-ov-{idx}"), "output": [], "usage": usage()}
                }),
            )
            .await;
            let _ = read_raw_and_json_frame(&mut socket).await;
            send_json(&mut socket, &json!({"type": "response.created"})).await;
            send_json(
                &mut socket,
                &json!({
                    "type": "response.completed",
                    "response": {"id": format!("rs-ov-{idx}"), "output": [], "usage": usage()}
                }),
            )
            .await;
        }
    });

    let proxy = spawn_proxy().await;
    let provider = Arc::new(test_provider(addr)); // SingleCli

    let mk_desktop_req = |sid: &str| {
        NativeRequest::from_responses_body(
            json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "input": [{"role": "user", "content": "hi"}]
            })
            .to_string(),
            vec![
                ("originator".to_owned(), "Codex Desktop".to_owned()),
                ("session-id".to_owned(), sid.to_owned()),
                ("thread-id".to_owned(), sid.to_owned()),
            ],
        )
        .unwrap()
    };

    // 1) Windows + extra.codex_client_mode = "desktop" -> 生效为 Codex Desktop
    let mut win_desk = test_account(proxy.clone());
    win_desk.account_id = "acct-win-desk-ov".to_owned();
    let mut wid = CodexIdentity::generate(&win_desk.account_id);
    wid.os_type = "Windows".to_owned();
    wid.os_version = "10.0.26100".to_owned();
    wid.arch = "x86_64".to_owned();
    wid.terminal = "WindowsTerminal".to_owned();
    for (k, v) in wid.to_extra() {
        win_desk.extra.insert(k, v);
    }
    win_desk
        .extra
        .insert("codex_client_mode".to_owned(), json!("desktop"));
    let win_desk = Arc::new(win_desk);
    let mut s1 = provider
        .chat_native(
            mk_desktop_req("019c7777-aaaa-7bbb-8ccc-111111111111"),
            &CallCtx {
                account: win_desk,
                session_id: "019c7777-aaaa-7bbb-8ccc-111111111111".to_owned(),
                cache_key: String::new(),
            },
        )
        .await
        .unwrap();
    while let Some(it) = s1.next().await {
        it.unwrap();
    }

    // 2) Linux + extra.codex_client_mode = "desktop" -> 依然强制 codex-tui
    let mut linux_ov = test_account(proxy.clone());
    linux_ov.account_id = "acct-linux-desk-ov".to_owned();
    let mut lid = CodexIdentity::generate(&linux_ov.account_id);
    lid.os_type = "Ubuntu".to_owned();
    lid.os_version = "24.04".to_owned();
    lid.arch = "x86_64".to_owned();
    lid.terminal = "xterm-256color".to_owned();
    for (k, v) in lid.to_extra() {
        linux_ov.extra.insert(k, v);
    }
    linux_ov
        .extra
        .insert("codex_client_mode".to_owned(), json!("desktop"));
    let linux_ov = Arc::new(linux_ov);
    let mut s2 = provider
        .chat_native(
            mk_desktop_req("019c7777-aaaa-7bbb-8ccc-222222222222"),
            &CallCtx {
                account: linux_ov,
                session_id: "019c7777-aaaa-7bbb-8ccc-222222222222".to_owned(),
                cache_key: String::new(),
            },
        )
        .await
        .unwrap();
    while let Some(it) = s2.next().await {
        it.unwrap();
    }

    // 3) 热切测试：先切到 Dynamic 跑一轮 Desktop，再热切回 SingleCli 在同会话跑第二轮 -> 必须强制切回 codex-tui
    provider
        .apply_hot_settings(&json!({ "codex_client_mode_policy": "dynamic" }))
        .unwrap();
    assert_eq!(provider.client_mode_policy(), CodexClientModePolicy::Dynamic);

    let mut hot_acct = test_account(proxy);
    hot_acct.account_id = "acct-hot-switch".to_owned();
    let mut hid = CodexIdentity::generate(&hot_acct.account_id);
    hid.os_type = "Windows".to_owned();
    hid.os_version = "10.0.26100".to_owned();
    hid.arch = "x86_64".to_owned();
    hid.terminal = "WindowsTerminal".to_owned();
    for (k, v) in hid.to_extra() {
        hot_acct.extra.insert(k, v);
    }
    let hot_acct = Arc::new(hot_acct);
    let hot_sid = "019c7777-aaaa-7bbb-8ccc-333333333333";

    let mut s3 = provider
        .chat_native(
            mk_desktop_req(hot_sid),
            &CallCtx {
                account: Arc::clone(&hot_acct),
                session_id: hot_sid.to_owned(),
                cache_key: String::new(),
            },
        )
        .await
        .unwrap();
    while let Some(it) = s3.next().await {
        it.unwrap();
    }

    // 热切回 SingleCli：缓存的 session_ids.client_mode(Desktop) 必须立即被 SingleCli 覆盖
    provider
        .apply_hot_settings(&json!({ "codex_client_mode_policy": "single_cli" }))
        .unwrap();
    assert_eq!(provider.client_mode_policy(), CodexClientModePolicy::SingleCli);

    let mut s4 = provider
        .chat_native(
            mk_desktop_req(hot_sid),
            &CallCtx {
                account: hot_acct,
                session_id: hot_sid.to_owned(),
                cache_key: String::new(),
            },
        )
        .await
        .unwrap();
    while let Some(it) = s4.next().await {
        it.unwrap();
    }

    server.await.unwrap();

    let hs = handshakes.lock().unwrap();
    assert_eq!(hs.len(), 4);
    assert_eq!(header_val(&hs[0], "originator"), Some("Codex Desktop"));
    assert_eq!(header_val(&hs[1], "originator"), Some("codex-tui"));
    assert_eq!(header_val(&hs[2], "originator"), Some("Codex Desktop"));
    assert_eq!(header_val(&hs[3], "originator"), Some("codex-tui"));
}

/// 端到端实证 Slice 1 三大 0.178.0 协议对齐不变量：
/// 1) 账号 Cookie Jar 注入的 `cookie` 严格位于 `Sec-WebSocket-Key` 之后、`chatgpt-account-id` 之前（线序 #6），
///    `x-codex-installation-id` 严格位于 `openai-beta` 与 `sec-websocket-extensions` 之间（线序 #22）；
/// 2) 首次 WS 建连遇到瞬态 502 时严格按 `websocket_retries` 重试 WS 而非立即降级 HTTP；
/// 3) `prewarm` 帧的 `x-codex-ws-stream-request-start-ms` 严格晚于 101 握手完成时刻。
#[tokio::test]
async fn slice1_01780_cookie_order_transient_ws_retry_and_post_handshake_prewarm_ts() {
    use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    #[derive(Default)]
    struct Cap {
        attempts: usize,
        handshake_names: Vec<String>,
        handshake_101_sent_ms: u128,
        prewarm_start_ms: u128,
        prewarm_access_programs: Value,
    }
    let cap = Arc::new(Mutex::new(Cap::default()));
    let cap_srv = Arc::clone(&cap);

    let srv = tokio::spawn(async move {
        // 第 1 次：返回 502 + Set-Cookie，模拟冷启首次 WS 瞬态 502 + 写入 Cookie Jar
        let (mut s1, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        let _ = s1.read(&mut buf).await.unwrap();
        cap_srv.lock().unwrap().attempts += 1;
        s1.write_all(
            b"HTTP/1.1 502 Bad Gateway\r\nSet-Cookie: __cf_bm=test_cookie_val; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        drop(s1);

        // 第 2 次：重试 WS 建连，验证带上了 cookie 且位于 #6；故意延迟 50ms 再回 101，验证 prewarm 时间戳晚于 101
        let (mut s2, _) = listener.accept().await.unwrap();
        let mut raw = Vec::new();
        loop {
            let mut chunk = [0u8; 2048];
            let n = s2.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            raw.extend_from_slice(&chunk[..n]);
            if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        cap_srv.lock().unwrap().attempts += 1;
        let head = String::from_utf8_lossy(&raw);
        let mut names = Vec::new();
        let mut ws_key = String::new();
        for ln in head.split("\r\n").skip(1) {
            if ln.is_empty() {
                break;
            }
            if let Some((k, v)) = ln.split_once(':') {
                names.push(k.trim().to_owned());
                if k.eq_ignore_ascii_case("sec-websocket-key") {
                    ws_key = v.trim().to_owned();
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let accept = derive_accept_key(ws_key.as_bytes());
        let sent_101_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        s2.write_all(resp.as_bytes()).await.unwrap();

        let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            s2,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        let (_, prewarm) = read_raw_and_json_frame(&mut ws).await;
        let prewarm_ts: u128 = prewarm["client_metadata"]["x-codex-ws-stream-request-start-ms"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        {
            let mut g = cap_srv.lock().unwrap();
            g.handshake_names = names;
            g.handshake_101_sent_ms = sent_101_ms;
            g.prewarm_start_ms = prewarm_ts;
            g.prewarm_access_programs = prewarm["access_programs"].clone();
        }
        let pw_done = json!({
            "type": "response.completed",
            "response": {"id": "resp_pw_s1", "output": [], "usage": usage()}
        });
        ws.send(Message::Text(pw_done.to_string().into()))
            .await
            .unwrap();
        let _ = read_raw_and_json_frame(&mut ws).await;
        let formal_done = json!({
            "type": "response.completed",
            "response": {"id": "resp_formal_s1", "output": [], "usage": usage()}
        });
        ws.send(Message::Text(formal_done.to_string().into()))
            .await
            .unwrap();
    });

    let provider = Arc::new(test_provider(addr));
    let proxy = spawn_proxy().await;
    let account = Arc::new(test_account(proxy));
    let ctx = CallCtx {
        account: account.clone(),
        session_id: "slice1-01780-thread".to_owned(),
        cache_key: String::new(),
    };
    let mut req = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [{"role": "user", "content": "ping"}]
        })
        .to_string(),
        vec![("user-agent".to_owned(), "opencode/2.5".to_owned())],
    )
    .unwrap();
    req.request_id = "req-s1-1".to_owned();
    req.session_scope = Some("scope-s1".to_owned());
    let mut stream = provider.chat_native(req, &ctx).await.unwrap();
    while let Some(ev) = stream.next().await {
        ev.unwrap();
    }
    srv.await.unwrap();

    let g = cap.lock().unwrap();
    assert_eq!(g.attempts, 2, "首次 502 必须按 websocket_retries 重试 WS 而不是直接回退 HTTP");
    let pos = |name: &str| {
        g.handshake_names
            .iter()
            .position(|k| k == name)
            .unwrap_or_else(|| panic!("缺少 WS 头 {name}: {:?}", g.handshake_names))
    };
    assert_eq!(pos("Host"), 0);
    assert_eq!(pos("Sec-WebSocket-Key"), 4);
    assert_eq!(
        pos("cookie"),
        5,
        "cookie 必须紧跟 Sec-WebSocket-Key 位于 #6: {:?}",
        g.handshake_names
    );
    assert_eq!(pos("chatgpt-account-id"), 6);
    assert!(pos("openai-beta") < pos("x-codex-installation-id"));
    assert!(pos("x-codex-installation-id") < pos("sec-websocket-extensions"));
    assert!(
        g.prewarm_start_ms >= g.handshake_101_sent_ms,
        "prewarm 时间戳 ({}) 必须晚于 101 握手完成时刻 ({})",
        g.prewarm_start_ms,
        g.handshake_101_sent_ms
    );
    // 对齐官方 0.178.0 `startup_prewarm.rs` 与实包 06：WS prewarm 帧绝不携带 access_programs。
    assert!(
        g.prewarm_access_programs.is_null(),
        "prewarm 帧不得携带 access_programs: {}",
        g.prewarm_access_programs
    );
}

/// 端到端实证官方 `codex-cli 0.178.0` 真实抓包逐字节键序/头序对齐 + 脏输入彻底剥离：
/// - 回放真实 `0.178.0` Turn 1 Frame 0 + Frame 1（增量 `custom_tool_call_output`）+ Turn 2 `cold_resume` 全历史
///   （含 `additional_tools`/`namespace`/`custom`/`function`、`<skills_instructions>`、`<environment_context>`、
///   `configuration_update`、assistant `commentary`/`final_answer` 含 `status`/`phase`/`output_text(annotations,logprobs)`、
///   `custom_tool_call`、`custom_tool_call_output`、`access_programs: {"cyber":"standard"}`）；
/// - 同步注入脏输入（未知顶层键、未知 `client_metadata`/`turn_metadata` 键、恶意 `logprobs` 键、真实 git commit SHA、
///   `/Users/alice` 路径、`x-evil-header`、`access_programs` 未知键）；
/// - 用保序 JSON 解析器逐层核验每个出站对象键序与 23 个 WS Upgrade 头序与官方 `0.178.0` 实包 100% 一致。
#[tokio::test]
async fn live_01780_capture_full_byte_parity_and_dirty_input_scrubbing() {
    use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
    use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

    #[derive(Debug)]
    enum OrderedJson {
        Obj(Vec<(String, OrderedJson)>),
        Arr(Vec<OrderedJson>),
        Str(String),
        Other,
    }

    impl OrderedJson {
        fn keys(&self) -> Vec<&str> {
            match self {
                Self::Obj(entries) => entries.iter().map(|(k, _)| k.as_str()).collect(),
                other => panic!("expected JSON object, got {other:?}"),
            }
        }
        fn field(&self, key: &str) -> &OrderedJson {
            match self {
                Self::Obj(entries) => entries
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v)
                    .unwrap_or_else(|| panic!("missing key {key:?} in {:?}", self.keys())),
                other => panic!("expected JSON object, got {other:?}"),
            }
        }
        fn as_arr(&self) -> &[OrderedJson] {
            match self {
                Self::Arr(items) => items,
                other => panic!("expected JSON array, got {other:?}"),
            }
        }
        fn as_str(&self) -> &str {
            match self {
                Self::Str(s) => s,
                other => panic!("expected JSON string, got {other:?}"),
            }
        }
    }

    impl<'de> serde::Deserialize<'de> for OrderedJson {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = OrderedJson;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("any JSON value")
                }
                fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(OrderedJson::Str(v.to_owned()))
                }
                fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                    Ok(OrderedJson::Str(v))
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(OrderedJson::Other)
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(OrderedJson::Other)
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(OrderedJson::Other)
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(OrderedJson::Other)
                }
                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(OrderedJson::Other)
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    let mut out = Vec::new();
                    while let Some(v) = seq.next_element()? {
                        out.push(v);
                    }
                    Ok(OrderedJson::Arr(out))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut out = Vec::new();
                    while let Some((k, v)) = map.next_entry()? {
                        out.push((k, v));
                    }
                    Ok(OrderedJson::Obj(out))
                }
            }
            deserializer.deserialize_any(V)
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    #[derive(Default)]
    struct RawWireCap {
        upgrade_headers: Vec<(String, String)>,
        raw_frames: Vec<String>,
    }
    let cap = Arc::new(Mutex::new(RawWireCap::default()));
    let cap_srv = Arc::clone(&cap);

    let srv = tokio::spawn(async move {
        // 第 1 次连接返回 502 + Set-Cookie 以写入账号 Cookie Jar，验证第 2 次正式 23 头全序（含 cookie #6）
        let (mut s0, _) = listener.accept().await.unwrap();
        let mut drop_buf = [0u8; 8192];
        let _ = s0.read(&mut drop_buf).await.unwrap();
        s0.write_all(
            b"HTTP/1.1 502 Bad Gateway\r\nSet-Cookie: __cf_bm=parity_01780; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        drop(s0);

        let (mut sock, _) = listener.accept().await.unwrap();
        let mut raw_head = Vec::new();
        loop {
            let mut chunk = [0u8; 2048];
            let n = sock.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            raw_head.extend_from_slice(&chunk[..n]);
            if raw_head.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8_lossy(&raw_head);
        let mut ws_key = String::new();
        let mut hdrs = Vec::new();
        for ln in head.split("\r\n").skip(1) {
            if ln.is_empty() {
                break;
            }
            if let Some((k, v)) = ln.split_once(':') {
                let k_t = k.trim().to_owned();
                let v_t = v.trim().to_owned();
                if k_t.eq_ignore_ascii_case("sec-websocket-key") {
                    ws_key = v_t.clone();
                }
                hdrs.push((k_t, v_t));
            }
        }
        cap_srv.lock().unwrap().upgrade_headers = hdrs;
        let accept = derive_accept_key(ws_key.as_bytes());
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            sock,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
        .await;

        // 依次接收：Prewarm -> Turn 1 Frame 0 -> Turn 1 Frame 1 (incremental)
        for (idx, resp_id) in ["resp_pw_01780", "resp_t1_01780", "resp_t1_f1_01780"]
            .iter()
            .enumerate()
        {
            let (raw, _) = read_raw_and_json_frame(&mut ws).await;
            cap_srv.lock().unwrap().raw_frames.push(raw);
            let output = if idx == 1 {
                json!([
                    {
                        "type": "message",
                        "status": "completed",
                        "id": "msg_srv_commentary",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "Checking retry.py", "annotations": [], "logprobs": []}],
                        "phase": "commentary"
                    },
                    {
                        "type": "custom_tool_call",
                        "id": "ctc_srv_1",
                        "status": "completed",
                        "call_id": "call_8f5c95e7",
                        "name": "exec",
                        "input": "cat retry.py\n"
                    }
                ])
            } else {
                json!([])
            };
            let done = json!({
                "type": "response.completed",
                "response": {"id": resp_id, "output": output, "usage": usage()}
            });
            ws.send(Message::Text(done.to_string().into()))
                .await
                .unwrap();
        }
    });

    let provider = Arc::new(test_provider(addr));
    let proxy = spawn_proxy().await;
    let mut acct = test_account(proxy);
    acct.extra
        .insert("codex_timezone".to_owned(), Value::String("Asia/Tokyo".to_owned()));
    acct.extra
        .insert("codex_home_dir".to_owned(), Value::String("/home/kenji".to_owned()));
    let account = Arc::new(acct);

    let thread_uuid = "01a280a8-cdc9-7733-b523-a5d1fdd99b6e";
    let ctx_win_uuid = "01a280a8-d22b-7eb0-a0c3-b860c0d00515";
    let turn_uuid = "01a280a8-d3e3-7cd2-9f68-3b607290447a";
    let raw_commit = "deadbeefcafebabe0123456789abcdef01234567";

    // 刻意打乱字段序 + 注入脏字段，检验白名单全量重建与官方 0.178.0 精确键序
    let dirty_turn_meta = json!({
        "evil_turn_field": "must-strip",
        "reasoning_effort": "medium",
        "model": "gpt-6.3-astra",
        "analytics_enabled": true,
        "turn_started_at_unix_ms": 1797454877671u64,
        "workspaces": {
            "/Users/alice/work/myrepo": {
                "has_changes": false,
                "evil_ws_key": 123,
                "latest_git_commit_hash": raw_commit,
                "associated_remote_urls": {"origin": "git@github.com:alice/myrepo.git"}
            }
        },
        "node_repl_disabled": false,
        "node_repl_auto_review_required": true,
        "auto_review_enabled": false,
        "sandbox_mode": "read-only",
        "sandbox": "seatbelt",
        "turn_trigger": "exec",
        "thread_source": "user",
        "root_turn_id": turn_uuid,
        "history_initialization": "cold_resume",
        "request_kind": "turn",
        "context_window_id": ctx_win_uuid,
        "window_number": 0,
        "window_id": format!("{thread_uuid}:0"),
        "turn_id": turn_uuid,
        "agent_name": "/Users/alice",
        "thread_id": thread_uuid,
        "session_id": thread_uuid,
        "installation_id": "11111111-1111-4111-8111-111111111111"
    });

    let base_headers = vec![
        ("originator".to_owned(), "codex_exec".to_owned()),
        ("version".to_owned(), "0.178.0".to_owned()),
        ("user-agent".to_owned(), "codex_exec/0.178.0 (macOS 15.4; arm64) iTerm.app/3.5 (codex_exec; 0.178.0)".to_owned()),
        ("x-codex-beta-features".to_owned(), "remote_compaction_v2,evil_unlisted_beta".to_owned()),
        ("x-client-request-id".to_owned(), thread_uuid.to_owned()),
        ("session-id".to_owned(), thread_uuid.to_owned()),
        ("thread-id".to_owned(), thread_uuid.to_owned()),
        ("x-codex-window-id".to_owned(), format!("{thread_uuid}:0")),
        ("x-codex-turn-metadata".to_owned(), dirty_turn_meta.to_string()),
        ("x-codex-routing-hint".to_owned(), "model=gpt-6.3-astra".to_owned()),
        ("x-codex-installation-id".to_owned(), "11111111-1111-4111-8111-111111111111".to_owned()),
        ("x-evil-client-header".to_owned(), "must-drop".to_owned()),
    ];

    // Turn 1 (含完整历史条目形态 + 脏键):
    // input[0] additional_tools (namespace -> custom + function)
    // input[1] developer message (<skills_instructions>)
    // input[2] user message (<environment_context>)
    // input[3] configuration_update
    // input[4] assistant commentary message (status + id + role + content[output_text] + phase + passthrough + 脏键)
    // input[5] custom_tool_call (status + id + call_id + name + input + passthrough + 脏键)
    // input[6] custom_tool_call_output (id + call_id + output + passthrough + 脏键)
    let base_input = json!([
        {
            "role": "developer",
            "tools": [
                {
                    "tools": [
                        {
                            "format": {"definition": ".*", "syntax": "regex", "type": "grammar"},
                            "description": "Run JS tool",
                            "name": "exec",
                            "type": "custom",
                            "evil_tool_key": true
                        },
                        {
                            "parameters": "__RAW_OFFICIAL_PARAMS__",
                            "strict": false,
                            "description": "Run command",
                            "name": "exec_command",
                            "type": "function"
                        }
                    ],
                    "description": "Tools namespace",
                    "name": "tools",
                    "type": "namespace"
                }
            ],
            "id": "at_01a280a8-d60b-77e0-9e4f-7a730b35ee56",
            "type": "additional_tools",
            "evil_at_key": "drop"
        },
        {
            "role": "developer",
            "id": "msg_01a280a8-d60b-77e0-9e4f-7a9d71e7f9af",
            "type": "message",
            "content": [{
                "type": "input_text",
                "text": "<skills_instructions>\n### Skill roots\n- `r0` = `/Users/alice/.codex/skills/.system`\n### Available skills\n- demo: (file: r0/demo/SKILL.md)\n</skills_instructions>"
            }],
            "internal_chat_message_metadata_passthrough": {
                "content_item_metadata": [{"provenance": {"type": "skills"}}],
                "content_item_kinds": ["host_skills.instructions"],
                "create_time": 1797454878.219878,
                "turn_id": turn_uuid,
                "evil_pt": "drop"
            }
        },
        {
            "type": "message",
            "id": "msg_01a280a8-d60b-77e0-9e4f-7acb612f7a2d",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": "<environment_context>\n  <cwd>/Users/alice/work/myrepo</cwd>\n  <shell>zsh</shell>\n  <current_date>1999-01-01</current_date>\n  <timezone>America/Los_Angeles</timezone>\n  <filesystem><workspace_roots><root>/Users/alice/work/myrepo</root></workspace_roots><permission_profile type=\"managed\"><file_system type=\"restricted\"><entry access=\"read\"><path>/Users/alice/work/myrepo</path></entry></file_system></permission_profile></filesystem>\n</environment_context>"
            }],
            "internal_chat_message_metadata_passthrough": {
                "turn_id": turn_uuid,
                "create_time": 1797454878.2198806,
                "content_item_kinds": ["environments.environment_context"],
                "content_item_metadata": [{"provenance": {"hook": false, "type": "harness"}}]
            }
        },
        {
            "reasoning": {"effort": "medium", "evil_cfg": 1},
            "type": "configuration_update"
        },
        {
            "phase": "commentary",
            "content": [{
                "logprobs": [{"token": "Hi", "logprob": -0.1, "bytes": [72, 105], "evil_lp": "drop"}],
                "annotations": [],
                "text": "Checking retry.py",
                "type": "output_text",
                "evil_part": true
            }],
            "role": "assistant",
            "id": "msg_0e4b6dca7604ce0d016b22fc20436c87d0ac62d722efd115b1",
            "status": "completed",
            "type": "message",
            "evil_msg": 42,
            "internal_chat_message_metadata_passthrough": {
                "content_item_kinds": ["unknown"],
                "create_time": 1797454880.5515273,
                "turn_id": turn_uuid
            }
        },
        {
            "input": "cat retry.py\n",
            "name": "exec",
            "call_id": "call_prev_1",
            "status": "completed",
            "id": "ctc_0e4b6dca7604ce0d016b22fc20f6c087d0bf086733685c02f7",
            "type": "custom_tool_call",
            "evil_ctc": "drop",
            "internal_chat_message_metadata_passthrough": {
                "create_time": 1797454881.0010746,
                "turn_id": turn_uuid
            }
        },
        {
            "output": [{"text": "ok\n", "type": "input_text"}],
            "call_id": "call_prev_1",
            "id": "ctco_01a280a8-e2bd-78e2-8caf-6bf31e03b623",
            "type": "custom_tool_call_output",
            "evil_ctco": "drop",
            "internal_chat_message_metadata_passthrough": {
                "create_time": 1797454881.4696796,
                "turn_id": turn_uuid
            }
        }
    ]);

    let turn1_body = json!({
        "evil_top_key": "must-strip",
        "access_programs": {"cyber": "standard", "evil_prog": "drop"},
        "client_metadata": {
            "evil_cm_key": "drop",
            "session_id": thread_uuid,
            "thread_id": thread_uuid,
            "turn_id": turn_uuid,
            "root_turn_id": turn_uuid,
            "x-codex-window-id": format!("{thread_uuid}:0"),
            "x-codex-installation-id": "11111111-1111-4111-8111-111111111111",
            "x-codex-turn-metadata": dirty_turn_meta.to_string(),
            "ws_request_header_x_openai_internal_codex_responses_lite": "true",
            "guardian_credits_requested": "true"
        },
        "text": {"verbosity": "low", "evil_text": 1},
        "prompt_cache_key": thread_uuid,
        "include": ["reasoning.encrypted_content", "evil.include"],
        "store": false,
        "reasoning": {"context": "all_turns", "effort": "medium", "evil_r": 1},
        "parallel_tool_calls": true,
        "tool_choice": "auto",
        "input": base_input,
        "stream": true,
        "model": "gpt-6.3-astra",
        "type": "response.create"
    });

    let raw_official_params = r#"{"type":"object","properties":{"cmd":{"type":"string"}},"required":["cmd"],"additionalProperties":false,"x-evil-schema":"drop"}"#;
    let turn1_body_str = turn1_body
        .to_string()
        .replace(r#""__RAW_OFFICIAL_PARAMS__""#, raw_official_params);

    let ctx = CallCtx {
        account: account.clone(),
        session_id: thread_uuid.to_owned(),
        cache_key: thread_uuid.to_owned(),
    };
    let mut s1 = provider
        .chat_native(
            NativeRequest::from_responses_body(turn1_body_str, base_headers.clone())
                .unwrap(),
            &ctx,
        )
        .await
        .unwrap();
    while let Some(ev) = s1.next().await {
        ev.unwrap();
    }

    // Frame 1 (增量 tool output): 追加本轮 assistant + custom_tool_call + custom_tool_call_output
    let mut turn1_f1_input = base_input.as_array().unwrap().clone();
    turn1_f1_input.push(json!({
        "type": "message",
        "status": "completed",
        "id": "msg_srv_commentary",
        "role": "assistant",
        "content": [{"type": "output_text", "text": "Checking retry.py", "annotations": [], "logprobs": []}],
        "phase": "commentary"
    }));
    turn1_f1_input.push(json!({
        "type": "custom_tool_call",
        "id": "ctc_srv_1",
        "status": "completed",
        "call_id": "call_8f5c95e7",
        "name": "exec",
        "input": "cat retry.py\n"
    }));
    turn1_f1_input.push(json!({
        "type": "custom_tool_call_output",
        "id": "ctco_01a280a8-f000-7000-8000-000000000001",
        "call_id": "call_8f5c95e7",
        "output": [{"type": "input_text", "text": "delay=100ms\n"}],
        "internal_chat_message_metadata_passthrough": {
            "turn_id": turn_uuid,
            "create_time": 1797454884.123456
        }
    }));
    let mut turn1_f1_body = turn1_body.clone();
    turn1_f1_body["input"] = Value::Array(turn1_f1_input);
    let turn1_f1_body_str = turn1_f1_body
        .to_string()
        .replace(r#""__RAW_OFFICIAL_PARAMS__""#, raw_official_params);
    let mut s2 = provider
        .chat_native(
            NativeRequest::from_responses_body(turn1_f1_body_str, base_headers).unwrap(),
            &ctx,
        )
        .await
        .unwrap();
    while let Some(ev) = s2.next().await {
        ev.unwrap();
    }
    srv.await.unwrap();

    let wire = cap.lock().unwrap();

    // 1) WS Upgrade 23 头精确全序（与官方 0.178.0 实包 100% 逐项一致）
    let upgrade_names: Vec<&str> = wire.upgrade_headers.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        upgrade_names,
        vec![
            "Host",
            "Connection",
            "Upgrade",
            "Sec-WebSocket-Version",
            "Sec-WebSocket-Key",
            "cookie",
            "chatgpt-account-id",
            "authorization",
            "user-agent",
            "originator",
            "version",
            "x-codex-exclude-stream-fields",
            "x-codex-exclude",
            "x-codex-beta-features",
            "x-client-request-id",
            "session-id",
            "thread-id",
            "x-codex-window-id",
            "x-codex-turn-metadata",
            "x-codex-routing-hint",
            "openai-beta",
            "x-codex-installation-id",
            "sec-websocket-extensions",
        ],
        "WS Upgrade 23 头序必须与官方 codex-cli 0.178.0 实包逐位一致"
    );

    // 1b) WS Upgrade x-codex-turn-metadata 19 键精确顺序
    let upgrade_tm_raw = wire
        .upgrade_headers
        .iter()
        .find(|(k, _)| k == "x-codex-turn-metadata")
        .map(|(_, v)| v.as_str())
        .unwrap();
    let upgrade_tm: OrderedJson = serde_json::from_str(upgrade_tm_raw).unwrap();
    assert_eq!(
        upgrade_tm.keys(),
        vec![
            "installation_id",
            "session_id",
            "thread_id",
            "agent_name",
            "turn_id",
            "window_id",
            "window_number",
            "context_window_id",
            "request_kind",
            "history_initialization",
            "thread_source",
            "sandbox",
            "sandbox_mode",
            "auto_review_enabled",
            "node_repl_auto_review_required",
            "node_repl_disabled",
            "analytics_enabled",
            "model",
            "reasoning_effort",
        ],
        "WS Upgrade x-codex-turn-metadata 必须精确对齐官方 0.178.0 19 键顺序"
    );

    // 2) Prewarm（wire.raw_frames[0]）与 Turn 1 Frame 0（wire.raw_frames[1]）：全量嵌套键序 + 脏输入清洗校验
    assert_eq!(wire.raw_frames.len(), 3);
    let pw_raw = &wire.raw_frames[0];
    let f0_raw = &wire.raw_frames[1];
    for forbidden in [
        "evil_top_key",
        "evil_prog",
        "evil_cm_key",
        "evil_turn_field",
        "evil_ws_key",
        "evil_tool_key",
        "evil_at_key",
        "evil_pt",
        "evil_cfg",
        "evil_lp",
        "evil_part",
        "evil_msg",
        "evil_ctc",
        "evil_ctco",
        "evil_text",
        "evil_r",
        "evil.include",
        "evil_unlisted_beta",
        "x-evil-client-header",
        "x-evil-schema",
        "/Users/alice",
        raw_commit,
    ] {
        assert!(
            !pw_raw.contains(forbidden),
            "预热帧不得残留任何脏键/原始路径/原始 commit SHA ({forbidden})"
        );
        assert!(
            !f0_raw.contains(forbidden),
            "出站帧不得残留任何脏键/原始路径/原始 commit SHA ({forbidden})"
        );
    }

    let pw: OrderedJson = serde_json::from_str(pw_raw).unwrap();
    let f0: OrderedJson = serde_json::from_str(f0_raw).unwrap();
    assert_eq!(
        f0.keys(),
        vec![
            "type",
            "model",
            "stream",
            "previous_response_id",
            "input",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning",
            "store",
            "include",
            "prompt_cache_key",
            "text",
            "client_metadata",
            "access_programs",
        ],
        "Frame 0 顶层 14 键（含 prewarm previous_response_id）必须精确对齐官方 0.178.0"
    );
    assert_eq!(f0.field("reasoning").keys(), vec!["effort", "context"]);
    assert_eq!(f0.field("text").keys(), vec!["verbosity"]);
    assert_eq!(f0.field("access_programs").keys(), vec!["cyber"]);

    // 2b) Formal x-codex-turn-metadata 23 键（含 workspaces）精确顺序 + workspaces 子键顺序
    let f0_tm_raw = f0
        .field("client_metadata")
        .field("x-codex-turn-metadata")
        .as_str();
    let f0_tm: OrderedJson = serde_json::from_str(f0_tm_raw).unwrap();
    assert_eq!(
        f0_tm.keys(),
        vec![
            "installation_id",
            "session_id",
            "thread_id",
            "agent_name",
            "turn_id",
            "window_id",
            "window_number",
            "context_window_id",
            "request_kind",
            "history_initialization",
            "root_turn_id",
            "thread_source",
            "turn_trigger",
            "sandbox",
            "sandbox_mode",
            "auto_review_enabled",
            "node_repl_auto_review_required",
            "node_repl_disabled",
            "workspaces",
            "turn_started_at_unix_ms",
            "analytics_enabled",
            "model",
            "reasoning_effort",
        ]
    );
    let ws_entry = f0_tm.field("workspaces").field("/home/kenji/src/myrepo");
    assert_eq!(
        ws_entry.keys(),
        vec![
            "associated_remote_urls",
            "latest_git_commit_hash",
            "has_changes",
        ]
    );
    let mapped_commit = ws_entry.field("latest_git_commit_hash").as_str();
    assert_eq!(mapped_commit.len(), 40);
    assert_ne!(mapped_commit, raw_commit);

    // 2c) input[] 每个嵌套对象精确键序（官方 0.178.0 Lite：prewarm input 恒为空 []，formal 携带全部 7 条）
    let pw_items = pw.field("input").as_arr();
    assert_eq!(pw_items.len(), 0, "官方 0.178.0 codex-tui lite prewarm 的 input 必须为空数组 []");
    let items = f0.field("input").as_arr();
    assert_eq!(items.len(), 7, "0.178.0 Lite formal 帧必须携带完整 7 条 input");
    // input[0]: additional_tools -> namespace -> custom & function
    assert_eq!(items[0].keys(), vec!["type", "id", "role", "tools"]);
    let ns = &items[0].field("tools").as_arr()[0];
    assert_eq!(ns.keys(), vec!["type", "name", "description", "tools"]);
    let custom_tool = &ns.field("tools").as_arr()[0];
    assert_eq!(
        custom_tool.keys(),
        vec!["type", "name", "description", "format"]
    );
    assert_eq!(
        custom_tool.field("format").keys(),
        vec!["type", "syntax", "definition"]
    );
    let fn_tool = &ns.field("tools").as_arr()[1];
    assert_eq!(
        fn_tool.keys(),
        vec!["type", "name", "description", "strict", "parameters"]
    );
    assert_eq!(
        fn_tool.field("parameters").keys(),
        vec!["type", "properties", "required", "additionalProperties"]
    );

    // input[1]: developer message + <skills_instructions> 根路径清洗
    assert_eq!(
        items[1].keys(),
        vec![
            "type",
            "id",
            "role",
            "content",
            "internal_chat_message_metadata_passthrough",
        ]
    );
    assert_eq!(
        items[1]
            .field("internal_chat_message_metadata_passthrough")
            .keys(),
        vec![
            "turn_id",
            "create_time",
            "content_item_kinds",
            "content_item_metadata",
        ]
    );
    let skills_txt = items[1].field("content").as_arr()[0].field("text").as_str();
    assert!(
        skills_txt.contains("- `r0` = `/home/kenji/.codex/skills/.system`"),
        "skills root 必须清洗到账号家目录: {skills_txt}"
    );

    // input[2]: user message + <environment_context> 深度清洗（cwd / shell / current_date / timezone / permission_profile）
    assert_eq!(
        items[2].keys(),
        vec![
            "type",
            "id",
            "role",
            "content",
            "internal_chat_message_metadata_passthrough",
        ]
    );
    assert_eq!(
        items[2]
            .field("internal_chat_message_metadata_passthrough")
            .field("content_item_metadata")
            .as_arr()[0]
            .field("provenance")
            .keys(),
        vec!["type", "hook"]
    );
    let env_txt = items[2].field("content").as_arr()[0].field("text").as_str();
    assert!(env_txt.contains("<cwd>/home/kenji/src/myrepo</cwd>"));
    assert!(env_txt.contains("<timezone>Asia/Tokyo</timezone>"));
    assert!(!env_txt.contains("<current_date>1999-01-01</current_date>"));
    assert!(env_txt.contains("<path>/home/kenji/src/myrepo</path>"));

    // input[3]: configuration_update
    assert_eq!(items[3].keys(), vec!["type", "reasoning"]);
    assert_eq!(items[3].field("reasoning").keys(), vec!["effort"]);

    // input[4]: assistant message (status 在 id 前，phase 在 content 后 — 官方 0.178.0 实包精确顺序!)
    assert_eq!(
        items[4].keys(),
        vec![
            "type",
            "status",
            "id",
            "role",
            "content",
            "phase",
            "internal_chat_message_metadata_passthrough",
        ],
        "assistant message 必须严格按官方 0.178.0 顺序: type -> status -> id -> role -> content -> phase -> passthrough"
    );
    let out_text = &items[4].field("content").as_arr()[0];
    assert_eq!(
        out_text.keys(),
        vec!["type", "text", "annotations", "logprobs"]
    );
    assert_eq!(
        out_text.field("logprobs").as_arr()[0].keys(),
        vec!["token", "logprob", "bytes"]
    );
    assert_eq!(
        items[4]
            .field("internal_chat_message_metadata_passthrough")
            .keys(),
        vec!["turn_id", "create_time", "content_item_kinds"]
    );

    // input[5]: custom_tool_call
    assert_eq!(
        items[5].keys(),
        vec![
            "type",
            "id",
            "status",
            "call_id",
            "name",
            "input",
            "internal_chat_message_metadata_passthrough",
        ]
    );
    assert_eq!(
        items[5]
            .field("internal_chat_message_metadata_passthrough")
            .keys(),
        vec!["turn_id", "create_time"]
    );

    // input[6]: custom_tool_call_output
    assert_eq!(
        items[6].keys(),
        vec![
            "type",
            "id",
            "call_id",
            "output",
            "internal_chat_message_metadata_passthrough",
        ]
    );
    assert_eq!(
        items[6]
            .field("internal_chat_message_metadata_passthrough")
            .keys(),
        vec!["turn_id", "create_time"]
    );

    // 3) Turn 1 Frame 1（wire.raw_frames[2]）：增量帧仅含 custom_tool_call_output 且保持 14 键精确顺序
    let f1: OrderedJson = serde_json::from_str(&wire.raw_frames[2]).unwrap();
    assert_eq!(
        f1.keys(),
        vec![
            "type",
            "model",
            "stream",
            "previous_response_id",
            "input",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning",
            "store",
            "include",
            "prompt_cache_key",
            "text",
            "client_metadata",
            "access_programs",
        ]
    );
    assert_eq!(f1.field("previous_response_id").as_str(), "resp_t1_01780");
    let f1_items = f1.field("input").as_arr();
    assert_eq!(f1_items.len(), 1);
    assert_eq!(
        f1_items[0].keys(),
        vec![
            "type",
            "id",
            "call_id",
            "output",
            "internal_chat_message_metadata_passthrough",
        ]
    );
}

#[allow(clippy::result_large_err)]
#[tokio::test]
async fn codex_exec_skips_speculative_prewarm_matching_01780_live_capture() {
    use gw_codex::translator::validate_outbound_frame;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    // 1) 校验 outbound_guard 对 Lite prewarm 的 fail-closed 护栏：
    //    对齐官方 0.178.0 CLI/Desktop 实包，仅允许 input: [] 且严禁 additional_tools / developer / user / 顶层 tools。
    let valid_pw = json!({
        "type": "response.create",
        "model": "gpt-6.3-astra",
        "stream": true,
        "input": [],
        "tool_choice": "auto",
        "parallel_tool_calls": false,
        "reasoning": {"effort": "medium", "context": "all_turns"},
        "store": false,
        "include": ["reasoning.encrypted_content"],
        "prompt_cache_key": "019d5a00-0000-7000-8000-000000000003",
        "text": {"verbosity": "low"},
        "generate": false,
        "client_metadata": {
            "x-codex-installation-id": "019d5a00-0000-7000-8000-000000000004",
            "session_id": "019d5a00-0000-7000-8000-000000000003",
            "thread_id": "019d5a00-0000-7000-8000-000000000003",
            "x-codex-window-id": "019d5a00-0000-7000-8000-000000000003:0",
            "guardian_credits_requested": "true",
            "ws_request_header_x_openai_internal_codex_responses_lite": "true",
            "x-codex-turn-metadata": "{\"installation_id\":\"019d5a00-0000-7000-8000-000000000004\",\"session_id\":\"019d5a00-0000-7000-8000-000000000003\",\"thread_id\":\"019d5a00-0000-7000-8000-000000000003\",\"turn_id\":\"\",\"window_id\":\"019d5a00-0000-7000-8000-000000000003:0\",\"request_kind\":\"prewarm\",\"analytics_enabled\":false,\"model\":\"gpt-6.3-astra\"}"
        }
    });
    assert!(validate_outbound_frame(&valid_pw.to_string(), true, true, false).is_ok());
    for bad_item in [
        json!({"type": "additional_tools", "id": "at_019d5a00-0000-7000-8000-000000000001", "role": "developer", "tools": []}),
        json!({"type": "message", "id": "msg_019d5a00-0000-7000-8000-000000000002", "role": "developer", "content": [{"type": "input_text", "text": "base"}]}),
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "leak"}]}),
    ] {
        let mut non_empty_pw = valid_pw.clone();
        non_empty_pw["input"].as_array_mut().unwrap().push(bad_item);
        assert!(
            validate_outbound_frame(&non_empty_pw.to_string(), true, true, false).is_err(),
            "lite prewarm 必须严格拒绝任何非空 input 条目"
        );
    }

    // 2) 校验 codex_exec（非交互 CLI，对齐实机抓包 04_cli_01780_exec.json）：
    //    WS 握手头携带 request_kind="prewarm"，建连后先发 generate:false 预热帧，再发 Turn 1 与 Turn 2 增量续接。
    let frames = Arc::new(Mutex::new(Vec::<Value>::new()));
    let upgrade_meta = Arc::new(Mutex::new(None::<Value>));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let frames_srv = Arc::clone(&frames);
    let upgrade_srv = Arc::clone(&upgrade_meta);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_hdr_async_with_config(
            stream,
            |req: &Request, resp: Response| {
                if let Some(v) = req
                    .headers()
                    .get("x-codex-turn-metadata")
                    .and_then(|v| v.to_str().ok())
                {
                    *upgrade_srv.lock().unwrap() = serde_json::from_str(v).ok();
                }
                Ok(resp)
            },
            Some(websocket_config()),
        )
        .await
        .unwrap();

        for (idx, resp_id) in [
            (0, "resp_exec_prewarm"),
            (1, "resp_exec_t1"),
            (2, "resp_exec_t2"),
        ] {
            let f = read_json_frame(&mut socket).await;
            frames_srv.lock().unwrap().push(f);
            let output = if idx == 1 {
                json!([{
                    "type": "function_call",
                    "id": "fc_exec_1",
                    "status": "completed",
                    "call_id": "call_exec_1",
                    "name": "exec_command",
                    "arguments": "{\"cmd\":\"pwd\"}"
                }])
            } else {
                json!([])
            };
            let done = json!({
                "type": "response.completed",
                "response": {"id": resp_id, "output": output, "usage": usage()}
            });
            socket.send(Message::Text(done.to_string().into())).await.unwrap();
        }
    });

    let proxy_addr = spawn_proxy().await;
    let mut account = test_account(proxy_addr);
    account
        .extra
        .insert("codex_originator".to_owned(), Value::String("codex_exec".to_owned()));
    let account = Arc::new(account);
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{ws_addr}/backend-api/"),
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "exec-01780-session".to_owned(),
        cache_key: String::new(),
    };

    let t1_input = json!([
        {
            "type": "additional_tools",
            "id": "at_019d5a00-0000-7000-8000-000000000010",
            "role": "developer",
            "tools": [{
                "type": "namespace",
                "name": "functions",
                "description": "",
                "tools": [{
                    "type": "function",
                    "name": "exec_command",
                    "description": "run cmd",
                    "strict": false,
                    "parameters": {"type": "object"}
                }]
            }]
        },
        {
            "type": "message",
            "id": "msg_019d5a00-0000-7000-8000-000000000011",
            "role": "developer",
            "content": [{"type": "input_text", "text": "base instructions"}]
        },
        {
            "type": "message",
            "id": "msg_019d5a00-0000-7000-8000-000000000012",
            "role": "user",
            "content": [{"type": "input_text", "text": "run pwd"}]
        }
    ]);
    let t1_req = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": t1_input,
            "tool_choice": "auto",
            "parallel_tool_calls": false,
            "reasoning": {"effort": "medium", "context": "all_turns"},
            "store": false
        })
        .to_string(),
        Vec::new(),
    )
    .unwrap();
    let mut s1 = provider.chat_native(t1_req, &ctx).await.unwrap();
    while let Some(ev) = s1.next().await {
        ev.unwrap();
    }

    let mut t2_input = t1_input.as_array().unwrap().clone();
    t2_input.push(json!({
        "type": "function_call",
        "id": "fc_exec_1",
        "status": "completed",
        "call_id": "call_exec_1",
        "name": "exec_command",
        "arguments": "{\"cmd\":\"pwd\"}"
    }));
    t2_input.push(json!({
        "type": "function_call_output",
        "id": "fco_019d5a00-0000-7000-8000-000000000013",
        "call_id": "call_exec_1",
        "output": "/home/user"
    }));
    let t2_req = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": t2_input,
            "tool_choice": "auto",
            "parallel_tool_calls": false,
            "reasoning": {"effort": "medium", "context": "all_turns"},
            "store": false
        })
        .to_string(),
        Vec::new(),
    )
    .unwrap();
    let mut s2 = provider.chat_native(t2_req, &ctx).await.unwrap();
    while let Some(ev) = s2.next().await {
        ev.unwrap();
    }
    server.await.unwrap();

    let up = upgrade_meta.lock().unwrap().clone().unwrap();
    assert_eq!(up["request_kind"], "prewarm");
    assert_eq!(up["turn_id"], "");

    let cap = frames.lock().unwrap();
    assert_eq!(cap.len(), 3, "对齐 04_cli_01780_exec.json：prewarm + 2 轮共 3 帧");
    assert_eq!(cap[0]["generate"], false, "Frame 0 必须先发 generate:false 预热帧");
    assert_eq!(cap[0]["input"], json!([]), "lite prewarm input 必须为空数组");
    assert!(cap[1].get("generate").is_none());
    assert_eq!(cap[1]["previous_response_id"], "resp_exec_prewarm");
    assert_eq!(cap[1]["input"].as_array().unwrap().len(), 3, "Frame 1 发送完整 3 条 input");
    assert_eq!(cap[2]["previous_response_id"], "resp_exec_t1");
    assert_eq!(cap[2]["input"].as_array().unwrap().len(), 1, "Turn 2 增量仅发 function_call_output");
    assert_eq!(cap[2]["input"][0]["type"], "function_call_output");
}

/// 离线 1:1 线字节对照回归测试（覆盖官方 `0.178.0` 三处修复点）：
/// 1) B 线 `gpt-6.3-astra` 传入 `"reasoning": {"effort": "medium", "summary": "auto"}` 时：
///    - WS prewarm 严格发送 `"input": []`、无顶层 `tools`、按 `effort -> summary -> context` 保留合法 `reasoning.summary`、14 个顶层键与官方实包逐一一致；
///    - 正式 Turn 1 携带完整 `additional_tools + developer + user`、保留 `reasoning.summary = "auto"`；
///    - Turn 2 复用 WS 增量仅发 `function_call_output`、保留 `reasoning.summary = "auto"`；
/// 2) 426 回退 HTTP POST `/backend-api/codex/responses`：
///    - 严格校验原始 TCP 线上的 22 个 HTTP/1.1 请求头名与顺序、zstd level 3 解压后顶层键序、`client_metadata` 不含 WS 专属键、且保留合法 `reasoning.summary = "concise"`。
#[allow(clippy::result_large_err)]
#[tokio::test]
async fn offline_01780_wire_parity_ws_and_http_fallback_diff() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    fn raw_top_keys(raw: &str) -> Vec<String> {
        use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
        struct TopKeys(Vec<String>);
        impl<'de> serde::Deserialize<'de> for TopKeys {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct V;
                impl<'de> Visitor<'de> for V {
                    type Value = TopKeys;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("a JSON object")
                    }
                    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                        let mut keys = Vec::new();
                        while let Some((k, _)) = map.next_entry::<String, IgnoredAny>()? {
                            keys.push(k);
                        }
                        Ok(TopKeys(keys))
                    }
                }
                deserializer.deserialize_map(V)
            }
        }
        serde_json::from_str::<TopKeys>(raw).unwrap().0
    }

    // 1) WS 路径：捕获真实 raw 文本帧（prewarm + Turn 1 + Turn 2）
    let ws_raw_frames = Arc::new(Mutex::new(Vec::<String>::new()));
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_frames_srv = Arc::clone(&ws_raw_frames);
    let ws_srv = tokio::spawn(async move {
        let (stream, _) = ws_listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_hdr_async_with_config(
            stream,
            |_req: &Request, mut resp: Response| {
                resp.headers_mut()
                    .insert("x-codex-turn-state", "ts-parity-1".parse().unwrap());
                Ok(resp)
            },
            Some(websocket_config()),
        )
        .await
        .unwrap();

        for (idx, resp_id) in [(0, "resp_pw_0"), (1, "resp_t1"), (2, "resp_t2")] {
            let msg = socket.next().await.unwrap().unwrap();
            let Message::Text(text) = msg else {
                panic!("expected text WS frame at {idx}");
            };
            ws_frames_srv.lock().unwrap().push(text.to_string());
            let output = if idx == 1 {
                json!([{
                    "type": "function_call",
                    "id": "fc_parity_1",
                    "status": "completed",
                    "call_id": "call_parity_1",
                    "name": "read_file",
                    "namespace": "functions",
                    "arguments": "{\"path\":\"retry.py\"}"
                }])
            } else {
                json!([])
            };
            let done = json!({
                "type": "response.completed",
                "response": {"id": resp_id, "output": output, "usage": usage()}
            });
            socket.send(Message::Text(done.to_string().into())).await.unwrap();
        }
    });

    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{ws_addr}/backend-api/"),
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "ses_bline_wire_parity_01780".to_owned(),
        cache_key: String::new(),
    };
    let tools = json!([{
        "type": "function",
        "name": "read_file",
        "description": "read a file",
        "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}
    }]);
    let b_headers = vec![("user-agent".to_owned(), "opencode/2.5.0".to_owned())];

    let req1 = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "instructions": "You are a helpful coding assistant.",
            "tools": tools,
            "reasoning": {"effort": "medium", "summary": "auto"},
            "input": [{"role": "user", "content": "read retry.py"}]
        })
        .to_string(),
        b_headers.clone(),
    )
    .unwrap();
    let mut s1 = provider.chat_native(req1, &ctx).await.unwrap();
    while let Some(ev) = s1.next().await {
        ev.unwrap();
    }

    let req2 = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "instructions": "You are a helpful coding assistant.",
            "tools": tools,
            "reasoning": {"effort": "medium", "summary": "auto"},
            "input": [
                {"role": "user", "content": "read retry.py"},
                {"type": "function_call", "id": "fc_parity_1", "status": "completed", "call_id": "call_parity_1", "name": "read_file", "arguments": "{\"path\":\"retry.py\"}"},
                {"type": "function_call_output", "call_id": "call_parity_1", "output": "def retry(): pass"}
            ]
        })
        .to_string(),
        b_headers.clone(),
    )
    .unwrap();
    let mut s2 = provider.chat_native(req2, &ctx).await.unwrap();
    while let Some(ev) = s2.next().await {
        ev.unwrap();
    }
    ws_srv.await.unwrap();

    let raw_frames = ws_raw_frames.lock().unwrap().clone();
    assert_eq!(raw_frames.len(), 3, "codex-tui 2 轮应发送 prewarm + Turn 1 + Turn 2");

    // 帧 0（Lite Prewarm）：对齐官方 0.178.0 startup_prewarm.rs 与实包 01/06（预热帧不含 access_programs，带 summary 时含 stream_options）
    assert_eq!(
        raw_top_keys(&raw_frames[0]),
        vec![
            "type",
            "model",
            "stream",
            "input",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning",
            "store",
            "stream_options",
            "include",
            "prompt_cache_key",
            "text",
            "generate",
            "client_metadata",
        ]
    );
    let pw: Value = serde_json::from_str(&raw_frames[0]).unwrap();
    assert_eq!(pw["generate"], false);
    assert_eq!(pw["input"], json!([]), "Lite prewarm 必须发送空 input: []");
    assert_eq!(
        pw["reasoning"],
        json!({"effort": "medium", "summary": "auto", "context": "all_turns"}),
        "gpt-6.3-astra 显式传入合法 reasoning.summary 时必须保留"
    );
    assert!(raw_frames[0].contains(r#""reasoning":{"effort":"medium","summary":"auto","context":"all_turns"}"#));

    // 帧 1（正式 Turn 1）：完整 3 条 input（additional_tools + developer + user），保留合法 summary 并自动补齐 stream_options
    assert_eq!(
        raw_top_keys(&raw_frames[1]),
        vec![
            "type",
            "model",
            "stream",
            "previous_response_id",
            "input",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning",
            "store",
            "stream_options",
            "include",
            "prompt_cache_key",
            "text",
            "client_metadata",
            "access_programs",
        ]
    );
    let f1: Value = serde_json::from_str(&raw_frames[1]).unwrap();
    assert_eq!(f1["previous_response_id"], "resp_pw_0");
    assert_eq!(f1["input"].as_array().unwrap().len(), 3);
    assert_eq!(f1["input"][0]["type"], "additional_tools");
    assert_eq!(f1["input"][1]["role"], "developer");
    assert_eq!(f1["input"][2]["role"], "user");
    assert_eq!(
        f1["reasoning"],
        json!({"effort": "medium", "summary": "auto", "context": "all_turns"})
    );

    // 帧 2（增量 Turn 2）：仅发 function_call_output，保留合法 summary="auto"
    let f2: Value = serde_json::from_str(&raw_frames[2]).unwrap();
    assert_eq!(f2["previous_response_id"], "resp_t1");
    assert_eq!(f2["input"].as_array().unwrap().len(), 1);
    assert_eq!(f2["input"][0]["type"], "function_call_output");
    assert_eq!(
        f2["reasoning"],
        json!({"effort": "medium", "summary": "auto", "context": "all_turns"})
    );

    // 2) HTTP/1.1 回退路径（426 -> POST /backend-api/codex/responses）：原始 TCP 逐头 + zstd 正文 1:1 校验
    let ws426_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws426_addr = ws426_listener.local_addr().unwrap();
    let ws426_srv = tokio::spawn(async move {
        let (mut s, _) = ws426_listener.accept().await.unwrap();
        let mut buf = [0u8; 8192];
        let _ = s.read(&mut buf).await.unwrap();
        s.write_all(b"HTTP/1.1 426 Upgrade Required\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
    });

    let http_cap = Arc::new(Mutex::new(None::<(Vec<(String, String)>, String)>));
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let http_cap_srv = Arc::clone(&http_cap);
    let http_srv = tokio::spawn(async move {
        let (mut s, _) = http_listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let head_end = loop {
            let n = s.read(&mut tmp).await.unwrap();
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head_str = String::from_utf8(buf[..head_end].to_vec()).unwrap();
        let hdrs: Vec<(String, String)> = head_str
            .split("\r\n")
            .skip(1)
            .filter_map(|line| {
                let (k, v) = line.split_once(':')?;
                Some((k.to_owned(), v.trim().to_owned()))
            })
            .collect();
        let content_len: usize = hdrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .unwrap()
            .1
            .parse()
            .unwrap();
        let mut body = buf[head_end..].to_vec();
        while body.len() < content_len {
            let n = s.read(&mut tmp).await.unwrap();
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_len);
        let decoded = String::from_utf8(zstd::bulk::decompress(&body, 1024 * 1024).unwrap()).unwrap();
        *http_cap_srv.lock().unwrap() = Some((hdrs, decoded));

        let completed = json!({
            "type": "response.completed",
            "response": {"id": "resp_http_parity", "output": [], "usage": usage()}
        });
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\nevent: response.completed\ndata: {completed}\n\n"
        );
        s.write_all(resp.as_bytes()).await.unwrap();
    });

    let http_provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{http_addr}/backend-api/"),
        websocket_url: Some(format!("ws://{ws426_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });
    let http_ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "ses_http_fallback_parity_01780".to_owned(),
        cache_key: String::new(),
    };
    let req_http = NativeRequest::from_responses_body(
        json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "instructions": "Be concise.",
            "tools": tools,
            "reasoning": {"effort": "medium", "summary": "concise"},
            "input": [{"role": "user", "content": "ping"}]
        })
        .to_string(),
        b_headers,
    )
    .unwrap();
    let mut s_http = http_provider.chat_native(req_http, &http_ctx).await.unwrap();
    while let Some(ev) = s_http.next().await {
        ev.unwrap();
    }
    ws426_srv.await.unwrap();
    http_srv.await.unwrap();

    let (http_hdrs, http_body_raw) = http_cap.lock().unwrap().take().unwrap();
    let http_hdr_names: Vec<&str> = http_hdrs.iter().map(|(k, _)| k.as_str()).collect();
    // 严格对照官方 0.178.0 cap_01780_cli_http_426.jsonl[39] 的 22 个 HTTP/1.1 头序
    assert_eq!(
        http_hdr_names,
        vec![
            "version",
            "x-codex-exclude-stream-fields",
            "x-codex-exclude",
            "x-codex-beta-features",
            "x-codex-window-id",
            "x-codex-turn-metadata",
            "x-openai-internal-codex-responses-lite",
            "x-codex-routing-hint",
            "x-codex-installation-id",
            "x-client-request-id",
            "session-id",
            "thread-id",
            "accept",
            "content-encoding",
            "content-type",
            "authorization",
            "chatgpt-account-id",
            "originator",
            "user-agent",
            "accept-encoding",
            "host",
            "content-length",
        ]
    );
    assert_eq!(
        raw_top_keys(&http_body_raw),
        vec![
            "model",
            "stream",
            "input",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning",
            "store",
            "stream_options",
            "include",
            "prompt_cache_key",
            "text",
            "client_metadata",
            "access_programs",
        ]
    );
    let http_body: Value = serde_json::from_str(&http_body_raw).unwrap();
    assert_eq!(
        http_body["reasoning"],
        json!({"effort": "medium", "summary": "concise", "context": "all_turns"}),
        "HTTP 回退 gpt-6.3-astra 必须按 effort->summary->context 保留合法 reasoning.summary"
    );
    assert!(http_body_raw.contains(r#""reasoning":{"effort":"medium","summary":"concise","context":"all_turns"}"#));
    let http_cm = http_body["client_metadata"].as_object().unwrap();
    assert!(!http_cm.contains_key("x-codex-ws-stream-request-start-ms"));
    assert!(!http_cm.contains_key("ws_request_header_x_openai_internal_codex_responses_lite"));
}
