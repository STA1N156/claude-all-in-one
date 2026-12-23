//! Kilo Gateway Worker 原生 `/v1/responses` 端到端集成测试（真实 `KiloProvider` + 环回 HTTPS + Bun 1.4.4 TLS）。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use gw_core::store::{UsageRecord, UsageSink};
use gw_kilo::auth::{format_rfc3339_utc, now_unix};
use gw_kilo::dpop::DpopKey;
use gw_kilo::provider::{KiloEndpoints, KiloProvider};
use http_body_util::BodyExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

struct RecordingUsageSink {
    records: parking_lot::Mutex<Vec<UsageRecord>>,
}

#[async_trait::async_trait]
impl UsageSink for RecordingUsageSink {
    async fn record(&self, usage: UsageRecord) -> anyhow::Result<()> {
        self.records.lock().push(usage);
        Ok(())
    }
}

fn b64url_no_pad(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        }
    }
    out
}

fn make_gateway_jwt(exp: i64) -> String {
    let hdr = b64url_no_pad(br#"{"alg":"EdDSA","kid":"k1","typ":"at+jwt"}"#);
    let pld_str = serde_json::json!({
        "aud": "kilo-gateway",
        "sub": "worker_test_sub",
        "exp": exp,
        "iat": exp - 600,
    })
    .to_string();
    let pld = b64url_no_pad(pld_str.as_bytes());
    let sig = b64url_no_pad(b"sig-placeholder-eddsa-bytes");
    format!("{hdr}.{pld}.{sig}")
}

fn make_kilo_account(id: &str) -> Arc<Account> {
    let (dpop_b64, _) = DpopKey::generate().unwrap();
    let now = now_unix();
    let mut extra = BTreeMap::new();
    extra.insert("refresh_token".into(), serde_json::json!(format!("kilo_rt_{id}")));
    extra.insert("dpop_key".into(), serde_json::json!(dpop_b64));
    extra.insert("access_token".into(), serde_json::json!(make_gateway_jwt(now + 600)));
    extra.insert("expires_at".into(), serde_json::json!(format_rfc3339_utc(now + 600)));
    extra.insert("auth_issued_at".into(), serde_json::json!(format_rfc3339_utc(now - 3600)));
    extra.insert("rpm_limit".into(), serde_json::json!(100));
    Arc::new(Account {
        account_id: id.into(),
        provider: "kilo".into(),
        max_concurrency: 2,
        disabled: false,
        created_at: 0,
        extra,
    })
}

fn make_loopback_tls() -> (
    Arc<rustls_aws::ServerConfig>,
    rustls_aws::RootCertStore,
) {
    let ck = rcgen::generate_simple_self_signed(vec![
        "127.0.0.1".to_owned(),
        "localhost".to_owned(),
    ])
    .unwrap();
    let cert_der = rustls_aws::pki_types::CertificateDer::from(ck.cert.der().to_vec());
    let key_der =
        rustls_aws::pki_types::PrivateKeyDer::try_from(ck.signing_key.serialize_der()).unwrap();
    let mut roots = rustls_aws::RootCertStore::empty();
    roots.add(cert_der.clone()).unwrap();
    let mut srv_cfg = rustls_aws::ServerConfig::builder_with_provider(Arc::new(
        rustls_aws::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert_der], key_der)
    .unwrap();
    srv_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    (Arc::new(srv_cfg), roots)
}

#[derive(Clone, Default)]
struct CapturedUpstream {
    models_calls: Arc<AtomicUsize>,
    responses_calls: Arc<AtomicUsize>,
    last_responses_body: Arc<parking_lot::Mutex<Option<serde_json::Value>>>,
}

async fn spawn_mock_kilo_gateway(
    emit_byok_false_on_first: bool,
) -> (KiloEndpoints, rustls_aws::RootCertStore, CapturedUpstream) {
    let (srv_cfg, roots) = make_loopback_tls();
    let acceptor = tokio_rustls_aws::TlsAcceptor::from(srv_cfg);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cap = CapturedUpstream::default();
    let cap_srv = cap.clone();

    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            let cap = cap_srv.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut buf = vec![0u8; 128 * 1024];
                let mut filled = 0usize;
                let head_end;
                loop {
                    let n = match tls.read(&mut buf[filled..]).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    filled += n;
                    if let Some(pos) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
                        head_end = pos + 4;
                        break;
                    }
                    if filled == buf.len() {
                        return;
                    }
                }
                let head_str = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                let content_len: usize = head_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while filled < head_end + content_len {
                    let n = match tls.read(&mut buf[filled..]).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    filled += n;
                }
                let body = &buf[head_end..(head_end + content_len).min(filled)];
                let path = head_str
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                if path == "/api/v1/models" {
                    cap.models_calls.fetch_add(1, Ordering::SeqCst);
                    let payload = serde_json::json!({
                        "data": [
                            {
                                "id": "openai/gpt-6.3-astra",
                                "name": "OpenAI: GPT-6.3 Astra",
                                "context_length": 1050000,
                                "top_provider": { "max_completion_tokens": 128000 },
                                "supported_parameters": ["reasoning", "tools"],
                                "architecture": { "input_modalities": ["text", "image", "pdf"], "output_modalities": ["text"] },
                                "opencode": { "ai_sdk_provider": "openai", "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high", "xhigh", "max"]}] },
                                "hasUserByokAvailable": true
                            },
                            {
                                "id": "openai/gpt-6.3-astra-fast",
                                "name": "OpenAI: GPT-6.3 Astra Fast",
                                "opencode": { "ai_sdk_provider": "openai" },
                                "hasUserByokAvailable": false
                            }
                        ]
                    })
                    .to_string();
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = tls.write_all(raw.as_bytes()).await;
                    let _ = tls.shutdown().await;
                    return;
                }

                if path == "/api/v1/responses" {
                    let seq = cap.responses_calls.fetch_add(1, Ordering::SeqCst);
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) {
                        *cap.last_responses_body.lock() = Some(v);
                    }
                    let is_byok = !(emit_byok_false_on_first && seq == 0);
                    let cost = if is_byok { 0.0 } else { 0.42 };
                    let completed = serde_json::json!({
                        "type": "response.completed",
                        "response": {
                            "id": format!("resp_kilo_{seq}"),
                            "object": "response",
                            "status": "completed",
                            "model": "openai/gpt-6.3-astra",
                            "output": [{
                                "id": "msg_1",
                                "type": "message",
                                "role": "assistant",
                                "status": "completed",
                                "phase": "final_answer",
                                "content": [{ "type": "output_text", "text": "hello from astra" }]
                            }],
                            "usage": {
                                "input_tokens": 120,
                                "input_tokens_details": { "cached_tokens": 80 },
                                "output_tokens": 15,
                                "output_tokens_details": { "reasoning_tokens": 4 },
                                "total_tokens": 135,
                                "cost": cost,
                                "is_byok": is_byok
                            }
                        }
                    });
                    let sse = format!(
                        "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"hello from astra\"}}\n\nevent: response.completed\ndata: {completed}\n\n"
                    );
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nSet-Cookie: _vcrr_secret=drop_me\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    let _ = tls.write_all(raw.as_bytes()).await;
                    let _ = tls.shutdown().await;
                    return;
                }

                let _ = tls
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });

    let base = format!("https://127.0.0.1:{}", addr.port());
    let endpoints = KiloEndpoints {
        uts_base_url: base.clone(),
        profile_url: format!("{base}/api/profile"),
        models_url: format!("{base}/api/v1/models"),
        responses_url: format!("{base}/api/v1/responses"),
    };
    (endpoints, roots, cap)
}

fn make_kilo_worker_state(
    provider: Arc<KiloProvider>,
    accounts: Vec<Arc<Account>>,
    usage_sink: Arc<RecordingUsageSink>,
) -> Arc<WorkerState> {
    provider.sync_accounts(&accounts);
    let mut st = WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "direct".into(),
        group: "KILO".into(),
        provider: provider as Arc<dyn Provider>,
        third_party: ThirdPartySlot::none(),
        extra_write_prefix: None,
        third_party_policy: Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy::default())),
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        scheduler: AccountScheduler::new(accounts, &gw_core::config::SchedulerConfig::default()),
        refresh_locks: parking_lot::Mutex::new(std::collections::HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(std::collections::HashMap::new()),
        usage_sink: Some(usage_sink as Arc<dyn UsageSink>),
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: None,
        quota_cache: parking_lot::Mutex::new(std::collections::HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(std::collections::HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(1)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        _client: reqwest::Client::new(),
    };
    let _ = &mut st;
    Arc::new(st)
}

#[tokio::test]
async fn kilo_worker_native_streaming_non_streaming_folding_and_dirty_input_guards() {
    let (endpoints, roots, cap) = spawn_mock_kilo_gateway(false).await;
    let provider = KiloProvider::with_endpoints(endpoints, Some(roots));
    let sink = Arc::new(RecordingUsageSink {
        records: parking_lot::Mutex::new(Vec::new()),
    });
    let acc = make_kilo_account("kilo-e2e-1");
    let st = make_kilo_worker_state(provider, vec![acc], sink.clone());

    // 1. Streaming /v1/responses + 脏字段剥离 + Claude Code 提示词规整
    let dirty_stream_req = serde_json::json!({
        "model": "gpt-6.3-astra",
        "stream": true,
        "temperature": 0.9,
        "metadata": {"client": "dirty"},
        "instructions": "You are Claude Code, Anthropic's official CLI for Claude.",
        "input": [{"role": "user", "content": "Say hi"}],
        "tools": [{"type": "function", "name": "read_file", "parameters": {"type": "object"}, "strict": true}]
    })
    .to_string();
    let resp = native::native_entry(st.clone(), HeaderMap::new(), dirty_stream_req.into()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().get("set-cookie").is_none(),
        "Vercel Set-Cookie 绝不得透传给客户端"
    );
    let body_bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let sse_text = String::from_utf8_lossy(&body_bytes);
    assert!(sse_text.contains("response.output_text.delta"));
    assert!(sse_text.contains("response.completed"));
    assert_eq!(cap.models_calls.load(Ordering::SeqCst), 1, "首次请求必须先实测 /api/v1/models BYOK");

    let upstream_req = cap.last_responses_body.lock().clone().unwrap();
    assert_eq!(upstream_req["model"], "openai/gpt-6.3-astra");
    assert!(upstream_req.get("temperature").is_none(), "temperature 必须剥离");
    assert!(upstream_req.get("metadata").is_none(), "metadata 必须剥离");
    assert!(upstream_req["tools"][0].get("strict").is_none(), "tools[].strict 必须剥离");
    assert_eq!(upstream_req["tools"][0]["name"], "read_file", "工具名不得破坏");
    let sys_part = &upstream_req["input"][0]["content"][0];
    let sys_txt = sys_part["text"].as_str().unwrap();
    assert_eq!(
        sys_part["prompt_cache_breakpoint"]["mode"], "explicit",
        "openai/gpt-6.3-astra 必须保留显式 prompt_cache_breakpoint"
    );
    assert!(sys_txt.contains("Kilo"), "竞品提示词必须规整为 Kilo: {sys_txt}");
    assert!(!sys_txt.contains("Claude Code"), "不得残留 Claude Code: {sys_txt}");

    // 2. Non-streaming /v1/responses (stream: false) -> worker 自动折叠 SSE 成完整 JSON
    let non_stream_req = serde_json::json!({
        "model": "gpt-6.3-astra",
        "stream": false,
        "input": [{"role": "user", "content": "Non-streaming test"}]
    })
    .to_string();
    let resp2 = native::native_entry(st.clone(), HeaderMap::new(), non_stream_req.into()).await;
    assert_eq!(resp2.status(), StatusCode::OK);
    let json2: serde_json::Value =
        serde_json::from_slice(&resp2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(json2["status"], "completed");
    assert_eq!(json2["output"][0]["content"][0]["text"], "hello from astra");
    assert_eq!(
        cap.last_responses_body.lock().as_ref().unwrap()["stream"],
        true,
        "下游非流式时发往 Kilo 上游仍须恒为 stream: true"
    );

    // 3. 脏输入硬拒 400（不打上游、零 Kilo 品牌泄露）
    let calls_before = cap.responses_calls.load(Ordering::SeqCst);
    for bad_body in [
        serde_json::json!({"model": "gpt-6.3-astra", "previous_response_id": "resp_old", "input": "hi"}),
        serde_json::json!({"model": "gpt-6.3-astra", "store": true, "input": "hi"}),
        serde_json::json!({"model": "gpt-6.3-astra", "input": [{"role":"user","content":[{"type":"input_audio","data":"AA=="}]}]}),
        serde_json::json!({"model": "gpt-6.3-astra", "tools": [{"type": "code_interpreter"}], "input": "hi"}),
        serde_json::json!({"model": "gpt-6.3-astra", "tools": [{"type": "web_search"}], "tool_choice": {"type": "web_search"}, "input": "hi"}),
        serde_json::json!({"model": "gpt-6.3-astra-fast", "input": "hi"}),
    ] {
        let resp_bad =
            native::native_entry(st.clone(), HeaderMap::new(), bad_body.to_string().into()).await;
        assert!(
            resp_bad.status() == StatusCode::BAD_REQUEST
                || resp_bad.status() == StatusCode::NOT_FOUND
                || resp_bad.status() == StatusCode::SERVICE_UNAVAILABLE,
            "脏输入/非 BYOK 变体必须拒绝: body={bad_body} status={}",
            resp_bad.status()
        );
        let txt = String::from_utf8_lossy(&resp_bad.into_body().collect().await.unwrap().to_bytes())
            .to_ascii_lowercase();
        assert!(!txt.contains("kilo"), "对外报错不得泄露 kilo 厂商名: {txt}");
    }
    assert_eq!(
        cap.responses_calls.load(Ordering::SeqCst),
        calls_before,
        "脏输入与非 BYOK 变体严禁发起任何上游 POST"
    );

    // 3b. Codex CLI / Desktop 附带 web_search + custom apply_patch 时：静默剥离 web_search 并翻译为纯 Kilo function 工具
    let codex_non_stream = serde_json::json!({
        "model": "gpt-6.3-astra",
        "stream": false,
        "tools": [
            {"type": "web_search", "external_web_access": true},
            {"type": "custom", "name": "apply_patch", "description": "Apply unified patch"}
        ],
        "input": [{"role": "user", "content": "Codex compatibility check"}]
    })
    .to_string();
    let resp_codex =
        native::native_entry(st.clone(), HeaderMap::new(), codex_non_stream.into()).await;
    assert_eq!(resp_codex.status(), StatusCode::OK);
    let up_codex = cap.last_responses_body.lock().clone().unwrap();
    let up_tools = up_codex["tools"].as_array().unwrap();
    assert_eq!(up_tools.len(), 1);
    assert_eq!(up_tools[0]["type"], "function");
    assert_eq!(up_tools[0]["name"], "apply_patch");

    // 4. /health 暴露 kilo_guard 与本地 30d auth expiry quota（零额外网络请求）
    let health_resp = control::health(axum::extract::State(st.clone()))
        .await
        .into_response();
    let health_json: serde_json::Value =
        serde_json::from_slice(&health_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(health_json["kilo_guard"]["tripped"], false);
    assert!(
        !health_json["accounts_status"][0]["quota"]["windows"]
            .as_array()
            .unwrap()
            .is_empty(),
        "/health 应直接投影 Kilo 30d 授权寿命本地窗口"
    );

    // 等待后台 UsageSink 异步落账
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let recs = sink.records.lock();
    assert!(recs.len() >= 2, "流式与非流式均应落账 UsageRecord");
    assert!(recs.iter().all(|r| r.lane == "kilo"));
}

#[tokio::test]
async fn kilo_worker_byok_false_isolates_account_and_guard_reset_enforces_cas() {
    let (endpoints, roots, cap) = spawn_mock_kilo_gateway(true).await;
    let provider = KiloProvider::with_endpoints(endpoints, Some(roots));
    let sink = Arc::new(RecordingUsageSink {
        records: parking_lot::Mutex::new(Vec::new()),
    });
    let acc1 = make_kilo_account("kilo-bad");
    let acc2 = make_kilo_account("kilo-good");
    let st = make_kilo_worker_state(provider.clone(), vec![acc1.clone(), acc2.clone()], sink);

    // 第一次请求命中 is_byok=false -> 流末隔离当前账号，但整池不锁死
    let req_body = serde_json::json!({
        "model": "gpt-6.3-astra",
        "stream": true,
        "input": [{"role": "user", "content": "test byok guard"}]
    })
    .to_string();
    let resp1 = native::native_entry(st.clone(), HeaderMap::new(), req_body.clone().into()).await;
    let _ = resp1.into_body().collect().await.unwrap().to_bytes();

    let health = provider.feature_config_health().unwrap();
    assert_eq!(health["tripped"], false, "单号 BYOK 泄漏绝不能误锁整池");
    let isolated_count = [!provider.account_routable(&acc1), !provider.account_routable(&acc2)]
        .into_iter()
        .filter(|&b| b)
        .count();
    assert_eq!(isolated_count, 1, "应当精准隔离出事单号");

    // 第二次请求自动路由到健康账号成功
    let resp2 = native::native_entry(st.clone(), HeaderMap::new(), req_body.into()).await;
    assert_eq!(resp2.status(), StatusCode::OK);
    let _ = resp2.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(cap.responses_calls.load(Ordering::SeqCst), 2);

    // CAS 重置守卫：错误 expected_seq -> 409 Conflict；正确 seq -> 200 OK 且恢复可路由
    let cur_seq = provider.feature_config_health().unwrap()["seq"].as_u64().unwrap();
    let stale_reset = control::reset_kilo_guard(
        axum::extract::State(st.clone()),
        serde_json::json!({"expected_seq": cur_seq + 99}).to_string().into(),
    )
    .await;
    assert_eq!(stale_reset.status(), StatusCode::CONFLICT);

    let ok_reset = control::reset_kilo_guard(
        axum::extract::State(st.clone()),
        serde_json::json!({"expected_seq": cur_seq}).to_string().into(),
    )
    .await;
    assert_eq!(ok_reset.status(), StatusCode::OK);
    assert!(provider.account_routable(&acc1));
    assert!(provider.account_routable(&acc2));
}

#[tokio::test]
async fn kilo_sync_distinguishes_at_refresh_from_root_reauth_and_auto_heals_runtime_disable() {
    let (endpoints, roots, _cap) = spawn_mock_kilo_gateway(true).await;
    let provider = KiloProvider::with_endpoints(endpoints, Some(roots));
    let sink = Arc::new(RecordingUsageSink {
        records: parking_lot::Mutex::new(Vec::new()),
    });
    let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
    store.create_group("KILO", "", "").unwrap();
    let acc = make_kilo_account("kilo-heal-1");
    store
        .create_account_atomic(
            &acc.account_id,
            "KILO",
            "kilo",
            i64::from(acc.max_concurrency),
            false,
            &serde_json::to_string(&acc.extra).unwrap(),
        )
        .unwrap();

    provider.sync_accounts(&[acc.clone()]);
    let st = Arc::new(WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "direct".into(),
        group: "KILO".into(),
        provider: provider.clone() as Arc<dyn Provider>,
        third_party: ThirdPartySlot::none(),
        extra_write_prefix: None,
        third_party_policy: Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy::default())),
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        scheduler: AccountScheduler::new(
            vec![acc.clone()],
            &gw_core::config::SchedulerConfig::default(),
        ),
        refresh_locks: parking_lot::Mutex::new(std::collections::HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(std::collections::HashMap::new()),
        usage_sink: Some(sink as Arc<dyn UsageSink>),
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: Some(store.clone()),
        quota_cache: parking_lot::Mutex::new(std::collections::HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(std::collections::HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(1)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        _client: reqwest::Client::new(),
    });

    // 1. 触发单号 BYOK 守卫隔离 + 模拟运行时 TokenInvalid (InvalidRefreshToken) 禁用
    let req_body = serde_json::json!({
        "model": "gpt-6.3-astra",
        "stream": true,
        "input": [{"role": "user", "content": "trigger byok"}]
    })
    .to_string();
    let resp = native::native_entry(st.clone(), HeaderMap::new(), req_body.into()).await;
    let _ = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(!provider.account_routable(&acc), "账号应已被协议守卫隔离");
    st.scheduler
        .report_failure(&acc.account_id, gw_core::error::UpstreamErrorKind::TokenInvalid);
    assert!(st.scheduler.is_disabled(&acc.account_id));

    // 2. 纯 access_token / expires_at 刷新同步（经真实 sync_accounts_from_db）：
    // 绝不能解封协议守卫，也绝不能清除 InvalidRefreshToken 禁用。
    let now = now_unix();
    let at_patch = gw_core::store::AccountPatch {
        extra: Some(
            serde_json::json!({
                "access_token": make_gateway_jwt(now + 1200),
                "expires_at": format_rfc3339_utc(now + 1200)
            })
            .to_string(),
        ),
        ..gw_core::store::AccountPatch::default()
    };
    store
        .update_account_admin_atomic(
            &acc.account_id,
            &at_patch,
            Some(gw_store::AccountExtraEdit::Merge),
            false,
            &gw_store::EgressAdminUpdateOptions::default(),
        )
        .unwrap();
    assert!(st.sync_accounts_from_db().await.is_some());
    assert!(
        !provider.account_routable(&acc),
        "纯 AT 刷新绝不得绕过单号协议守卫"
    );
    assert!(
        st.scheduler.is_disabled(&acc.account_id),
        "纯 AT 刷新绝不得解除 InvalidRefreshToken"
    );

    // 3. 真实根凭据续签（新 refresh_token + 新 dpop_key）经 sync_accounts_from_db：
    // 自动清除 InvalidRefreshToken 并解除单号协议守卫。
    let (new_dpop, _) = DpopKey::generate().unwrap();
    let reauth_patch = gw_core::store::AccountPatch {
        extra: Some(
            serde_json::json!({
                "refresh_token": "kilo_rt_reauthed_fresh_999",
                "dpop_key": new_dpop
            })
            .to_string(),
        ),
        ..gw_core::store::AccountPatch::default()
    };
    store
        .update_account_admin_atomic(
            &acc.account_id,
            &reauth_patch,
            Some(gw_store::AccountExtraEdit::Merge),
            false,
            &gw_store::EgressAdminUpdateOptions::default(),
        )
        .unwrap();
    assert!(st.sync_accounts_from_db().await.is_some());
    assert!(
        provider.account_routable(&acc),
        "根凭据续签后应解除单号协议守卫"
    );
    assert!(
        !st.scheduler.is_disabled(&acc.account_id),
        "Kilo 根凭据续签后应自动清除 InvalidRefreshToken 运行时禁用"
    );
}

#[tokio::test]
async fn kilo_sync_with_pending_extra_conflict_clears_guard_only_on_root_rotation_and_syncs_companion_keys() {
    let (endpoints, roots, _cap) = spawn_mock_kilo_gateway(true).await;
    let provider = KiloProvider::with_endpoints(endpoints, Some(roots));
    let sink = Arc::new(RecordingUsageSink {
        records: parking_lot::Mutex::new(Vec::new()),
    });
    let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
    store.create_group("KILO", "", "").unwrap();
    let mut acc_raw = (*make_kilo_account("kilo-pending-race")).clone();
    // 步骤 1 需直连本机环回 mock 网关触发真实 BYOK=false 单号隔离，因此先不设不可达代理，
    // 隔离后再写入初始代理 `http://198.51.100.1:8080` 以便步骤 3 验证根轮换伴随切换 proxy。
    acc_raw
        .extra
        .insert("organization_id".into(), serde_json::json!("org_old"));
    let acc = Arc::new(acc_raw);
    store
        .create_account_atomic(
            &acc.account_id,
            "KILO",
            "kilo",
            i64::from(acc.max_concurrency),
            false,
            &serde_json::to_string(&acc.extra).unwrap(),
        )
        .unwrap();

    provider.sync_accounts(&[acc.clone()]);
    let st = Arc::new(WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "direct".into(),
        group: "KILO".into(),
        provider: provider.clone() as Arc<dyn Provider>,
        third_party: ThirdPartySlot::none(),
        extra_write_prefix: None,
        third_party_policy: Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy::default())),
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        scheduler: AccountScheduler::new(
            vec![acc.clone()],
            &gw_core::config::SchedulerConfig::default(),
        ),
        refresh_locks: parking_lot::Mutex::new(std::collections::HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(std::collections::HashMap::new()),
        usage_sink: Some(sink as Arc<dyn UsageSink>),
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: Some(store.clone()),
        quota_cache: parking_lot::Mutex::new(std::collections::HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(std::collections::HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(1)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        _client: reqwest::Client::new(),
    });

    // 1. 隔离单号（走真实 BYOK=false 流末护栏）
    let req_body = serde_json::json!({
        "model": "gpt-6.3-astra",
        "stream": true,
        "input": [{"role": "user", "content": "trigger byok"}]
    })
    .to_string();
    let resp = native::native_entry(st.clone(), HeaderMap::new(), req_body.into()).await;
    let _ = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(!provider.account_routable(&acc), "账号应已被协议守卫隔离");

    // 1b. 先写入初始代理（无根凭据变化）并同步：确认仅改 proxy 不误解隔离，同时为步骤 3 预置旧 proxy。
    store
        .update_account_admin_atomic(
            &acc.account_id,
            &gw_core::store::AccountPatch {
                extra: Some(
                    serde_json::json!({
                        "proxy": "http://198.51.100.1:8080"
                    })
                    .to_string(),
                ),
                ..gw_core::store::AccountPatch::default()
            },
            Some(gw_store::AccountExtraEdit::Merge),
            false,
            &gw_store::EgressAdminUpdateOptions::default(),
        )
        .unwrap();
    assert!(st.sync_accounts_from_db().await.is_some());
    assert_eq!(
        st.scheduler.account(&acc.account_id).unwrap().extra_str("proxy"),
        Some("http://198.51.100.1:8080")
    );
    assert!(
        !provider.account_routable(&acc),
        "仅变更 proxy（未轮换根凭据）不得误解单号协议守卫"
    );

    // 2. 负向验证：存在冲突的 AT pending_extra 且 DB 已写入另一组纯 AT 刷新 ->
    // acknowledge_extra 触发 conflict_or_rotated=true && root_cred_changed=false，绝不得误解单号协议守卫。
    let base_a = st.scheduler.account(&acc.account_id).unwrap();
    let now = now_unix();
    let local_conflict = st.scheduler.queue_extra_for_credentials(
        &base_a,
        [
            (
                "access_token".to_owned(),
                serde_json::json!(make_gateway_jwt(now + 1300)),
            ),
            (
                "expires_at".to_owned(),
                serde_json::json!(format_rfc3339_utc(now + 1300)),
            ),
        ]
        .into(),
    );
    assert!(!local_conflict);
    store
        .update_account_admin_atomic(
            &acc.account_id,
            &gw_core::store::AccountPatch {
                extra: Some(
                    serde_json::json!({
                        "access_token": make_gateway_jwt(now + 1500),
                        "expires_at": format_rfc3339_utc(now + 1500)
                    })
                    .to_string(),
                ),
                ..gw_core::store::AccountPatch::default()
            },
            Some(gw_store::AccountExtraEdit::Merge),
            false,
            &gw_store::EgressAdminUpdateOptions::default(),
        )
        .unwrap();
    let flush_at = flush_dirty_extras_with_prefix_outcome(
        &st.scheduler,
        &store,
        &st.refresh_locks,
        "test at conflict",
        None,
    )
    .await;
    assert_eq!(
        flush_at.conflicted,
        vec![acc.account_id.clone()],
        "纯 AT 并发冲突应命中 conflicted"
    );
    assert!(
        flush_at.root_rotated.is_empty(),
        "纯 AT 并发冲突绝不得误报 root_rotated"
    );
    assert!(st.sync_accounts_from_db().await.is_some());
    assert!(
        !provider.account_routable(&acc),
        "pending_extra 撞上纯 AT 刷新冲突时绝不得误解单号协议守卫"
    );

    // 3. 正向验证（Round-3 P1 #2 + P2 #2）：存在 pending_extra 且 DB 发生根凭据续签（含换 proxy / organization_id）
    // 先直接验证 flush_dirty_extras_with_prefix_outcome 在 sync_accounts_since 之前已独立吸收伴随键；
    // 再验证完整 sync_accounts_from_db 解除单号协议守卫。
    let base_b = st.scheduler.account(&acc.account_id).unwrap();
    st.scheduler.queue_extra(
        &base_b,
        [("subscription_title".to_owned(), serde_json::json!("plus"))].into(),
    );
    let (new_dpop, _) = DpopKey::generate().unwrap();
    store
        .update_account_admin_atomic(
            &acc.account_id,
            &gw_core::store::AccountPatch {
                extra: Some(
                    serde_json::json!({
                        "refresh_token": "kilo_rt_pending_race_rotated_999",
                        "dpop_key": new_dpop,
                        "proxy": "http://198.51.100.2:8080",
                        "organization_id": "org_new"
                    })
                    .to_string(),
                ),
                ..gw_core::store::AccountPatch::default()
            },
            Some(gw_store::AccountExtraEdit::Merge),
            false,
            &gw_store::EgressAdminUpdateOptions::default(),
        )
        .unwrap();
    let flush_root = flush_dirty_extras_with_prefix_outcome(
        &st.scheduler,
        &store,
        &st.refresh_locks,
        "test root rotation",
        None,
    )
    .await;
    assert_eq!(flush_root.root_rotated, vec![acc.account_id.clone()]);
    let absorbed_before_sync = st.scheduler.account(&acc.account_id).unwrap();
    assert_eq!(
        absorbed_before_sync.extra_str("proxy"),
        Some("http://198.51.100.2:8080"),
        "acknowledge_extra 必须在 sync_accounts_since 之前就同步吸收新 proxy"
    );
    assert_eq!(
        absorbed_before_sync.extra_str("organization_id"),
        Some("org_new"),
        "acknowledge_extra 必须在 sync_accounts_since 之前就同步吸收新 organization_id"
    );

    // 再复测完整 sync_accounts_from_db 路径下（再次触发 pending_extra + 第二次根轮换）自动解除单号隔离
    let base_c = st.scheduler.account(&acc.account_id).unwrap();
    st.scheduler.queue_extra(
        &base_c,
        [("subscription_title".to_owned(), serde_json::json!("max"))].into(),
    );
    let (new_dpop_2, _) = DpopKey::generate().unwrap();
    store
        .update_account_admin_atomic(
            &acc.account_id,
            &gw_core::store::AccountPatch {
                extra: Some(
                    serde_json::json!({
                        "refresh_token": "kilo_rt_pending_race_rotated_1000",
                        "dpop_key": new_dpop_2,
                        "proxy": "http://198.51.100.3:8080",
                        "organization_id": "org_new_2"
                    })
                    .to_string(),
                ),
                ..gw_core::store::AccountPatch::default()
            },
            Some(gw_store::AccountExtraEdit::Merge),
            false,
            &gw_store::EgressAdminUpdateOptions::default(),
        )
        .unwrap();
    assert!(st.sync_accounts_from_db().await.is_some());
    let synced = st.scheduler.account(&acc.account_id).unwrap();
    assert!(
        provider.account_routable(&synced),
        "pending_extra 并发撞上 reauth 根凭据轮换时也必须解除单号协议守卫"
    );
    assert_eq!(synced.extra_str("proxy"), Some("http://198.51.100.3:8080"));
    assert_eq!(synced.extra_str("organization_id"), Some("org_new_2"));
}
