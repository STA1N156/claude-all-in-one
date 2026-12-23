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
    // B14：对齐官方 0.178.0（client_websockets.rs:2154-2173），轮内重连不再补发 prewarm，
    // 直接在新连接上发全量正式帧（previous_response_id 为 null，完整 2 条 input）。
    assert!(forms[2].2["previous_response_id"].is_null());
    assert_eq!(forms[2].2["input"].as_array().unwrap().len(), 2);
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
async fn ws_401_and_429_do_not_fallback_to_http_replay() {
    for (status, reason, expected_kind) in [
        (401_u16, "Unauthorized", gw_core::error::UpstreamErrorKind::TokenInvalid),
        (429_u16, "Too Many Requests", gw_core::error::UpstreamErrorKind::RateLimited),
    ] {
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_hits = Arc::new(AtomicUsize::new(0));
        let http_hits_clone = http_hits.clone();
        let http_task = tokio::spawn(async move {
            if let Ok((mut stream, _)) = http_listener.accept().await {
                http_hits_clone.fetch_add(1, Ordering::SeqCst);
                let _ = read_http_request(&mut stream).await;
                write_http(&mut stream, status, r#"{"error":{"code":"rejected"}}"#, "").await;
            }
        });
        let ws_task = tokio::spawn(async move {
            let (mut stream, _) = ws_listener.accept().await.unwrap();
            let _ = read_http_request(&mut stream).await;
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });
        let mut config = test_config(ws_addr);
        config.chatgpt_base_url = format!("http://{http_addr}/backend-api/");
        let provider = Arc::new(CodexProvider::new(config));
        let error = run_turn(provider, test_context(&format!("no-fb-{status}")))
            .await
            .unwrap_err();
        assert_eq!(error.kind, expected_kind, "status {status} 应映射为 {expected_kind:?}: {error:?}");
        assert_eq!(
            http_hits.load(Ordering::SeqCst),
            0,
            "WS {status} 严禁回退 HTTP 重放"
        );
        http_task.abort();
        ws_task.await.unwrap();
    }
}

/// B11：WS 正式帧写出后，上游未产生任何生成事件即返回 401 `token_revoked`，
/// 必须保留 `NotSubmitted`（不得被 `RequestWritten` 吞掉导致无法触发刷新/切号）且绝不回退 HTTP。
#[tokio::test]
async fn slice2_b11_ws_formal_frame_401_token_revoked_preserves_not_submitted_and_no_http_fallback()
{
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let http_hits = Arc::new(AtomicUsize::new(0));
    let http_hits_clone = Arc::clone(&http_hits);
    let http_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = http_listener.accept().await {
            http_hits_clone.fetch_add(1, Ordering::SeqCst);
            let _ = read_http_request(&mut stream).await;
            write_http(&mut stream, 401, r#"{"error":{"code":"token_revoked"}}"#, "").await;
        }
    });
    let ws_task = tokio::spawn(async move {
        let (stream, _) = ws_listener.accept().await.unwrap();
        let mut socket =
            tokio_tungstenite::accept_async_with_config(stream, Some(websocket_config()))
                .await
                .unwrap();
        let prewarm = read_json_frame(&mut socket).await;
        assert_eq!(prewarm["generate"], false);
        send_json(
            &mut socket,
            &json!({
                "type": "response.completed",
                "response": {"id": "prewarm-revoked", "output": [], "usage": usage()}
            }),
        )
        .await;
        let formal = read_json_frame(&mut socket).await;
        assert_eq!(formal["type"], "response.create");
        // 生成前立即返回 401 token_revoked（无 response.created）
        send_json(
            &mut socket,
            &json!({
                "type": "error",
                "status": 401,
                "error": {
                    "type": "authentication_error",
                    "code": "token_revoked",
                    "message": "Your authentication token has been revoked."
                }
            }),
        )
        .await;
    });

    let mut config = test_config(ws_addr);
    config.chatgpt_base_url = format!("http://{http_addr}/backend-api/");
    let provider = Arc::new(CodexProvider::new(config));
    let err = run_turn(provider, test_context("ws-formal-401-revoked"))
        .await
        .unwrap_err();
    assert_eq!(err.kind, gw_core::error::UpstreamErrorKind::TokenInvalid);
    assert_eq!(
        err.delivery,
        gw_core::error::RequestDelivery::NotSubmitted,
        "WS 首帧 401 token_revoked 必须保留 NotSubmitted 以便 worker 刷新/切号: {err:?}"
    );
    assert_eq!(
        http_hits.load(Ordering::SeqCst),
        0,
        "WS 首帧 401 token_revoked 严禁回退 HTTP 重放"
    );
    http_task.abort();
    ws_task.await.unwrap();
}

#[tokio::test]
async fn ws_426_upgrade_required_falls_back_to_http() {
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_task = tokio::spawn(async move {
        let (mut stream, _) = ws_listener.accept().await.unwrap();
        let _ = read_http_request(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 426 Upgrade Required\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
    });
    let sse = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-426\",\"output\":[],\"usage\":{\"input_tokens\":2,\"output_tokens\":3}}}\n\n".to_owned();
    let (http_addr, http_task) = spawn_http(vec![sse], "response.completed", 0).await;
    let mut config = test_config(ws_addr);
    config.chatgpt_base_url = format!("http://{http_addr}/backend-api/");
    let provider = Arc::new(CodexProvider::new(config));
    let items = run_turn(provider, test_context("ws-426")).await.unwrap();
    assert!(items.iter().any(|item| matches!(item, NativeItem::Frame(_))));
    ws_task.await.unwrap();
    http_task.await.unwrap();
}

/// P1 #8：HTTP 服务端回了 200 SSE 响应头后迟迟不发首事件时，prime() 必须受 deadline 约束及时失败，绝不无限持锁。
#[tokio::test]
async fn http_prime_timeout_bounds_stalled_server_after_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        // 响应头后悬挂不发任何 SSE 事件
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    });
    let provider = Arc::new(test_http_provider(addr, 60));
    let err = tokio::time::timeout(
        std::time::Duration::from_millis(800),
        run_turn(provider, test_context("http-prime-stall")),
    )
    .await
    .expect("HTTP prime 必须在超时内返回，不得无限持锁")
    .unwrap_err();
    assert!(matches!(err.kind, gw_core::error::UpstreamErrorKind::Network));
    assert!(
        err.delivery.may_have_executed(),
        "HTTP 已返回 200 响应头后 prime 超时属于送达未知: {err:?}"
    );
    http_task.abort();
}

/// P2 #25：连续返回 previous_response_not_found 或 websocket_connection_limit_reached 时，
/// 单次请求各自最多恢复 1 次即报错终止，绝不死循环。
#[tokio::test]
async fn ws_recovery_loops_are_bounded_to_at_most_one_retry_each() {
    // 1) 连续两次 previous_response_not_found -> 第 1 次重试全量，第 2 次直接返回错误
    let (addr, server, forms) = spawn_ws(vec![vec![
        Action::Complete,
        Action::PreviousNotFound,
        Action::PreviousNotFound,
    ]])
    .await;
    let provider = Arc::new(test_provider(addr, 2_000));
    let ctx = test_context("bounded-prev-not-found");
    run_turn(provider.clone(), ctx.clone()).await.unwrap();
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        run_turn(provider, ctx),
    )
    .await
    .expect("连续 previous_response_not_found 必须在 1 次恢复后终止")
    .unwrap_err();
    assert!(err.delivery.may_have_executed());
    server.await.unwrap();
    assert_eq!(
        forms.lock().unwrap().len(),
        3,
        "Turn 1 (1帧) + Turn 2 首次 + 最多 1 次全量恢复 = 共 3 帧"
    );

    // 2) 连续两次 websocket_connection_limit_reached -> 第 1 次重连，第 2 次直接返回错误
    let (addr2, server2, forms2) = spawn_ws(vec![
        vec![Action::Complete, Action::ConnectionLimit],
        vec![Action::ConnectionLimit],
    ])
    .await;
    let provider2 = Arc::new(test_provider(addr2, 2_000));
    let ctx2 = test_context("bounded-conn-limit");
    run_turn(provider2.clone(), ctx2.clone()).await.unwrap();
    let err2 = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        run_turn(provider2, ctx2),
    )
    .await
    .expect("连续 connection_limit 必须在 1 次重连后终止")
    .unwrap_err();
    assert!(err2.delivery.may_have_executed());
    server2.await.unwrap();
    assert_eq!(
        forms2.lock().unwrap().len(),
        3,
        "Turn 1 (1帧) + Turn 2 首次 + 最多 1 次重连 = 共 3 帧"
    );
}

/// New P1 #5：HTTP 200 SSE 首事件即返回显式生成前拒绝（401 / 429），
/// 不得被包进 RequestWritten（may_have_executed 须为 false），以保留 401 刷新与配额切号恢复能力。
#[tokio::test]
async fn http_200_sse_explicit_pre_generation_rejection_preserves_recovery() {
    let sse = "event: error\ndata: {\"type\":\"error\",\"status\":401,\"error\":{\"type\":\"authentication_error\",\"code\":\"token_expired\",\"message\":\"expired\"}}\n\n".to_owned();
    let (addr, http_task) = spawn_http(vec![sse], "error", 0).await;
    let provider = Arc::new(test_http_provider(addr, 500));
    let err = run_turn(provider, test_context("http-sse-401"))
        .await
        .unwrap_err();
    assert_eq!(err.kind, gw_core::error::UpstreamErrorKind::TokenInvalid);
    assert!(
        !err.delivery.may_have_executed(),
        "HTTP 200 SSE 首事件显式 401 拒绝属于生成前失败，不得标为 Unknown: {err:?}"
    );
    http_task.await.unwrap();
}

/// R1 P2：HTTP SSE 携带截断的 zstd 流（在 response.completed 之后截断帧尾）必须报错，不得静默成功。
#[tokio::test]
async fn http_sse_truncated_zstd_after_completed_returns_error() {
    let sse = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-zstd\",\"output\":[],\"usage\":{\"input_tokens\":2,\"output_tokens\":2}}}\n\n";
    // 流式压缩并 flush 让 response.completed 提前落盘，然后去掉 zstd 结束帧尾模拟截断。
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    std::io::Write::write_all(&mut encoder, sse.as_bytes()).unwrap();
    std::io::Write::flush(&mut encoder).unwrap();
    let full = encoder.finish().unwrap();
    let truncated = full[..full.len().saturating_sub(3)].to_vec();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut stream).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-encoding: zstd\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            truncated.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&truncated).await.unwrap();
    });
    let provider = Arc::new(test_http_provider(addr, 500));
    let err = run_turn(provider, test_context("http-trunc-zstd"))
        .await
        .unwrap_err();
    assert!(
        matches!(err.kind, gw_core::error::UpstreamErrorKind::Network),
        "截断 zstd 帧尾必须在完成前触发网络/解压错误: {err:?}"
    );
    http_task.await.unwrap();
}

/// P2 #3：压缩 HTTP SSE 流在收到 response.completed 后若迟迟不闭合（超 EOF 宽限），
/// 必须返回错误，绝不能把未校验帧尾的压缩流当作干净成功。
#[tokio::test]
async fn http_sse_compressed_eof_timeout_after_completed_returns_error() {
    let sse = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-zstd-hang\",\"output\":[],\"usage\":{\"input_tokens\":2,\"output_tokens\":2}}}\n\n";
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    std::io::Write::write_all(&mut encoder, sse.as_bytes()).unwrap();
    std::io::Write::flush(&mut encoder).unwrap();
    let partial = encoder.get_ref().clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut stream).await;
        // 分块传输发送已 flush 的 response.completed 压缩块，随后悬挂不发送 0-chunk EOF 与 zstd 帧尾
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-encoding: zstd\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";
        stream.write_all(head.as_bytes()).await.unwrap();
        let chunk_hdr = format!("{:x}\r\n", partial.len());
        stream.write_all(chunk_hdr.as_bytes()).await.unwrap();
        stream.write_all(&partial).await.unwrap();
        stream.write_all(b"\r\n").await.unwrap();
        stream.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    });
    let provider = Arc::new(test_http_provider(addr, 4_000));
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        run_turn(provider, test_context("http-zstd-eof-timeout")),
    )
    .await
    .expect("压缩流 EOF 宽限超时必须返回错误而非悬挂")
    .unwrap_err();
    assert!(
        matches!(err.kind, gw_core::error::UpstreamErrorKind::Network),
        "压缩流未到 EOF 不得记为成功: {err:?}"
    );
    http_task.abort();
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
    let first: Value = read_json_frame(&mut socket).await;
    let mut buffered_first = if first["generate"] == false {
        send_json(
            &mut socket,
            &json!({
                "type": "response.completed",
                "response": {"id": format!("prewarm-{}", index + 1), "output": [], "usage": usage()}
            }),
        )
        .await;
        None
    } else {
        Some(first)
    };
    for (action_index, action) in actions.into_iter().enumerate() {
        let formal = match buffered_first.take() {
            Some(frame) => frame,
            None => read_json_frame(&mut socket).await,
        };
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
