use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use futures::{SinkExt, StreamExt};
use gw_core::account::Account;
use gw_core::error::{RequestDelivery, UpstreamErrorKind};
use gw_core::provider::{CallCtx, NativeItem, NativeRequest, Provider};
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::handshake::server::{Request as WsRequest, Response as WsResponse};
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
async fn native_stream_and_companion_default_analytics_off() {
    let logical = logical_request();
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, ws_frames) = spawn_ws_server(3, Arc::clone(&ws_capture), false).await;
    let http_capture = Arc::new(Mutex::new(Vec::new()));
    // 默认 analytics_enabled = false：仅发 wham/accounts/check 与 codex/models 两次伴随请求，不发 analytics。
    let (http_addr, http_task) = spawn_http_server(Arc::clone(&http_capture), false, 2).await;
    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{http_addr}/backend-api/"),
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        ..CodexConfig::default()
    });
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

    let next_request = next_tool_followup_request(&logical);
    let mut next_stream = provider.chat_native(next_request, &ctx).await.unwrap();
    while let Some(item) = next_stream.next().await {
        item.unwrap();
    }

    tokio::time::timeout(std::time::Duration::from_secs(2), http_task)
        .await
        .unwrap()
        .unwrap();
    // 给后台任务留出极短窗口，确认没有额外的 analytics POST 漏发。
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    let frames = ws_frames.lock().unwrap();
    assert_eq!(frames.len(), 3);
    // 确认出站 WS 帧的 client_metadata["x-codex-turn-metadata"] 声明 analytics_enabled: false。
    for frame in frames.iter() {
        if let Some(meta_str) = frame
            .pointer("/client_metadata/x-codex-turn-metadata")
            .and_then(Value::as_str)
        {
            let meta: Value = serde_json::from_str(meta_str).unwrap();
            assert_eq!(
                meta.get("analytics_enabled").and_then(Value::as_bool),
                Some(false),
                "默认配置下出站帧必须声明 analytics_enabled=false: {meta_str}"
            );
        }
    }

    let requests = http_capture.lock().unwrap();
    let paths = requests
        .iter()
        .map(|request| request.path.as_str())
        .collect::<Vec<_>>();
    let models_path = format!(
        "/backend-api/codex/models?client_version={}",
        gw_codex::identity::CODEX_CLIENT_VERSION
    );
    assert_eq!(
        paths,
        [
            "/backend-api/wham/accounts/check",
            models_path.as_str(),
        ]
    );
    assert_eq!(requests[0].method, "GET");
    assert_eq!(
        header(&requests[0].headers, "user-agent"),
        golden_user_agent()
    );
    let check_header_names: Vec<String> = requests[0]
        .headers
        .iter()
        .map(|(k, _)| k.to_ascii_lowercase())
        .filter(|k| k != "host")
        .collect();
    assert_eq!(
        check_header_names,
        [
            "user-agent",
            "authorization",
            "chatgpt-account-id",
            "accept",
            "accept-encoding",
        ],
        "0.177.3 wham/accounts/check 请求头顺序必须与真包一致"
    );
    assert_eq!(
        header(&requests[0].headers, "chatgpt-account-id"),
        "acct-golden-0000"
    );
    assert!(
        opt_header(&requests[0].headers, "originator").is_none(),
        "0.177.3 wham/accounts/check 不应携带 originator 头"
    );
    assert_eq!(
        header(&requests[0].headers, "accept-encoding"),
        "zstd,gzip"
    );
    assert_eq!(
        header(&requests[1].headers, "version"),
        gw_codex::identity::CODEX_CLIENT_VERSION
    );
    assert_eq!(
        header(&requests[1].headers, "accept-encoding"),
        "zstd,gzip"
    );
    assert_eq!(
        header(&requests[1].headers, "user-agent"),
        golden_user_agent(),
        "0.178.0 稳态 codex/models UA 应带 (originator; version) 后缀"
    );
}

#[tokio::test]
async fn analytics_enabled_emits_thread_initialized_and_turn_events() {
    let logical = logical_request();
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, ws_frames) = spawn_ws_server(3, Arc::clone(&ws_capture), false).await;
    let http_capture = Arc::new(Mutex::new(Vec::new()));
    let (http_addr, http_task) = spawn_http_server(Arc::clone(&http_capture), false, 5).await;
    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{http_addr}/backend-api/"),
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        analytics_enabled: true,
        ..CodexConfig::default()
    });
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "thread-s3".to_owned(),
        cache_key: "cache-s3".to_owned(),
    };
    let request =
        NativeRequest::from_responses_body(logical.to_string(), golden_headers()).unwrap();
    let mut stream = provider.chat_native(request, &ctx).await.unwrap();
    while let Some(item) = stream.next().await {
        item.unwrap();
    }

    let next_request = next_tool_followup_request(&logical);
    let mut next_stream = provider.chat_native(next_request, &ctx).await.unwrap();
    while let Some(item) = next_stream.next().await {
        item.unwrap();
    }

    tokio::time::timeout(std::time::Duration::from_secs(2), http_task)
        .await
        .unwrap()
        .unwrap();
    let frames = ws_frames.lock().unwrap();
    assert_eq!(frames.len(), 3);
    for frame in frames.iter() {
        if let Some(meta_str) = frame
            .pointer("/client_metadata/x-codex-turn-metadata")
            .and_then(Value::as_str)
        {
            let meta: Value = serde_json::from_str(meta_str).unwrap();
            assert_eq!(
                meta.get("analytics_enabled").and_then(Value::as_bool),
                Some(true),
                "显式开启 analytics_enabled 时出站帧必须声明 analytics_enabled=true: {meta_str}"
            );
        }
    }
    let requests = http_capture.lock().unwrap();
    let paths = requests
        .iter()
        .map(|request| request.path.as_str())
        .collect::<Vec<_>>();
    let models_path = format!(
        "/backend-api/codex/models?client_version={}",
        gw_codex::identity::CODEX_CLIENT_VERSION
    );
    assert_eq!(
        paths,
        [
            "/backend-api/wham/accounts/check",
            models_path.as_str(),
            "/backend-api/codex/analytics-events/events",
            "/backend-api/codex/analytics-events/events",
            "/backend-api/codex/analytics-events/events"
        ]
    );
    assert_eq!(requests[2].method, "POST");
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
async fn unauthorized_returns_token_invalid_without_internal_refresh() {
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, _ws_frames) = spawn_ws_server(0, Arc::clone(&ws_capture), true).await;
    let http_capture = Arc::new(Mutex::new(Vec::new()));
    let (http_addr, _http_task) = spawn_http_server(Arc::clone(&http_capture), true, 1).await;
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
    let err = match provider.chat_native(request, &ctx).await {
        Ok(_) => panic!("401 必须直接返回 TokenInvalid 交给 WorkerState 单锁刷新"),
        Err(err) => err,
    };
    assert_eq!(err.kind, UpstreamErrorKind::TokenInvalid);
    assert_eq!(err.status_code, Some(401));
    let requests = http_capture.lock().unwrap();
    assert!(
        !requests.iter().any(|req| req.path == "/oauth/token"),
        "chat_native 不得在 provider 内私自调 /oauth/token"
    );
    assert!(
        provider.poll_token_updates().is_empty(),
        "未刷新且版本未升级时不应产生 token 更新队列项"
    );
}

#[tokio::test]
async fn refresh_auth_rotates_tokens_and_preserves_identity_version() {
    let http_capture = Arc::new(Mutex::new(Vec::new()));
    let (http_addr, http_task) = spawn_http_server(Arc::clone(&http_capture), false, 1).await;
    let proxy_addr = spawn_proxy().await;
    let account = test_account(proxy_addr);
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{http_addr}/backend-api/"),
        auth_base_url: format!("http://{http_addr}"),
        companion_enabled: false,
        ..CodexConfig::default()
    });
    let refreshed = provider.refresh_auth(&account).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), http_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(refreshed.extra_str("refresh_token"), Some("new-refresh"));
    assert_eq!(refreshed.extra_str("id_token"), Some("new-id"));
    assert_eq!(
        refreshed.extra_str("codex_client_version"),
        Some(gw_codex::identity::CODEX_CLIENT_VERSION)
    );
    assert_eq!(
        refreshed.extra_str("codex_installation_id"),
        Some("0cc826ea-0d19-44bd-8a8f-6adbe61bfc80")
    );
    let requests = http_capture.lock().unwrap();
    let refresh = requests
        .iter()
        .find(|req| req.path == "/oauth/token")
        .expect("refresh_auth 应调用 /oauth/token");
    let body: Value = serde_json::from_slice(&refresh.body).unwrap();
    assert_eq!(body["client_id"], "app_EMoamEEZ73f0CkXaXp7hrann");
    assert_eq!(body["refresh_reason"], "proactive_expiry");
}

#[tokio::test]
async fn identity_upgrade_deduplicates_updates_and_preserves_newer_version() {
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, _ws_frames) = spawn_ws_server(3, Arc::clone(&ws_capture), false).await;
    let proxy_addr = spawn_proxy().await;
    let provider = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });

    // 账号 A：老版本 0.170.0，两次调用只应合并出 1 条去重 delta，且保留原 installation_id。
    let mut legacy = test_account(proxy_addr);
    legacy.account_id = "codex-legacy".to_owned();
    legacy.extra.insert(
        "codex_client_version".to_owned(),
        Value::String("0.170.0".to_owned()),
    );
    let legacy = Arc::new(legacy);
    let ctx_legacy = CallCtx {
        account: Arc::clone(&legacy),
        session_id: "thread-legacy".to_owned(),
        cache_key: "cache-legacy".to_owned(),
    };
    let logical = logical_request();
    let req1 = NativeRequest::from_responses_body(logical.to_string(), golden_headers()).unwrap();
    let mut s1 = provider.chat_native(req1, &ctx_legacy).await.unwrap();
    while let Some(item) = s1.next().await {
        item.unwrap();
    }
    let req2 = next_tool_followup_request(&logical);
    let mut s2 = provider.chat_native(req2, &ctx_legacy).await.unwrap();
    while let Some(item) = s2.next().await {
        item.unwrap();
    }
    let updates = provider.poll_token_updates();
    assert_eq!(updates.len(), 1, "同一账号多次请求必须按 account_id 去重合并");
    assert_eq!(updates[0].0, "codex-legacy");
    assert_eq!(
        updates[0]
            .1
            .get("codex_client_version")
            .and_then(Value::as_str),
        Some(gw_codex::identity::CODEX_CLIENT_VERSION)
    );
    assert!(
        !updates[0].1.contains_key("access_token"),
        "增量 delta 不得携带 token 覆盖最新刷新结果"
    );

    // 账号 B：更新版本 0.180.0，绝不降级也不产生落库 delta。
    let ws_capture2 = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr2, _ws_frames2) = spawn_ws_server(2, Arc::clone(&ws_capture2), false).await;
    let provider2 = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr2}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });
    let mut newer = test_account(proxy_addr);
    newer.account_id = "codex-newer".to_owned();
    newer.extra.insert(
        "codex_client_version".to_owned(),
        Value::String("0.180.0".to_owned()),
    );
    let newer = Arc::new(newer);
    let ctx_newer = CallCtx {
        account: Arc::clone(&newer),
        session_id: "thread-newer".to_owned(),
        cache_key: "cache-newer".to_owned(),
    };
    let req_newer =
        NativeRequest::from_responses_body(logical.to_string(), golden_headers()).unwrap();
    let mut s_newer = provider2.chat_native(req_newer, &ctx_newer).await.unwrap();
    while let Some(item) = s_newer.next().await {
        item.unwrap();
    }
    assert!(
        provider2.poll_token_updates().is_empty(),
        "高于 0.177.3 的 codex_client_version 不得被降级或回写"
    );
}

#[tokio::test]
async fn quota_is_passive_and_wire_split_disables_chat_completions() {
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, _ws_frames) = spawn_ws_server_with_options(
        2,
        Arc::clone(&ws_capture),
        false,
        vec![
            ("x-codex-primary-used-percent".to_owned(), "25".to_owned()),
            (
                "x-codex-primary-window-minutes".to_owned(),
                "300".to_owned(),
            ),
        ],
        None,
    )
    .await;
    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });

    assert!(!provider.quota_is_local());
    assert!(provider.quota_is_passive());
    assert!(provider.openai_wire());
    assert!(!provider.chat_completions_wire());
    assert!(provider.responses_wire());
    assert!(provider.passive_account_quota(&account).await.is_none());

    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "thread-passive".to_owned(),
        cache_key: "cache-passive".to_owned(),
    };
    let request =
        NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
            .unwrap();
    let mut stream = provider.chat_native(request, &ctx).await.unwrap();
    while let Some(item) = stream.next().await {
        item.unwrap();
    }

    let snap = provider
        .passive_account_quota(&account)
        .await
        .expect("流响应头应被动刷新配额快照");
    assert_eq!(snap.quota.percent_used, 25.0);
    assert_eq!(snap.quota.windows.len(), 1);
    assert_eq!(snap.quota.windows[0].label, "5h");
}

#[tokio::test]
async fn take_native_diagnostics_captures_safety_buffering_and_zero_reasoning_collapse() {
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let custom_completed = serde_json::json!({
        "type": "response.completed",
        "response": {
            "id": "resp_diag_002",
            "model": "gpt-6.2-sol",
            "service_tier": "default",
            "safety_buffering": true,
            "reasoning": {"effort": "high"},
            "output": [],
            "usage": {
                "input_tokens": 20,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 220,
                "output_tokens_details": {"reasoning_tokens": 0}
            }
        }
    });
    let (ws_addr, _ws_frames) = spawn_ws_server_with_options(
        2,
        Arc::clone(&ws_capture),
        false,
        vec![(
            "x-codex-safety-buffering-enabled".to_owned(),
            "true".to_owned(),
        )],
        Some(custom_completed),
    )
    .await;
    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "thread-diag".to_owned(),
        cache_key: "cache-diag".to_owned(),
    };
    let mut body = logical_request();
    body["reasoning"] = serde_json::json!({"effort": "high", "context": "all_turns"});
    let request =
        NativeRequest::from_responses_body(body.to_string(), golden_headers()).unwrap();
    let mut stream = provider.chat_native(request.clone(), &ctx).await.unwrap();
    while let Some(item) = stream.next().await {
        item.unwrap();
    }

    let diag = provider
        .take_native_diagnostics(&request, &account)
        .expect("流结束后应产出结构化 NativeDiagnostics");
    assert_eq!(diag.reasoning_output_tokens, Some(0));
    assert_eq!(diag.safety_buffering, Some(true));
    assert_eq!(diag.service_tier.as_deref(), Some("default"));
    assert_eq!(diag.effort_req.as_deref(), Some("high"));
    assert_eq!(diag.effort_resp.as_deref(), Some("high"));
    assert!(diag.is_zero_reasoning_collapse);
    assert!(
        provider.take_native_diagnostics(&request, &account).is_none(),
        "take_native_diagnostics 应为单次消费"
    );
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn nul_affinity_scope_never_leaks_to_wire_headers_and_isolates_clients() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let seen_handshakes = Arc::new(Mutex::new(Vec::<Vec<(String, String)>>::new()));
    let seen_clone = Arc::clone(&seen_handshakes);
    tokio::spawn(async move {
        // Expect 2 completely isolated WS connections (one per customer scope).
        for conn_idx in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let capture = Arc::clone(&seen_clone);
            let mut socket = tokio_tungstenite::accept_hdr_async_with_config(
                stream,
                move |req: &WsRequest, mut resp: WsResponse| {
                    let hdrs = req
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
                        .collect::<Vec<_>>();
                    capture.lock().unwrap().push(hdrs);
                    resp.headers_mut().insert(
                        "x-codex-turn-state",
                        format!("secret-ticket-{conn_idx}").parse().unwrap(),
                    );
                    Ok(resp)
                },
                Some(websocket_config()),
            )
            .await
            .unwrap();
            for index in 1..=2 {
                let _ = socket.next().await;
                let completed = serde_json::json!({
                    "type": "response.completed",
                    "response": {
                        "id": format!("resp_iso_{conn_idx}_{index}"),
                        "output": [],
                        "usage": {
                            "input_tokens": 10,
                            "output_tokens": 5
                        }
                    }
                });
                socket
                    .send(Message::Text(completed.to_string().into()))
                    .await
                    .unwrap();
            }
        }
    });

    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });

    // Generic SDK request without explicit thread-id/session-id + NUL-joined internal affinity key.
    let generic_body = serde_json::json!({
        "model": "gpt-6.2-sol",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}],
        "stream": true
    });
    let req_alice = NativeRequest::from_responses_body(generic_body.to_string(), Vec::new())
        .unwrap()
        .with_session_scope("sk-alice\0G0");
    let ctx_alice = CallCtx {
        account: Arc::clone(&account),
        session_id: "G0\0sdk-shared-conv".to_owned(),
        cache_key: "cache-1".to_owned(),
    };
    let mut s1 = provider.chat_native(req_alice.clone(), &ctx_alice).await.unwrap();
    let mut hdrs_alice = Vec::new();
    while let Some(item) = s1.next().await {
        if let NativeItem::ResponseHeaders(h) = item.unwrap() {
            hdrs_alice = h;
        }
    }
    // P1 #5: x-codex-turn-state must be stripped from NativeItem::ResponseHeaders at provider boundary.
    assert!(
        !hdrs_alice
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-codex-turn-state")),
        "provider 边界必须剥离 x-codex-turn-state 响应头"
    );
    // P2 #19: missing reasoning_tokens must yield None and NOT trigger zero_reasoning_collapse.
    let diag_alice = provider
        .take_native_diagnostics(&req_alice, &account)
        .unwrap();
    assert_eq!(diag_alice.reasoning_output_tokens, None);
    assert!(!diag_alice.is_zero_reasoning_collapse);

    // Second customer in the same group with the same logical session key must get a SEPARATE WS connection.
    let req_bob = NativeRequest::from_responses_body(generic_body.to_string(), Vec::new())
        .unwrap()
        .with_session_scope("sk-bob\0G0");
    let ctx_bob = CallCtx {
        account: Arc::clone(&account),
        session_id: "G0\0sdk-shared-conv".to_owned(),
        cache_key: "cache-1".to_owned(),
    };
    let mut s2 = provider.chat_native(req_bob, &ctx_bob).await.unwrap();
    while let Some(item) = s2.next().await {
        item.unwrap();
    }

    let handshakes = seen_handshakes.lock().unwrap();
    assert_eq!(handshakes.len(), 2, "两个不同客户作用域必须使用独立 WS 连接");
    let alice_tid = header(&handshakes[0], "thread-id");
    let bob_tid = header(&handshakes[1], "thread-id");
    assert!(!alice_tid.contains('\0') && !alice_tid.contains("G0"));
    assert!(!bob_tid.contains('\0') && !bob_tid.contains("G0"));
    assert_ne!(alice_tid, bob_tid, "不同客户的派生 wire thread-id 必须严格隔离");
}

#[tokio::test]
async fn proxy_change_atomically_replaces_ws_manager_and_uses_new_proxy() {
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, _ws_frames) = spawn_ws_server_multi(2, 2, Arc::clone(&ws_capture)).await;
    let (proxy1, hits1) = spawn_counting_proxy().await;
    let (proxy2, hits2) = spawn_counting_proxy().await;
    let provider = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });

    let account1 = Arc::new(test_account(proxy1));
    let ctx1 = CallCtx {
        account: Arc::clone(&account1),
        session_id: "thread-proxy-swap".to_owned(),
        cache_key: "cache-proxy-swap".to_owned(),
    };
    let req1 =
        NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
            .unwrap();
    let mut s1 = provider.chat_native(req1, &ctx1).await.unwrap();
    while let Some(item) = s1.next().await {
        item.unwrap();
    }
    assert_eq!(hits1.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(hits2.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Same account_id + same thread-id, updated proxy -> must atomically replace WS manager and dial proxy2.
    let account2 = Arc::new(test_account(proxy2));
    let ctx2 = CallCtx {
        account: Arc::clone(&account2),
        session_id: "thread-proxy-swap".to_owned(),
        cache_key: "cache-proxy-swap".to_owned(),
    };
    let req2 =
        NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
            .unwrap();
    let mut s2 = provider.chat_native(req2, &ctx2).await.unwrap();
    while let Some(item) = s2.next().await {
        item.unwrap();
    }
    assert_eq!(hits1.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(hits2.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn slash_thread_ids_team_a_and_team_b_stay_isolated_and_wire_safe() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let seen_handshakes = Arc::new(Mutex::new(Vec::<Vec<(String, String)>>::new()));
    let seen_clone = Arc::clone(&seen_handshakes);
    tokio::spawn(async move {
        for conn_idx in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let capture = Arc::clone(&seen_clone);
            let mut socket = tokio_tungstenite::accept_hdr_async_with_config(
                stream,
                move |req: &WsRequest, resp: WsResponse| {
                    let hdrs = req
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
                        .collect::<Vec<_>>();
                    capture.lock().unwrap().push(hdrs);
                    Ok(resp)
                },
                Some(websocket_config()),
            )
            .await
            .unwrap();
            for index in 1..=2 {
                let _ = socket.next().await;
                let completed = serde_json::json!({
                    "type": "response.completed",
                    "response": {
                        "id": format!("resp_slash_{conn_idx}_{index}"),
                        "output": [],
                        "usage": {"input_tokens": 10, "output_tokens": 5}
                    }
                });
                socket
                    .send(Message::Text(completed.to_string().into()))
                    .await
                    .unwrap();
            }
        }
    });

    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });
    let generic_body = serde_json::json!({
        "model": "gpt-6.2-sol",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
        "stream": true
    });
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "shared-session".to_owned(),
        cache_key: "shared-cache".to_owned(),
    };

    let req_a = NativeRequest::from_responses_body(
        generic_body.to_string(),
        vec![("thread-id".to_owned(), "team/a".to_owned())],
    )
    .unwrap()
    .with_session_scope("ck_abc\0G0");
    let mut s_a = provider.chat_native(req_a, &ctx).await.unwrap();
    while let Some(item) = s_a.next().await {
        item.unwrap();
    }

    let req_b = NativeRequest::from_responses_body(
        generic_body.to_string(),
        vec![("thread-id".to_owned(), "team/b".to_owned())],
    )
    .unwrap()
    .with_session_scope("ck_abc\0G0");
    let mut s_b = provider.chat_native(req_b, &ctx).await.unwrap();
    while let Some(item) = s_b.next().await {
        item.unwrap();
    }

    let handshakes = seen_handshakes.lock().unwrap();
    assert_eq!(handshakes.len(), 2, "team/a 与 team/b 必须保持独立 WS 会话");
    let wire_a = header(&handshakes[0], "thread-id");
    let wire_b = header(&handshakes[1], "thread-id");
    assert!(!wire_a.contains('/') && !wire_b.contains('/'));
    assert_ne!(wire_a, wire_b, "team/a 与 team/b 派生的 wire thread-id 必须不同");
}

#[tokio::test]
async fn sync_accounts_rejects_stale_proxy_snapshot_and_retires_removed_accounts() {
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, _ws_frames) = spawn_ws_server_multi(1, 2, Arc::clone(&ws_capture)).await;
    let (proxy1, hits1) = spawn_counting_proxy().await;
    let (proxy2, hits2) = spawn_counting_proxy().await;
    let provider = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });

    let stale_account = Arc::new(test_account(proxy1));
    let fresh_account = Arc::new(test_account(proxy2));
    // 权威 DB 同步先将账号更新为 proxy2。
    provider.sync_accounts(&[Arc::clone(&fresh_account)]);

    // 迟到的旧快照（proxy1）必须被拒绝且绝不能覆盖 proxy2 或拨号 proxy1。
    let req_stale =
        NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
            .unwrap();
    let ctx_stale = CallCtx {
        account: Arc::clone(&stale_account),
        session_id: "thread-rev".to_owned(),
        cache_key: "cache-rev".to_owned(),
    };
    let err = match provider.chat_native(req_stale, &ctx_stale).await {
        Ok(_) => panic!("过期代理快照必须被拒绝"),
        Err(err) => err,
    };
    assert!(err.fresh_conn_retry);
    assert_eq!(err.delivery, gw_core::error::RequestDelivery::NotSubmitted);
    assert_eq!(hits1.load(std::sync::atomic::Ordering::SeqCst), 0);

    // 新快照（proxy2）正常走 proxy2。
    let req_fresh =
        NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
            .unwrap();
    let ctx_fresh = CallCtx {
        account: Arc::clone(&fresh_account),
        session_id: "thread-rev".to_owned(),
        cache_key: "cache-rev".to_owned(),
    };
    let mut stream = provider.chat_native(req_fresh, &ctx_fresh).await.unwrap();
    while let Some(item) = stream.next().await {
        item.unwrap();
    }
    assert_eq!(hits2.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(provider.session_resource_counts_for_test().0, 1);

    // 账号被移除后 sync_accounts 立即回收其 WS 会话与传输状态，并植入退役墓碑阻止旧快照复活。
    provider.sync_accounts(&[]);
    assert_eq!(provider.session_resource_counts_for_test().0, 0);

    // 迟到请求或刷新绝不得复活已退役账号的代理槽位或拨号代理。
    let req_retired =
        NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
            .unwrap();
    let retired_err = match provider.chat_native(req_retired, &ctx_fresh).await {
        Ok(_) => panic!("已退役账号必须被拒绝且不得复活"),
        Err(err) => err,
    };
    assert_eq!(
        retired_err.delivery,
        gw_core::error::RequestDelivery::NotSubmitted
    );
    assert!(provider.refresh_auth(&fresh_account).await.is_err());
    assert_eq!(hits2.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(provider.session_resource_counts_for_test().0, 0);
}

#[tokio::test]
async fn unchanged_sync_accounts_preserves_live_ws_manager_and_connection() {
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, ws_frames) = spawn_ws_server(3, Arc::clone(&ws_capture), false).await;
    let (proxy_addr, proxy_hits) = spawn_counting_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });

    provider.sync_accounts(&[Arc::clone(&account)]);
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "thread-stable-sync".to_owned(),
        cache_key: "cache-stable-sync".to_owned(),
    };
    let logical = logical_request();
    let req1 = NativeRequest::from_responses_body(logical.to_string(), golden_headers()).unwrap();
    let mut s1 = provider.chat_native(req1, &ctx).await.unwrap();
    while let Some(item) = s1.next().await {
        item.unwrap();
    }
    assert_eq!(proxy_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // 模拟两次无代理变化的 30s DB 同步：绝不得推进该号 revision 或驱逐活跃 WS manager。
    provider.sync_accounts(&[Arc::clone(&account)]);
    provider.sync_accounts(&[Arc::clone(&account)]);

    let req2 = next_tool_followup_request(&logical);
    let mut s2 = provider.chat_native(req2, &ctx).await.unwrap();
    while let Some(item) = s2.next().await {
        item.unwrap();
    }
    assert_eq!(
        proxy_hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "无变化同步后必须复用同一条活跃 WS 连接（不重拨代理）"
    );
    assert_eq!(ws_frames.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn reused_ws_turn_does_not_republish_stale_handshake_quota() {
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, _ws_frames) = spawn_ws_server_with_options(
        3,
        Arc::clone(&ws_capture),
        false,
        vec![
            ("x-codex-primary-used-percent".to_owned(), "15".to_owned()),
            ("x-codex-primary-window-minutes".to_owned(), "300".to_owned()),
        ],
        None,
    )
    .await;
    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "thread-quota-ts".to_owned(),
        cache_key: "cache-quota-ts".to_owned(),
    };
    let logical = logical_request();
    let req1 = NativeRequest::from_responses_body(logical.to_string(), golden_headers()).unwrap();
    let mut s1 = provider.chat_native(req1, &ctx).await.unwrap();
    while let Some(item) = s1.next().await {
        item.unwrap();
    }
    let snap1 = provider
        .passive_account_quota(&account)
        .await
        .expect("首轮新建 WS 握手头应写入初始配额快照");
    assert_eq!(snap1.quota.percent_used, 15.0);

    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let req2 = next_tool_followup_request(&logical);
    let mut s2 = provider.chat_native(req2, &ctx).await.unwrap();
    while let Some(item) = s2.next().await {
        item.unwrap();
    }
    let snap2 = provider.passive_account_quota(&account).await.unwrap();
    assert_eq!(
        snap2.observed_at, snap1.observed_at,
        "复用 WS 连接的后续轮次不得把旧握手头重新打上新时间戳"
    );
}

#[tokio::test]
async fn early_stream_drop_flushes_user_risk_diagnostics() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket =
            tokio_tungstenite::accept_async_with_config(stream, Some(websocket_config()))
                .await
                .unwrap();
        // Frame 1: prewarm
        let _ = socket.next().await;
        let prewarm_done = serde_json::json!({
            "type": "response.completed",
            "response": {
                "id": "resp_drop_prewarm",
                "output": [],
                "usage": {
                    "input_tokens": 5,
                    "input_tokens_details": {"cached_tokens": 0},
                    "output_tokens": 0,
                    "output_tokens_details": {"reasoning_tokens": 0}
                }
            }
        });
        socket
            .send(Message::Text(prewarm_done.to_string().into()))
            .await
            .unwrap();
        // Frame 2: formal turn — emit safety_buffering user_risk metadata, then hold open without completing.
        let _ = socket.next().await;
        let risk_event = serde_json::json!({
            "type": "response.metadata",
            "safety_buffering": {
                "use_cases": ["cyber"],
                "reasons": ["user_risk"],
                "retry_model": null
            }
        });
        socket
            .send(Message::Text(risk_event.to_string().into()))
            .await
            .unwrap();
        // Wait until client drops the stream.
        let _ = socket.next().await;
    });

    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "thread-early-drop".to_owned(),
        cache_key: "cache-early-drop".to_owned(),
    };
    let request =
        NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
            .unwrap();
    let mut stream = provider.chat_native(request.clone(), &ctx).await.unwrap();
    // 消费 ResponseHeaders 与首帧 response.metadata，然后提前丢弃流（模拟客户端断连）。
    assert!(matches!(
        stream.next().await.unwrap().unwrap(),
        NativeItem::ResponseHeaders(_)
    ));
    assert!(matches!(
        stream.next().await.unwrap().unwrap(),
        NativeItem::Frame(_)
    ));
    drop(stream);

    let diag = provider
        .take_native_diagnostics(&request, &account)
        .expect("流提前 Drop 也必须把诊断结果写入 diagnostics 供 worker 收集");
    assert!(diag.is_user_risk);
    assert_eq!(diag.sb_engaged, 1);
    assert_eq!(diag.sb_reasons.as_deref(), Some("user_risk"));
    assert!(provider.take_native_diagnostics(&request, &account).is_none());
}

fn next_tool_followup_request(logical: &Value) -> NativeRequest {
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
    NativeRequest::from_responses_body(next.to_string(), golden_headers()).unwrap()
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
        originator: gw_codex::identity::DEFAULT_CODEX_ORIGINATOR.to_owned(),
        client_version: gw_codex::identity::CODEX_CLIENT_VERSION.to_owned(),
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

fn golden_user_agent() -> String {
    let ver = gw_codex::identity::CODEX_CLIENT_VERSION;
    format!("codex-tui/{ver} (Debian 13.0.0; x86_64) xterm-256color (codex-tui; {ver})")
}

#[tokio::test]
async fn list_models_includes_gpt_6_3_astra() {
    let provider = CodexProvider::new(CodexConfig::default());
    let models = provider.list_models().await.unwrap();
    let astra = models
        .iter()
        .find(|m| m.id == "gpt-6.3-astra")
        .expect("gpt-6.3-astra missing");
    assert_eq!(astra.display_name.as_deref(), Some("GPT-6.3-Astra"));
    assert_eq!(astra.context_length, Some(272_000));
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
    spawn_ws_server_with_options(expected, capture, reject_first, Vec::new(), None).await
}

#[allow(clippy::result_large_err)]
async fn spawn_ws_server_with_options(
    expected: usize,
    capture: Arc<Mutex<Vec<Value>>>,
    reject_first: bool,
    extra_handshake_headers: Vec<(String, String)>,
    override_completed: Option<Value>,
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
            if expected == 0 {
                return;
            }
        }
        let (stream, _) = listener.accept().await.unwrap();
        let headers_for_cb = extra_handshake_headers.clone();
        let mut socket = tokio_tungstenite::accept_hdr_async_with_config(
            stream,
            move |_req: &WsRequest, mut resp: WsResponse| {
                for (name, value) in &headers_for_cb {
                    if let (Ok(hname), Ok(hval)) = (
                        name.parse::<tokio_tungstenite::tungstenite::http::header::HeaderName>(),
                        value.parse::<tokio_tungstenite::tungstenite::http::header::HeaderValue>(),
                    ) {
                        resp.headers_mut().insert(hname, hval);
                    }
                }
                Ok(resp)
            },
            Some(websocket_config()),
        )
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
            let completed = if index == 2 {
                if let Some(custom) = &override_completed {
                    custom.clone()
                } else {
                    serde_json::json!({
                        "type": "response.completed",
                        "response": {
                            "id": format!("resp_golden_{index:03}"),
                            "output": [
                                {"type": "function_call", "id": "fc", "call_id": "call_golden_1", "name": "exec", "arguments": "{}"}
                            ],
                            "usage": {
                                "input_tokens": 10,
                                "input_tokens_details": {"cached_tokens": 4},
                                "output_tokens": 3,
                                "output_tokens_details": {"reasoning_tokens": 2}
                            }
                        }
                    })
                }
            } else {
                serde_json::json!({
                    "type": "response.completed",
                    "response": {
                        "id": format!("resp_golden_{index:03}"),
                        "output": [],
                        "usage": {
                            "input_tokens": 10,
                            "input_tokens_details": {"cached_tokens": 4},
                            "output_tokens": 3,
                            "output_tokens_details": {"reasoning_tokens": 2}
                        }
                    }
                })
            };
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
            } else if path.contains("/wham/accounts/check") {
                (
                    200,
                    "application/json",
                    r#"{"accounts":{"acct-golden-0000":{"account":{"account_id":"acct-golden-0000","is_deactivated":false}}},"account_ordering":["acct-golden-0000"]}"#
                        .to_owned(),
                )
            } else if path.contains("/codex/models") {
                (
                    200,
                    "application/json",
                    r#"{"models":[{"slug":"gpt-5.4","minimal_client_version":"0.178.0"}]}"#
                        .to_owned(),
                )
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
    let (addr, _) = spawn_counting_proxy().await;
    addr
}

async fn spawn_counting_proxy() -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else {
                break;
            };
            hits_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
    (addr, hits)
}

async fn spawn_ws_server_multi(
    connections: usize,
    frames_per_conn: usize,
    capture: Arc<Mutex<Vec<Value>>>,
) -> (std::net::SocketAddr, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task_capture = Arc::clone(&capture);
    tokio::spawn(async move {
        for conn_idx in 0..connections {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket =
                tokio_tungstenite::accept_async_with_config(stream, Some(websocket_config()))
                    .await
                    .unwrap();
            for index in 1..=frames_per_conn {
                let text = match socket.next().await {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(other)) => panic!("WS 非文本消息：{other:?}"),
                    Some(Err(error)) => panic!("WS 读取错误：{error}"),
                    None => panic!("WS 提前结束"),
                };
                let value: Value = serde_json::from_str(&text).unwrap();
                task_capture.lock().unwrap().push(value);
                let completed = serde_json::json!({
                    "type": "response.completed",
                    "response": {
                        "id": format!("resp_multi_{conn_idx}_{index}"),
                        "output": [],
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
        }
    });
    (addr, capture)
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
    opt_header(headers, name).unwrap_or_else(|| panic!("缺少请求头 {name}"))
}

fn opt_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[tokio::test]
async fn max_ws_per_account_evicts_lru_idle_and_rejects_when_all_in_flight() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let ws_conns = Arc::new(AtomicUsize::new(0));
    let gate_armed = Arc::new(AtomicBool::new(false));
    let release_gate = Arc::new(Notify::new());

    let ws_conns_srv = Arc::clone(&ws_conns);
    let gate_armed_srv = Arc::clone(&gate_armed);
    let release_gate_srv = Arc::clone(&release_gate);
    tokio::spawn(async move {
        let mut conn_seq = 0usize;
        while let Ok((stream, _)) = listener.accept().await {
            let conn_id = conn_seq;
            conn_seq += 1;
            ws_conns_srv.fetch_add(1, Ordering::SeqCst);
            let gate_armed = Arc::clone(&gate_armed_srv);
            let release_gate = Arc::clone(&release_gate_srv);
            tokio::spawn(async move {
                let Ok(mut socket) =
                    tokio_tungstenite::accept_async_with_config(stream, Some(websocket_config()))
                        .await
                else {
                    return;
                };
                let mut frame_idx = 0usize;
                while let Some(Ok(msg)) = socket.next().await {
                    let Message::Text(text) = msg else {
                        continue;
                    };
                    frame_idx += 1;
                    let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    let is_prewarm = body.get("generate").and_then(Value::as_bool) == Some(false);
                    if !is_prewarm {
                        let delta = serde_json::json!({
                            "type": "response.output_text.delta",
                            "delta": "hi"
                        });
                        if socket
                            .send(Message::Text(delta.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        if gate_armed.load(Ordering::SeqCst) {
                            release_gate.notified().await;
                        }
                    }
                    let completed = serde_json::json!({
                        "type": "response.completed",
                        "response": {
                            "id": format!("resp_cap_{conn_id}_{frame_idx}"),
                            "output": [],
                            "usage": {
                                "input_tokens": 10,
                                "input_tokens_details": {"cached_tokens": 0},
                                "output_tokens": 2,
                                "output_tokens_details": {"reasoning_tokens": 0}
                            }
                        }
                    });
                    if socket
                        .send(Message::Text(completed.to_string().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
    });

    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: "http://127.0.0.1:9/backend-api/".to_owned(),
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    })
    .with_max_ws_per_account(2);

    let make_req = |thread_uuid: &str| {
        let mut body = logical_request();
        body["prompt_cache_key"] = Value::String(thread_uuid.to_owned());
        let mut headers = golden_headers();
        headers.retain(|(k, _)| {
            !k.eq_ignore_ascii_case("session_id")
                && !k.eq_ignore_ascii_case("session-id")
                && !k.eq_ignore_ascii_case("thread-id")
        });
        headers.push(("thread-id".to_owned(), thread_uuid.to_owned()));
        let req = NativeRequest::from_responses_body(body.to_string(), headers).unwrap();
        let ctx = CallCtx {
            account: Arc::clone(&account),
            session_id: thread_uuid.to_owned(),
            cache_key: thread_uuid.to_owned(),
        };
        (req, ctx)
    };

    let t1 = "019a0000-0000-7000-8000-000000000001";
    let t2 = "019a0000-0000-7000-8000-000000000002";
    let t3 = "019a0000-0000-7000-8000-000000000003";
    let t4 = "019a0000-0000-7000-8000-000000000004";
    let t5 = "019a0000-0000-7000-8000-000000000005";

    // Part A: 空闲会话超上限时按 LRU 驱逐最久未用的空闲会话
    for tid in [t1, t2] {
        let (req, ctx) = make_req(tid);
        let mut stream = provider.chat_native(req, &ctx).await.unwrap();
        while let Some(item) = stream.next().await {
            item.unwrap();
        }
    }
    assert_eq!(ws_conns.load(Ordering::SeqCst), 2);
    assert_eq!(provider.session_resource_counts_for_test().0, 2);

    // 再次访问 t1，使 t2 成为最久未用（LRU）
    {
        let (req, ctx) = make_req(t1);
        let mut stream = provider.chat_native(req, &ctx).await.unwrap();
        while let Some(item) = stream.next().await {
            item.unwrap();
        }
    }
    assert_eq!(ws_conns.load(Ordering::SeqCst), 2, "t1 应复用既有 WS 连接");

    // 发起 t3：必须驱逐空闲 LRU（t2）而非 t1，并保持每号会话数 <= 2
    {
        let (req, ctx) = make_req(t3);
        let mut stream = provider.chat_native(req, &ctx).await.unwrap();
        while let Some(item) = stream.next().await {
            item.unwrap();
        }
    }
    assert_eq!(ws_conns.load(Ordering::SeqCst), 3);
    assert_eq!(provider.session_resource_counts_for_test().0, 2);

    // 再次访问 t1：应仍命中缓存（不新建 WS 连接），证明被驱逐的是 t2
    {
        let (req, ctx) = make_req(t1);
        let mut stream = provider.chat_native(req, &ctx).await.unwrap();
        while let Some(item) = stream.next().await {
            item.unwrap();
        }
    }
    assert_eq!(ws_conns.load(Ordering::SeqCst), 3, "t1 不应被驱逐");

    // Part B: 2 个活跃在途 WS 占满上限时，第 3 个新线程返回 local_capacity Overloaded(NotSubmitted)
    gate_armed.store(true, Ordering::SeqCst);
    let (req_a, ctx_a) = make_req(t4);
    let mut stream_a = provider.chat_native(req_a, &ctx_a).await.unwrap();
    let (req_b, ctx_b) = make_req(t5);
    let mut stream_b = provider.chat_native(req_b, &ctx_b).await.unwrap();

    let (req_c, ctx_c) = make_req(t2);
    let err = match provider.chat_native(req_c, &ctx_c).await {
        Ok(_) => panic!("2 个 WS 全在途时第 3 个线程必须被拒绝"),
        Err(err) => err,
    };
    assert_eq!(err.kind, UpstreamErrorKind::Overloaded);
    assert!(err.local_capacity, "单号 WS 上限溢出必须标记 local_capacity");
    assert_eq!(err.delivery, RequestDelivery::NotSubmitted);

    // 放行在途流并排空后，新线程恢复可用
    gate_armed.store(false, Ordering::SeqCst);
    release_gate.notify_waiters();
    while let Some(item) = stream_a.next().await {
        item.unwrap();
    }
    while let Some(item) = stream_b.next().await {
        item.unwrap();
    }

    // 热更新降上限为 1 后，新线程应驱逐剩余空闲并维持会话数 == 1
    provider
        .apply_hot_settings(&serde_json::json!({"codex_max_ws_per_account": 1}))
        .unwrap();
    let (req_after, ctx_after) = make_req(t2);
    let mut stream_after = provider.chat_native(req_after, &ctx_after).await.unwrap();
    while let Some(item) = stream_after.next().await {
        item.unwrap();
    }
    assert_eq!(provider.session_resource_counts_for_test().0, 1);
}

#[tokio::test]
async fn proxy_region_aware_timezone_and_watermark_home_dir_upgrade() {
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, _ws_frames) = spawn_ws_server_multi(2, 2, Arc::clone(&ws_capture)).await;
    let proxy_addr = spawn_proxy().await;
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: "http://127.0.0.1:9/backend-api/".to_owned(),
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });

    // 账号 1：带日本代理线索、缺失 codex_timezone、且带旧水印 /Users/codex
    let mut acct1 = test_account(proxy_addr);
    acct1.account_id = "codex-jp-legacy".to_owned();
    acct1.extra.insert(
        "proxy".to_owned(),
        Value::String(format!("http://res_jp01:pass@{proxy_addr}")),
    );
    acct1.extra.remove("codex_timezone");
    acct1.extra.insert(
        "codex_home_dir".to_owned(),
        Value::String("/Users/codex".to_owned()),
    );
    let orig_install_id = acct1
        .extra
        .get("codex_installation_id")
        .and_then(Value::as_str)
        .unwrap()
        .to_owned();
    let acct1 = Arc::new(acct1);

    let ctx1 = CallCtx {
        account: Arc::clone(&acct1),
        session_id: "019a0000-0000-7000-8000-000000000101".to_owned(),
        cache_key: "cache-jp".to_owned(),
    };
    let req1 =
        NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
            .unwrap();
    let mut stream1 = provider.chat_native(req1, &ctx1).await.unwrap();
    while let Some(item) = stream1.next().await {
        item.unwrap();
    }

    let updates = provider.poll_token_updates();
    let (_, delta) = updates
        .iter()
        .find(|(aid, _)| aid == "codex-jp-legacy")
        .expect("应产出日本时区与去水印 home_dir 的增量落库");
    assert_eq!(
        delta.get("codex_timezone").and_then(Value::as_str),
        Some("Asia/Tokyo")
    );
    let new_home = delta
        .get("codex_home_dir")
        .and_then(Value::as_str)
        .expect("旧水印 /Users/codex 必须触发升级");
    assert!(
        !gw_codex::identity::is_watermark_home_dir(new_home),
        "升级后的 home_dir 不得为水印路径：{new_home}"
    );
    assert!(
        !delta.contains_key("codex_installation_id"),
        "既有 installation_id ({orig_install_id}) 不得被覆写"
    );

    // 账号 2：已有显式非水印 codex_timezone 与 codex_home_dir，即使代理带日本线索也绝不覆写
    let mut acct2 = test_account(proxy_addr);
    acct2.account_id = "codex-explicit-tz".to_owned();
    acct2.extra.insert(
        "proxy".to_owned(),
        Value::String(format!("http://res_jp02:pass@{proxy_addr}")),
    );
    acct2.extra.insert(
        "codex_timezone".to_owned(),
        Value::String("Europe/London".to_owned()),
    );
    acct2.extra.insert(
        "codex_home_dir".to_owned(),
        Value::String("/home/alice".to_owned()),
    );
    let acct2 = Arc::new(acct2);
    let ctx2 = CallCtx {
        account: Arc::clone(&acct2),
        session_id: "019a0000-0000-7000-8000-000000000102".to_owned(),
        cache_key: "cache-explicit".to_owned(),
    };
    let req2 =
        NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
            .unwrap();
    let mut stream2 = provider.chat_native(req2, &ctx2).await.unwrap();
    while let Some(item) = stream2.next().await {
        item.unwrap();
    }
    let updates2 = provider.poll_token_updates();
    if let Some((_, delta2)) = updates2.iter().find(|(aid, _)| aid == "codex-explicit-tz") {
        assert!(!delta2.contains_key("codex_timezone"));
        assert!(!delta2.contains_key("codex_home_dir"));
    }
}

#[tokio::test]
async fn unauthorized_401_triggers_unauthorized_recovery_and_exact_oauth_header_order() {
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let (ws_addr, _ws_frames) = spawn_ws_server(0, Arc::clone(&ws_capture), true).await;
    let http_capture = Arc::new(Mutex::new(Vec::new()));
    let (http_addr, http_task) = spawn_http_server(Arc::clone(&http_capture), false, 2).await;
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
        session_id: "thread-401-recovery".to_owned(),
        cache_key: "cache-401-recovery".to_owned(),
    };
    let req = NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
        .unwrap();
    let err = match provider.chat_native(req, &ctx).await {
        Ok(_) => panic!("401 必须返回 TokenInvalid"),
        Err(err) => err,
    };
    assert_eq!(err.kind, UpstreamErrorKind::TokenInvalid);
    assert_eq!(err.status_code, Some(401));

    // 第 1 次 refresh_auth 紧接 401 之后：必须发送 refresh_reason = "unauthorized_recovery"
    let _ = provider.refresh_auth(&account).await.unwrap();
    // 第 2 次 refresh_auth（无新 401）：恢复默认 refresh_reason = "proactive_expiry"
    let _ = provider.refresh_auth(&account).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), http_task)
        .await
        .unwrap()
        .unwrap();

    let reqs = http_capture.lock().unwrap();
    let oauth_reqs: Vec<&HttpRequest> = reqs
        .iter()
        .filter(|r| r.path == "/oauth/token")
        .collect();
    assert_eq!(oauth_reqs.len(), 2);
    let body1: Value = serde_json::from_slice(&oauth_reqs[0].body).unwrap();
    let body2: Value = serde_json::from_slice(&oauth_reqs[1].body).unwrap();
    assert_eq!(
        body1["refresh_reason"], "unauthorized_recovery",
        "401 后首次刷新必须上报 unauthorized_recovery"
    );
    assert_eq!(
        body2["refresh_reason"], "proactive_expiry",
        "401 标记消费后常规刷新必须回到 proactive_expiry"
    );
    let hdr_names: Vec<String> = oauth_reqs[0]
        .headers
        .iter()
        .map(|(k, _)| k.to_ascii_lowercase())
        .filter(|k| k != "host" && k != "content-length")
        .collect();
    assert_eq!(
        hdr_names,
        vec![
            "content-type",
            "originator",
            "user-agent",
            "accept",
            "accept-encoding",
        ],
        "/oauth/token 请求头顺序必须与官方 reqwest 客户端一致"
    );
}

#[tokio::test]
async fn cold_start_companion_gate_runs_before_ws_upgrade_and_injects_cookie_at_pos_6() {
    use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

    let timeline = Arc::new(Mutex::new(Vec::<String>::new()));
    let ws_header_names = Arc::new(Mutex::new(Vec::<String>::new()));
    let ws_cookie_val = Arc::new(Mutex::new(Option::<String>::None));

    // Mock HTTP 控制面：返回 Set-Cookie 并记录时间线
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let tl_http = Arc::clone(&timeline);
    let http_srv = tokio::spawn(async move {
        for i in 0..2 {
            let (mut sock, _) = http_listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("")
                .to_owned();
            tl_http.lock().unwrap().push(format!("GET {path}"));
            let resp = if i == 0 {
                let body = r#"{"accounts":{"acct-golden-0000":{"account":{"account_id":"acct-golden-0000","is_deactivated":false}}},"account_ordering":["acct-golden-0000"]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nSet-Cookie: __cf_bm=cold_cookie_01780; Path=/\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            } else {
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"models\":[]}".to_owned()
            };
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    // Mock 原始 WS 服务端：记录到达时间线与真实原始头顺序（含 cookie）
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let tl_ws = Arc::clone(&timeline);
    let names_ws = Arc::clone(&ws_header_names);
    let cookie_ws = Arc::clone(&ws_cookie_val);
    let ws_srv = tokio::spawn(async move {
        let (mut sock, _) = ws_listener.accept().await.unwrap();
        let mut raw = Vec::new();
        loop {
            let mut chunk = [0u8; 2048];
            let n = sock.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            raw.extend_from_slice(&chunk[..n]);
            if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8_lossy(&raw);
        let path = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("")
            .to_owned();
        tl_ws.lock().unwrap().push(format!("WS {path}"));
        let mut ws_key = String::new();
        let mut names = Vec::new();
        for ln in head.split("\r\n").skip(1) {
            if ln.is_empty() {
                break;
            }
            if let Some((k, v)) = ln.split_once(':') {
                let k_trim = k.trim().to_owned();
                let v_trim = v.trim().to_owned();
                if k_trim.eq_ignore_ascii_case("sec-websocket-key") {
                    ws_key = v_trim.clone();
                }
                if k_trim.eq_ignore_ascii_case("cookie") {
                    *cookie_ws.lock().unwrap() = Some(v_trim);
                }
                names.push(k_trim);
            }
        }
        *names_ws.lock().unwrap() = names;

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
        for resp_id in ["resp_pw_cold", "resp_formal_cold"] {
            let _ = ws.next().await.unwrap().unwrap();
            let done = serde_json::json!({
                "type": "response.completed",
                "response": {
                    "id": resp_id,
                    "output": [],
                    "usage": {"input_tokens": 5, "output_tokens": 2}
                }
            });
            ws.send(Message::Text(done.to_string().into())).await.unwrap();
        }
    });

    let proxy_addr = spawn_proxy().await;
    let mut acct = test_account(proxy_addr);
    acct.account_id = "codex-cold-gate-acct".to_owned();
    let account = Arc::new(acct);
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{http_addr}/backend-api/"),
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: true,
        ..CodexConfig::default()
    });
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "019a0000-0000-7000-8000-000000000201".to_owned(),
        cache_key: "cache-cold-gate".to_owned(),
    };
    let req = NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
        .unwrap();
    let mut stream = provider.chat_native(req, &ctx).await.unwrap();
    while let Some(item) = stream.next().await {
        item.unwrap();
    }
    http_srv.await.unwrap();
    ws_srv.await.unwrap();

    let models_path = format!(
        "GET /backend-api/codex/models?client_version={}",
        gw_codex::identity::CODEX_CLIENT_VERSION
    );
    assert_eq!(
        *timeline.lock().unwrap(),
        vec![
            "GET /backend-api/wham/accounts/check".to_owned(),
            models_path,
            "WS /backend-api/codex/responses".to_owned(),
        ],
        "冷启动必须严格先完成 accounts/check -> codex/models 再发起 WS Upgrade"
    );
    assert_eq!(
        ws_cookie_val.lock().unwrap().as_deref(),
        Some("__cf_bm=cold_cookie_01780"),
        "首个 WS Upgrade 必须已携带 accounts/check 下发的 Cookie"
    );
    let names = ws_header_names.lock().unwrap();
    assert_eq!(
        names.iter().position(|h| h == "cookie"),
        Some(5),
        "cookie 必须精确位于 WS Upgrade 第 6 位（Sec-WebSocket-Key 之后、chatgpt-account-id 之前）: {names:?}"
    );
    assert_eq!(names.iter().position(|h| h == "chatgpt-account-id"), Some(6));
}

#[tokio::test]
async fn protocol_guard_blocks_deactivated_account_and_outdated_model_before_ws_connect() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ws_hits_srv = Arc::clone(&ws_hits);

    let ws_srv = tokio::spawn(async move {
        while ws_listener.accept().await.is_ok() {
            ws_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });

    // 账号 1：accounts/check 返回 is_deactivated=true -> Checkpoint B 拦截，0 次 WS 建连
    // 账号 2：accounts/check 正常，codex/models 返回 gpt-6.3-astra minimal_client_version=0.199.0 -> Checkpoint B 拦截，0 次 WS 建连
    let http_srv = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut sock, _) = http_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            let is_acct1 = req.contains("chatgpt-account-id: acct-deact")
                || req.to_ascii_lowercase().contains("chatgpt-account-id: acct-deact");
            let body = if first.contains("/wham/accounts/check") {
                if is_acct1 {
                    r#"{"accounts":{"acct-deact":{"account":{"is_deactivated":true,"account_routing_override":null}}}}"#
                } else {
                    r#"{"accounts":{"acct-ok":{"account":{"is_deactivated":false,"account_routing_override":null}}}}"#
                }
            } else {
                r#"{"models":[{"slug":"gpt-6.3-astra","minimal_client_version":"0.199.0","use_responses_lite":true}]}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let proxy_addr = spawn_proxy().await;
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{http_addr}/backend-api/"),
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: true,
        ..CodexConfig::default()
    });

    let mut acct1 = test_account(proxy_addr);
    acct1.account_id = "guard-acct-1".to_owned();
    acct1
        .extra
        .insert("chatgpt_account_id".to_owned(), serde_json::json!("acct-deact"));
    let acct1 = Arc::new(acct1);
    let ctx1 = CallCtx {
        account: Arc::clone(&acct1),
        session_id: "019a0000-0000-7000-8000-000000000301".to_owned(),
        cache_key: "cache-guard-1".to_owned(),
    };
    let req1 = NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
        .unwrap();
    let err1 = provider
        .chat_native(req1, &ctx1)
        .await
        .err()
        .expect("is_deactivated 账号必须在 Checkpoint B 被 fail-closed 拦截");
    assert_eq!(err1.kind, UpstreamErrorKind::GuardBlocked);
    assert_eq!(err1.delivery, gw_core::error::RequestDelivery::NotSubmitted);
    assert!(err1.message.contains("scope=account"), "{}", err1.message);
    assert!(err1.message.contains("code=account_deactivated"), "{}", err1.message);

    // 账号 2 请求 gpt-6.3-astra（minimal_client_version=0.199.0 > 0.178.0）-> scope=model 拦截，0 WS 建连
    let mut acct2 = test_account(proxy_addr);
    acct2.account_id = "guard-acct-2".to_owned();
    acct2
        .extra
        .insert("chatgpt_account_id".to_owned(), serde_json::json!("acct-ok"));
    let acct2 = Arc::new(acct2);
    let ctx2 = CallCtx {
        account: Arc::clone(&acct2),
        session_id: "019a0000-0000-7000-8000-000000000302".to_owned(),
        cache_key: "cache-guard-2".to_owned(),
    };
    let mut body2 = logical_request();
    body2["model"] = serde_json::json!("gpt-6.3-astra");
    let req2 =
        NativeRequest::from_responses_body(body2.to_string(), golden_headers()).unwrap();
    let err2 = provider
        .chat_native(req2, &ctx2)
        .await
        .err()
        .expect("过旧 client_version 必须在 Checkpoint B 被模型级守卫 fail-closed 拦截");
    assert_eq!(err2.kind, UpstreamErrorKind::GuardBlocked);
    assert_eq!(err2.delivery, gw_core::error::RequestDelivery::NotSubmitted);
    assert!(err2.message.contains("scope=model"), "{}", err2.message);
    assert!(
        err2.message.contains("code=minimal_client_version_drift"),
        "{}",
        err2.message
    );

    assert_eq!(
        ws_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "守卫拦截前绝不得发起任何 WS 建连"
    );
    http_srv.await.unwrap();
    ws_srv.abort();
}

#[tokio::test]
async fn protocol_guard_trips_on_completed_empty_usage_and_supports_cas_reset() {
    let ws_capture = Arc::new(Mutex::new(Vec::new()));
    let broken_completed = serde_json::json!({
        "type": "response.completed",
        "response": {
            "id": "resp_bad_usage",
            "model": "gpt-6.2-sol",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "hello"}]
            }],
            "usage": {}
        }
    });
    let (ws_addr, _frames) = spawn_ws_server_with_options(
        2,
        Arc::clone(&ws_capture),
        false,
        Vec::new(),
        Some(broken_completed),
    )
    .await;
    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "019a0000-0000-7000-8000-000000000303".to_owned(),
        cache_key: "cache-usage-drift".to_owned(),
    };
    let req = NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
        .unwrap();
    let mut stream = provider.chat_native(req.clone(), &ctx).await.unwrap();
    let mut got_err = None;
    while let Some(item) = stream.next().await {
        if let Err(err) = item {
            got_err = Some(err);
            break;
        }
    }
    let err = got_err.expect("有正文输出却返回空 usage={} 必须触发 GuardBlocked");
    assert_eq!(err.kind, UpstreamErrorKind::GuardBlocked);
    assert_eq!(err.delivery, gw_core::error::RequestDelivery::Submitted);
    assert!(err.message.contains("code=usage_schema_drift"), "{}", err.message);

    let health = provider.feature_config_health().expect("应暴露守卫健康快照");
    assert_eq!(health["tripped"], serde_json::json!(true));
    let seq = health["seq"].as_u64().unwrap();

    // Checkpoint A：已锁存后，后续请求零网络直接被拦（NotSubmitted）
    let err_next = provider.chat_native(req, &ctx).await.err().unwrap();
    assert_eq!(err_next.kind, UpstreamErrorKind::GuardBlocked);
    assert_eq!(err_next.delivery, gw_core::error::RequestDelivery::NotSubmitted);

    // CAS reset：错误 seq 拒绝，精确 seq 放行
    assert_eq!(provider.reset_protocol_guard_if_seq(Some(seq + 1)), Err(seq));
    assert!(provider.protocol_guard().is_tripped());
    assert_eq!(provider.reset_protocol_guard_if_seq(Some(seq)), Ok(seq));
    assert!(!provider.protocol_guard().is_tripped());
}

#[tokio::test]
async fn accounts_check_backfills_plan_type_and_first_stream_populates_cached_account_quota() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message;

    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let http_srv = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = http_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let first = req.lines().next().unwrap_or("");
            let body = if first.contains("/wham/accounts/check") {
                r#"{"accounts":{"acct-golden-0000":{"account":{"is_deactivated":false,"plan_type":"plus","account_routing_override":null}}}}"#
            } else {
                r#"{"models":[{"slug":"gpt-6.3-astra","minimal_client_version":"0.178.0","use_responses_lite":true}]}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_srv = tokio::spawn(async move {
        let (stream, _) = ws_listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        // 1) codex-tui 先发 prewarm 帧 (generate: false)
        let first_frame = ws.next().await.unwrap().unwrap().into_text().unwrap();
        if first_frame.contains(r#""generate":false"#) {
            for ev in [
                serde_json::json!({"type":"response.created","response":{"id":"resp_pw","model":"gpt-6.3-astra","status":"in_progress"}}),
                serde_json::json!({"type":"response.completed","response":{"id":"resp_pw","model":"gpt-6.3-astra","status":"completed"}}),
            ] {
                ws.send(Message::Text(ev.to_string().into())).await.unwrap();
            }
            let _formal = ws.next().await.unwrap().unwrap();
        }
        // 2) 正式轮返回 codex.rate_limits (plan_type=null) 与 completed
        for ev in [
            serde_json::json!({"type":"response.created","response":{"id":"resp_q1","model":"gpt-6.3-astra","status":"in_progress"}}),
            serde_json::json!({
                "type":"codex.rate_limits",
                "plan_type": null,
                "rate_limits":{
                    "limit_id":"codex",
                    "primary":{"used_percent":14.0,"window_minutes":300,"resets_at":1797600000},
                    "secondary":{"used_percent":3.0,"window_minutes":10080,"resets_at":1797900000}
                }
            }),
            serde_json::json!({
                "type":"response.output_item.done",
                "output_index":0,
                "item":{"type":"message","id":"msg_q1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"ok"}]}
            }),
            serde_json::json!({
                "type":"response.completed",
                "response":{"id":"resp_q1","model":"gpt-6.3-astra","status":"completed","usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}}
            }),
        ] {
            ws.send(Message::Text(ev.to_string().into())).await.unwrap();
        }
    });

    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{http_addr}/backend-api/"),
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: true,
        ..CodexConfig::default()
    });
    provider.sync_accounts(std::slice::from_ref(&account));
    assert!(provider.cached_account_quota(&account.account_id).is_none());

    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "019a0000-0000-7000-8000-000000000304".to_owned(),
        cache_key: "cache-quota-live".to_owned(),
    };
    let req = NativeRequest::from_responses_body(logical_request().to_string(), golden_headers())
        .unwrap();
    let mut stream = provider.chat_native(req, &ctx).await.unwrap();
    while let Some(item) = stream.next().await {
        item.unwrap();
    }
    http_srv.await.unwrap();
    ws_srv.await.unwrap();

    // 1) 首轮结束后无需等待后台 sweep，cached_account_quota 立刻返回 5h/7d 窗口与 Plus 档位
    let live = provider
        .cached_account_quota(&account.account_id)
        .expect("首轮结束后 cached_account_quota 应立即可用");
    assert_eq!(live.plan_tier.as_deref(), Some("Plus"));
    assert_eq!(live.currency.as_deref(), Some("PLUS"));
    assert_eq!(live.percent_used, 14.0);
    assert_eq!(live.windows.len(), 2);
    assert!(live.windows.iter().all(|w| w.observed_at.is_some()));

    // 2) wham/accounts/check 发现的 plan_type + subscription_title 自动进入 poll_token_updates 持久化队列
    let updates = provider.poll_token_updates();
    let delta = updates
        .iter()
        .find(|(id, _)| id == &account.account_id)
        .map(|(_, d)| d)
        .expect("accounts/check 发现的 plan_type 应进入持久化增量");
    assert_eq!(delta.get("plan_type"), Some(&serde_json::json!("plus")));
    assert_eq!(delta.get("subscription_title"), Some(&serde_json::json!("Plus")));
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn fast_tier_hot_setting_reconnects_ws_with_tier_routing_hint_and_captures_diag() {
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let handshakes = Arc::new(Mutex::new(Vec::<Vec<(String, String)>>::new()));
    let frames = Arc::new(Mutex::new(Vec::<Value>::new()));
    let handshakes_srv = Arc::clone(&handshakes);
    let frames_srv = Arc::clone(&frames);

    // 预期 3 次独立 WS 建连：
    // 1) codex_allow_fast_tier=false：即使客户端传 service_tier="fast"，剥离后握手为 model=gpt-6.3-astra；
    // 2) 热开 codex_allow_fast_tier=true，同会话再发 service_tier="fast"：routing-hint 变化触发重建 WS，
    //    握手带 model=gpt-6.3-astra;tier=priority，帧带 service_tier="priority"；
    // 3) 同会话切回标准档（service_tier="default"）：routing-hint 变回 model=gpt-6.3-astra，再次重建 WS。
    let srv = tokio::spawn(async move {
        for conn_idx in 0..3 {
            let (stream, _) = listener.accept().await.unwrap();
            let cap_h = Arc::clone(&handshakes_srv);
            let mut ws = tokio_tungstenite::accept_hdr_async_with_config(
                stream,
                move |req: &WsRequest, resp: WsResponse| {
                    let hdrs = req
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
                        .collect::<Vec<_>>();
                    cap_h.lock().unwrap().push(hdrs);
                    Ok(resp)
                },
                Some(websocket_config()),
            )
            .await
            .unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(text) = msg else { continue };
                let frame: Value = serde_json::from_str(&text).unwrap();
                let is_prewarm = frame.get("generate").and_then(Value::as_bool) == Some(false);
                let tier = frame
                    .get("service_tier")
                    .and_then(Value::as_str)
                    .unwrap_or("default")
                    .to_owned();
                frames_srv.lock().unwrap().push(frame);
                let completed = serde_json::json!({
                    "type": "response.completed",
                    "response": {
                        "id": format!("resp_fast_{conn_idx}"),
                        "model": "gpt-6.3-astra",
                        "service_tier": tier,
                        "output": [],
                        "usage": {
                            "input_tokens": 100,
                            "input_tokens_details": {"cached_tokens": 0},
                            "output_tokens": 20,
                            "output_tokens_details": {"reasoning_tokens": 5}
                        }
                    }
                });
                ws.send(Message::Text(completed.to_string().into()))
                    .await
                    .unwrap();
                if !is_prewarm {
                    break;
                }
            }
        }
    });

    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        companion_enabled: false,
        ..CodexConfig::default()
    });
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "019a0000-0000-7000-8000-00000000f001".to_owned(),
        cache_key: "cache-fast".to_owned(),
    };

    // Turn 1: 默认关闭 allow_fast_tier，客户端传 service_tier="fast"
    let mut body1 = logical_request();
    body1["model"] = serde_json::json!("gpt-6.3-astra");
    body1["service_tier"] = serde_json::json!("fast");
    let req1 = NativeRequest::from_responses_body(body1.to_string(), golden_headers()).unwrap();
    let mut s1 = provider.chat_native(req1.clone(), &ctx).await.unwrap();
    while let Some(item) = s1.next().await {
        item.unwrap();
    }
    let d1 = provider.take_native_diagnostics(&req1, &account).unwrap();
    assert_eq!(d1.service_tier.as_deref(), Some("default"));

    // 热开启 codex_allow_fast_tier
    provider
        .apply_hot_settings(&serde_json::json!({"codex_allow_fast_tier": true}))
        .unwrap();

    // Turn 2: 同会话再传 service_tier="fast" -> 应重建 WS 并上行 priority + ;tier=priority
    let req2 = NativeRequest::from_responses_body(body1.to_string(), golden_headers()).unwrap();
    let mut s2 = provider.chat_native(req2.clone(), &ctx).await.unwrap();
    while let Some(item) = s2.next().await {
        item.unwrap();
    }
    let d2 = provider.take_native_diagnostics(&req2, &account).unwrap();
    assert_eq!(d2.service_tier.as_deref(), Some("priority"));

    // Turn 3: 同会话切回 default -> 应省略 service_tier 并重建 WS 回到无 ;tier= 握手头
    let mut body3 = body1.clone();
    body3["service_tier"] = serde_json::json!("default");
    let req3 = NativeRequest::from_responses_body(body3.to_string(), golden_headers()).unwrap();
    let mut s3 = provider.chat_native(req3.clone(), &ctx).await.unwrap();
    while let Some(item) = s3.next().await {
        item.unwrap();
    }
    let d3 = provider.take_native_diagnostics(&req3, &account).unwrap();
    assert_eq!(d3.service_tier.as_deref(), Some("default"));

    srv.await.unwrap();

    let hs = handshakes.lock().unwrap();
    assert_eq!(hs.len(), 3, "tier 切换必须触发 WS 握手重建以刷新 x-codex-routing-hint");
    assert_eq!(header(&hs[0], "x-codex-routing-hint"), "model=gpt-6.3-astra");
    assert_eq!(
        header(&hs[1], "x-codex-routing-hint"),
        "model=gpt-6.3-astra;tier=priority"
    );
    assert_eq!(header(&hs[2], "x-codex-routing-hint"), "model=gpt-6.3-astra");

    let fs = frames.lock().unwrap();
    assert_eq!(fs.len(), 6, "codex-tui 每次新建 WS 均发 prewarm + formal 两帧");
    // Conn 0 (allow_fast_tier=false): prewarm & formal 均剥离 service_tier
    assert_eq!(fs[0].get("generate"), Some(&serde_json::json!(false)));
    assert!(fs[0].get("service_tier").is_none());
    assert!(fs[1].get("service_tier").is_none());
    // Conn 1 (allow_fast_tier=true, client sent "fast"): prewarm & formal 均规范为 "priority"
    assert_eq!(fs[2].get("generate"), Some(&serde_json::json!(false)));
    assert_eq!(fs[2].get("service_tier"), Some(&serde_json::json!("priority")));
    assert_eq!(fs[3].get("service_tier"), Some(&serde_json::json!("priority")));
    // Conn 2 (client switched to "default"): prewarm & formal 均省略 service_tier
    assert_eq!(fs[4].get("generate"), Some(&serde_json::json!(false)));
    assert!(fs[4].get("service_tier").is_none());
    assert!(fs[5].get("service_tier").is_none());
}

/// B14 + B9 综合契约回归：
/// 1) 存活 WS 长连接在 model / service_tier 切换时复用同一连接不拆 WS（对齐官方 `core/src/client.rs:2120-2133`）；
/// 2) 轮内 `websocket_connection_limit_reached` 重连握手头带真实 `request_kind: "turn"` + 非空 `turn_id` 且不发多余 prewarm；
/// 3) 同账号空 `raw_thread_id` 下 CLI 与 Desktop 各自独立 WS 会话不串用；
/// 4) `/oauth/token` 使用 `accept: */*` 并沿用当前活跃客户端模式身份。
#[tokio::test]
#[allow(clippy::result_large_err)]
async fn slice2_b9_b14_ws_reuses_on_tier_switch_turn_reconnect_and_oauth_accept() {
    use tokio_tungstenite::tungstenite::Message;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let handshakes = Arc::new(Mutex::new(Vec::<Vec<(String, String)>>::new()));
    let frames = Arc::new(Mutex::new(Vec::<(usize, Value)>::new()));
    let hs_srv = Arc::clone(&handshakes);
    let fr_srv = Arc::clone(&frames);

    // 预期仅 2 条 WS 连接：
    // - Conn 0：Turn 1 (default) + Turn 2 (priority 切换，复用 Conn 0 不拆连接！) + Turn 3 (触发 connection_limit)
    // - Conn 1：Turn 3 轮内重连（握手带 request_kind=turn + 真实 turn_id，直接发正式帧无 prewarm）
    let srv = tokio::spawn(async move {
        // Conn 0：保持连接打开，处理 prewarm + Turn 1 + Turn 2 + Turn 3(conn_limit)
        {
            let (stream, _) = listener.accept().await.unwrap();
            let cap_h = Arc::clone(&hs_srv);
            let mut ws = tokio_tungstenite::accept_hdr_async_with_config(
                stream,
                move |req: &WsRequest, resp: WsResponse| {
                    let hdrs = req
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
                        .collect::<Vec<_>>();
                    cap_h.lock().unwrap().push(hdrs);
                    Ok(resp)
                },
                Some(websocket_config()),
            )
            .await
            .unwrap();
            let mut formal_seen = 0usize;
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(text) = msg else { continue };
                let frame: Value = serde_json::from_str(&text).unwrap();
                let is_prewarm = frame.get("generate").and_then(Value::as_bool) == Some(false);
                fr_srv.lock().unwrap().push((0, frame));
                if is_prewarm {
                    let resp = serde_json::json!({
                        "type": "response.completed",
                        "response": {
                            "id": "resp_pw_0",
                            "model": "gpt-6.3-astra",
                            "output": [],
                            "usage": {"input_tokens": 10, "output_tokens": 0}
                        }
                    });
                    ws.send(Message::Text(resp.to_string().into())).await.unwrap();
                } else {
                    formal_seen += 1;
                    if formal_seen <= 2 {
                        let resp = serde_json::json!({
                            "type": "response.completed",
                            "response": {
                                "id": format!("resp_c0_{formal_seen}"),
                                "model": "gpt-6.3-astra",
                                "output": [],
                                "usage": {"input_tokens": 50, "output_tokens": 10}
                            }
                        });
                        ws.send(Message::Text(resp.to_string().into())).await.unwrap();
                    } else {
                        let err_ev = serde_json::json!({
                            "type": "error",
                            "status": 400,
                            "error": {
                                "type": "invalid_request_error",
                                "code": "websocket_connection_limit_reached",
                                "message": "connection limit reached"
                            }
                        });
                        ws.send(Message::Text(err_ev.to_string().into())).await.unwrap();
                        break;
                    }
                }
            }
        }
        // Conn 1：轮内重连，直接收正式帧（绝无 prewarm）并完成
        {
            let (stream, _) = listener.accept().await.unwrap();
            let cap_h = Arc::clone(&hs_srv);
            let mut ws = tokio_tungstenite::accept_hdr_async_with_config(
                stream,
                move |req: &WsRequest, resp: WsResponse| {
                    let hdrs = req
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
                        .collect::<Vec<_>>();
                    cap_h.lock().unwrap().push(hdrs);
                    Ok(resp)
                },
                Some(websocket_config()),
            )
            .await
            .unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(text) = msg else { continue };
                let frame: Value = serde_json::from_str(&text).unwrap();
                fr_srv.lock().unwrap().push((1, frame));
                let resp = serde_json::json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_c1_1",
                        "model": "gpt-6.3-astra",
                        "output": [],
                        "usage": {"input_tokens": 50, "output_tokens": 10}
                    }
                });
                ws.send(Message::Text(resp.to_string().into())).await.unwrap();
                break;
            }
        }
    });

    let http_capture = Arc::new(Mutex::new(Vec::new()));
    let (http_addr, http_task) = spawn_http_server(Arc::clone(&http_capture), false, 1).await;
    let proxy_addr = spawn_proxy().await;
    let account = Arc::new(test_account(proxy_addr));
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{http_addr}/backend-api/"),
        websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
        auth_base_url: format!("http://{http_addr}"),
        companion_enabled: false,
        allow_fast_tier: true,
        ..CodexConfig::default()
    });
    let ctx = CallCtx {
        account: Arc::clone(&account),
        session_id: "019a0000-0000-7000-8000-00000000b141".to_owned(),
        cache_key: "cache-b14".to_owned(),
    };

    // Turn 1: standard tier
    let mut b1 = logical_request();
    b1["model"] = serde_json::json!("gpt-6.3-astra");
    let r1 = NativeRequest::from_responses_body(b1.to_string(), golden_headers()).unwrap();
    let mut s1 = provider.chat_native(r1, &ctx).await.unwrap();
    while let Some(item) = s1.next().await {
        item.unwrap();
    }

    // Turn 2: 切到 priority 档位 -> 必须复用 Conn 0（不拆 WS！）且帧带 service_tier=priority
    let mut b2 = b1.clone();
    b2["service_tier"] = serde_json::json!("fast");
    let r2 = NativeRequest::from_responses_body(b2.to_string(), golden_headers()).unwrap();
    let mut s2 = provider.chat_native(r2, &ctx).await.unwrap();
    while let Some(item) = s2.next().await {
        item.unwrap();
    }

    // Turn 3: 服务端在 Conn 0 上返回 connection_limit -> 重连到 Conn 1 并完成
    let r3 = NativeRequest::from_responses_body(b2.to_string(), golden_headers()).unwrap();
    let mut s3 = provider.chat_native(r3, &ctx).await.unwrap();
    while let Some(item) = s3.next().await {
        item.unwrap();
    }
    srv.await.unwrap();

    let hs = handshakes.lock().unwrap();
    assert_eq!(hs.len(), 2, "Turn 1+2 复用同一 WS，仅 Turn 3 轮内重连开第 2 条 WS");
    let hs0_tm: Value = serde_json::from_str(header(&hs[0], "x-codex-turn-metadata")).unwrap();
    assert_eq!(hs0_tm["request_kind"], "prewarm");
    assert_eq!(hs0_tm["turn_id"], "");
    let hs1_tm: Value = serde_json::from_str(header(&hs[1], "x-codex-turn-metadata")).unwrap();
    assert_eq!(
        hs1_tm["request_kind"], "turn",
        "B14: 轮内重连握手头必须携带 request_kind=turn 而非 prewarm: {hs1_tm}"
    );
    assert!(
        !hs1_tm["turn_id"].as_str().unwrap_or("").is_empty(),
        "B14: 轮内重连握手头必须携带真实非空 turn_id: {hs1_tm}"
    );

    let fs = frames.lock().unwrap();
    let c0_frames: Vec<&Value> = fs.iter().filter(|(c, _)| *c == 0).map(|(_, f)| f).collect();
    let c1_frames: Vec<&Value> = fs.iter().filter(|(c, _)| *c == 1).map(|(_, f)| f).collect();
    assert_eq!(c0_frames.len(), 4, "Conn 0 应发 prewarm + Turn 1 + Turn 2 + Turn 3");
    assert_eq!(c0_frames[2]["service_tier"], "priority");
    assert_eq!(c1_frames.len(), 1, "Conn 1 轮内重连只发 1 个正式帧，不发 prewarm");
    assert!(c1_frames[0].get("generate").is_none());

    // B9: /oauth/token 必须使用 accept: */*
    let _ = provider.refresh_auth(&account).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), http_task)
        .await
        .unwrap()
        .unwrap();
    let reqs = http_capture.lock().unwrap();
    let oauth = reqs.iter().find(|r| r.path == "/oauth/token").unwrap();
    let accept = oauth
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("accept"))
        .map(|(_, v)| v.as_str());
    assert_eq!(accept, Some("*/*"), "B9: /oauth/token 必须发送 accept: */*");
}

#[tokio::test]
async fn slice3_b18_forced_refresh_sends_forced_reason_and_persists_last_refresh() {
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let captured_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = Arc::clone(&captured_bodies);

    let http_srv = tokio::spawn(async move {
        for idx in 0..2 {
            let (mut stream, _) = http_listener.accept().await.unwrap();
            let req = read_http_request(&mut stream).await;
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            cap_clone.lock().unwrap().push(body);
            let new_access = format!(
                "hdr.{}.sig",
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(format!(r#"{{"exp":200000000{idx}}}"#))
            );
            let resp_body = serde_json::json!({
                "access_token": new_access,
                "refresh_token": format!("rt_rotated_{idx}"),
                "id_token": format!("id_rotated_{idx}")
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        }
    });

    let proxy_addr = spawn_proxy().await;
    let mut raw_account = test_account(proxy_addr);
    raw_account.account_id = "codex-slice3-b18".to_owned();
    let account = Arc::new(raw_account);
    let provider = CodexProvider::new(CodexConfig {
        chatgpt_base_url: format!("http://{http_addr}/backend-api/"),
        auth_base_url: format!("http://{http_addr}"),
        ..CodexConfig::default()
    });
    provider.sync_accounts(std::slice::from_ref(&account));

    let auto_refreshed = provider.refresh_auth(&account).await.unwrap();
    let rotated_account = Arc::new(auto_refreshed.clone());
    provider.sync_accounts(std::slice::from_ref(&rotated_account));
    let forced_refreshed = provider.refresh_auth_forced(&rotated_account).await.unwrap();
    http_srv.await.unwrap();

    // 1) last_refresh 必须写入 refreshed.extra 且被 token_extra_fields 纳入落盘映射
    assert!(gw_codex::auth::token_extra_fields(&auto_refreshed).contains_key("last_refresh"));
    assert!(gw_codex::auth::token_extra_fields(&forced_refreshed).contains_key("last_refresh"));
    for res in [&auto_refreshed, &forced_refreshed] {
        let lr = res
            .extra
            .get("last_refresh")
            .and_then(Value::as_str)
            .expect("B18: 刷新结果必须回写 extra.last_refresh");
        assert!(
            lr.parse::<jiff::Timestamp>().is_ok(),
            "last_refresh 必须是合法 RFC3339 时间戳: {lr}"
        );
    }

    // 2) 自动刷新发 proactive_expiry，手动/强制刷新发 forced
    let bodies = captured_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["refresh_reason"], "proactive_expiry");
    assert_eq!(bodies[1]["refresh_reason"], "forced");
}
