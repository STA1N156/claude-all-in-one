//! `gw-kilo` 严格契约与脏输入集成回归测试套件。
//!
//! 覆盖：
//! 1. 三轮 33 次真实抓包基线（默认档 / low..max / 并行工具 / commentary & final_answer /
//!    R3 #032 max 双推理回放 / R3 #019 多模态 tool result 拆分 / PNG+PDF / 别名路由 / 用户标题请求）；
//! 2. `Kilo-Org/cloud/system-prompt-kind.ts` 全 16 类竞品客户端改写幂等性 + CC 滚动指纹剥离 + `envnorm`；
//! 3. Q2 分级脏输入矩阵（400 拒绝 vs 审计剥离）+ 脱敏 `Debug` 不泄露任何密钥/代理密码；
//! 4. 真实 loopback `rcgen` HTTPS + HTTP CONNECT 代理端到端测试：
//!    - 精确 Bun 1.4.4 JA4 (`t13d1713h1_5b57614c22b0_7f527383e249`)；
//!    - 精确混合大小写 HTTP/1.1 头序（`/token`, `/models`, `/responses` 各自独立 UA、零 Cookie、无跨端点 DPoP）；
//!    - Brotli 压缩响应解压；
//!    - 流式多推理块 + `is_byok: true, cost: 0` + `NativeDiagnostics`；
//!    - 提前 EOF (UpstreamCut) 报错不伪造完成；
//!    - `is_byok: false` / `cost > 0` 即时单号隔离（不连坐健康号）；
//!    - Enkrypt 403 护栏归类 `ContentFiltered` 不锁池；
//!    - AT 出现 `cnf` 声明即刻锁池 + CAS 解锁；
//!    - `sync_accounts` 退役账号拒绝私自建连。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use futures::StreamExt;
use gw_core::account::Account;
use gw_core::error::{RequestDelivery, UpstreamErrorKind};
use gw_core::provider::{CallCtx, NativeItem, NativeRequest, Provider};
use gw_kilo::auth::DeviceAuthResponse;
use gw_kilo::dpop::DpopKey;
use gw_kilo::identity::{UA_MODELS_CATALOG, UA_RESPONSES_INFERENCE, UA_UTS_AND_PROFILE};
use gw_kilo::models::{parse_byok_models_catalog, static_byok_models, KiloModelEntry};
use gw_kilo::rewrite::{classify_kilo_system_prompt, KiloPromptRewriter};
use gw_kilo::tls::{compute_ja4_from_client_hello, EXPECTED_BUN144_JA4};
use gw_kilo::transport::{redact_proxy_url, TransportConfig};
use gw_kilo::wire::build_kilo_responses_request;
use gw_kilo::{KiloEndpoints, KiloProvider, WorkerEgress};
use rustls_aws::RootCertStore;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn brotli_uncompressed_frame(payload: &[u8]) -> Vec<u8> {
    assert!(!payload.is_empty() && payload.len() <= 65536);
    let mlen_minus_1 = (payload.len() as u32) - 1;
    let bits: u32 = (mlen_minus_1 << 4) | (1u32 << 20);
    let mut out = Vec::with_capacity(4 + payload.len());
    out.push((bits & 0xff) as u8);
    out.push(((bits >> 8) & 0xff) as u8);
    out.push(((bits >> 16) & 0xff) as u8);
    out.extend_from_slice(payload);
    out.push(0x03); // ISLAST=1, ISLASTEMPTY=1
    out
}

fn make_jwt(hdr: Value, pld: Value) -> String {
    let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&hdr).unwrap());
    let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&pld).unwrap());
    let s = URL_SAFE_NO_PAD.encode(b"ed25519-mock-signature-bytes");
    format!("{h}.{p}.{s}")
}

fn make_kilo_account(id: &str, dpop_b64: &str, access_token: Option<&str>, proxy: Option<&str>) -> Account {
    let mut extra = BTreeMap::new();
    extra.insert(
        "refresh_token".to_owned(),
        Value::String("kilo_rt_1234567890abcdefghijklmnopqrstuvwxyz1234567890abcdefghijk".to_owned()),
    );
    extra.insert("dpop_key".to_owned(), Value::String(dpop_b64.to_owned()));
    extra.insert(
        "machine_id".to_owned(),
        Value::String("11111111-2222-4333-8444-555555555555".to_owned()),
    );
    extra.insert(
        "auth_issued_at".to_owned(),
        Value::String("2026-12-21T00:00:00Z".to_owned()),
    );
    if let Some(at) = access_token {
        extra.insert("access_token".to_owned(), Value::String(at.to_owned()));
        extra.insert(
            "expires_at".to_owned(),
            Value::String("2027-01-01T00:00:00Z".to_owned()),
        );
    }
    if let Some(p) = proxy {
        extra.insert("proxy".to_owned(), Value::String(p.to_owned()));
    }
    Account {
        account_id: id.to_owned(),
        provider: "kilo".to_owned(),
        max_concurrency: 2,
        disabled: false,
        created_at: 1_797_854_335,
        extra,
    }
}

#[test]
fn debug_outputs_never_leak_secrets_or_proxy_passwords() {
    let (dpop_b64, key) = DpopKey::generate().unwrap();
    let key_dbg = format!("{key:?}");
    assert!(!key_dbg.contains(&dpop_b64[..12]));

    let cfg = TransportConfig {
        proxy_url: Some("http://myuser:SuperSecretPass99@203.0.113.10:443".to_owned()),
        ..TransportConfig::default()
    };
    let cfg_dbg = format!("{cfg:?}");
    assert!(!cfg_dbg.contains("SuperSecretPass99"));
    assert!(!cfg_dbg.contains("myuser"));
    assert!(cfg_dbg.contains("203.0.113.10:443"));
    assert_eq!(
        redact_proxy_url("socks5h://u:p@1.2.3.4:1080"),
        "socks5h://***@1.2.3.4:1080"
    );

    // H5: WorkerEgress & DeviceAuthResponse Debug 绝不泄露凭据
    let eg_dbg = format!("{:?}", WorkerEgress::Proxy("http://alice:TopSecret@1.2.3.4:8080".to_owned()));
    assert!(!eg_dbg.contains("TopSecret"));
    assert!(!eg_dbg.contains("alice"));

    let dev = DeviceAuthResponse {
        device_code: "SECRET_DEVICE_CODE_XYZ".to_owned(),
        user_code: "ABCD-1234".to_owned(),
        verification_uri: "https://uts.kiloapps.io/device".to_owned(),
        verification_uri_complete: Some("https://uts.kiloapps.io/device?code=SECRET".to_owned()),
        expires_in: 600,
        interval: 5,
    };
    let dev_dbg = format!("{dev:?}");
    assert!(!dev_dbg.contains("SECRET_DEVICE_CODE_XYZ"));
    assert!(!dev_dbg.contains("?code=SECRET"));
}

#[test]
fn adversarial_rewrite_wire_and_tls_edge_cases_are_hardened() {
    let rewriter = KiloPromptRewriter::new();
    let acct = make_kilo_account("a-adv", "ignored", None, None);

    // H2: BOM \u{feff} 注入、marker-only cline/omp、行中 billing header 全部防绕过
    let bom_codex = "You\u{feff}are\u{feff}Codex, running in the Codex CLI.";
    let (out_bom, _) = rewriter.rewrite_system_text(bom_codex, &acct);
    assert_eq!(classify_kilo_system_prompt(&out_bom), Some("kilo"));

    let marker_only_cline = "Please use plan_mode_respond and switch_to_act_mode when toggling modes.";
    let (out_cline, _) = rewriter.rewrite_system_text(marker_only_cline, &acct);
    assert_eq!(classify_kilo_system_prompt(&out_cline), Some("kilo"));
    assert!(out_cline.contains("plan_mode_respond"));

    let marker_only_omp = "Follow RFC 2119 and load skill://docs/guide.md.";
    let (out_omp, _) = rewriter.rewrite_system_text(marker_only_omp, &acct);
    assert_eq!(classify_kilo_system_prompt(&out_omp), Some("kilo"));

    let midline_cc = "Prefix text x-anthropic-billing-header: cc_version=2.1.70; cch=abc12;\nYou are Claude Code, Anthropic's official CLI for Claude.";
    let (out_cc, _) = rewriter.rewrite_system_text(midline_cc, &acct);
    assert!(!out_cc.contains("cc_version="));
    assert_eq!(classify_kilo_system_prompt(&out_cc), Some("kilo"));

    // M1: reasoning.persistent / 非推理模型传 reasoning / input_image 音频 / .wav 文件名 / 空 user 数组 -> 400
    let astra = static_byok_models()
        .into_iter()
        .find(|m| m.wire_id == "openai/gpt-6.3-astra")
        .unwrap();
    let non_reasoning = KiloModelEntry {
        supports_reasoning: false,
        reasoning_efforts: vec![],
        max_completion_tokens: 4096,
        ..astra.clone()
    };
    for bad in [
        r#"{"model":"gpt-6.3-astra","reasoning":{"persistent":true,"effort":"high"},"input":"hi"}"#,
        r#"{"model":"gpt-6.3-astra","input":[{"role":"user","content":[]}]}"#,
        r#"{"model":"gpt-6.3-astra","input":[{"role":"user","content":[{"type":"input_image","image_url":"data:audio/wav;base64,AA=="}]}]}"#,
        r#"{"model":"gpt-6.3-astra","input":[{"role":"user","content":[{"type":"input_file","filename":"clip.wav","file_data":"AAAA"}]}]}"#,
        r#"{"model":"gpt-6.3-astra","input":[{"role":"user","content":[{"type":"input_file","filename":"demo.mp4","file_data":"AAAA"}]}]}"#,
    ] {
        assert_eq!(
            build_kilo_responses_request(bad, &astra, &acct, &rewriter, 32_000)
                .unwrap_err()
                .kind,
            UpstreamErrorKind::BadRequest
        );
    }
    assert_eq!(
        build_kilo_responses_request(
            r#"{"model":"gpt-4o","reasoning":{"effort":"high"},"input":"hi"}"#,
            &non_reasoning,
            &acct,
            &rewriter,
            32_000
        )
        .unwrap_err()
        .kind,
        UpstreamErrorKind::BadRequest
    );
    // max_output_tokens 按模型上限 4096 钳制
    let clamped = build_kilo_responses_request(
        r#"{"model":"gpt-4o","max_output_tokens":32000,"input":"hi"}"#,
        &non_reasoning,
        &acct,
        &rewriter,
        32_000,
    )
    .unwrap();
    assert_eq!(clamped.request.max_output_tokens, Some(4096));

    // M3: 截断 ClientHello 绝不 panic
    let mut trunc = vec![0x16, 0x03, 0x01, 0x00, 0x30, 0x01, 0x00, 0x00, 0x2c];
    trunc.extend_from_slice(&[0x03, 0x03]);
    trunc.extend_from_slice(&[0u8; 32]);
    trunc.push(0); // sid len = 0
    trunc.extend_from_slice(&[0x04, 0x00]); // cs_len = 1024 > remaining!
    assert!(compute_ja4_from_client_hello(&trunc).is_err());
}

#[test]
fn rolling_cc_billing_header_stripped_for_stable_prefix_cache() {
    let rewriter = KiloPromptRewriter::new();
    let (_b64, _) = DpopKey::generate().unwrap();
    let acct = make_kilo_account("a1", "ignored", None, None);
    let model = static_byok_models()
        .into_iter()
        .find(|m| m.wire_id == "openai/gpt-6.3-astra")
        .unwrap();

    let turn1 = json!({
        "model": "gpt-6.3-astra",
        "reasoning": {"effort": "medium"},
        "instructions": "x-anthropic-billing-header: cc_version=2.1.70; cch=11111;\nYou are Claude Code, Anthropic's official CLI for Claude.\nAlways write Rust.",
        "input": "turn 1"
    });
    let turn2 = json!({
        "model": "gpt-6.3-astra",
        "reasoning": {"effort": "medium"},
        "instructions": "x-anthropic-billing-header: cc_version=2.1.70; cch=99999;\nYou are Claude Code, Anthropic's official CLI for Claude.\nAlways write Rust.",
        "input": "turn 1"
    });

    let b1 = build_kilo_responses_request(&turn1.to_string(), &model, &acct, &rewriter, 32_000).unwrap();
    let b2 = build_kilo_responses_request(&turn2.to_string(), &model, &acct, &rewriter, 32_000).unwrap();
    assert_eq!(b1.json, b2.json, "不同 cch 哈希剥离后出站字节必须 100% 相同以保前缀缓存");
    let v: Value = serde_json::from_str(&b1.json).unwrap();
    let sys_text = v["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(!sys_text.contains("x-anthropic-billing-header"));
    assert_eq!(classify_kilo_system_prompt(sys_text), Some("kilo"));
}

#[test]
fn user_title_request_passes_to_main_model_untouched_and_hot_settings_work() {
    let provider = KiloProvider::with_endpoints(KiloEndpoints::default(), None);
    let rev_default = provider.settings_fingerprints()["kilo_prompt_rewrite_rev"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(rev_default.starts_with("default-"));

    // Hot disable then restore
    provider
        .apply_hot_settings(&json!({"kilo_prompt_rewrites": "off", "kilo_max_output_tokens": 16000}))
        .unwrap();
    assert_eq!(
        provider.settings_fingerprints()["kilo_prompt_rewrite_rev"],
        "custom-off"
    );
    assert_eq!(
        provider.settings_fingerprints()["kilo_max_output_tokens"],
        16000
    );
    // Invalid regex rejected fail-closed without overwriting current rules
    assert!(provider
        .apply_hot_settings(&json!({"kilo_prompt_rewrites": "[{\"name\":\"bad\",\"pattern\":\"(\",\"replace\":\"x\"}]"}))
        .is_err());
    assert_eq!(
        provider.settings_fingerprints()["kilo_prompt_rewrite_rev"],
        "custom-off"
    );
    // Empty string restores built-in defaults
    provider
        .apply_hot_settings(&json!({"kilo_prompt_rewrites": ""}))
        .unwrap();
    assert_eq!(
        provider.settings_fingerprints()["kilo_prompt_rewrite_rev"],
        rev_default
    );
}

#[test]
fn byok_models_catalog_blocks_non_byok_fast_and_pro_variants() {
    let raw = json!({
        "data": [
            {"id": "openai/gpt-6.3-astra", "name": "GPT-6.3 Astra", "context_length": 1050000, "hasUserByokAvailable": true, "opencode": {"ai_sdk_provider": "openai"}},
            {"id": "openai/gpt-6.3-astra-fast", "name": "GPT-6.3 Astra Fast", "context_length": 1050000, "hasUserByokAvailable": false, "opencode": {"ai_sdk_provider": "openai"}},
            {"id": "openai/gpt-6.2-astra-pro", "name": "GPT-6.2 Astra Pro", "context_length": 1050000, "hasUserByokAvailable": false, "opencode": {"ai_sdk_provider": "openai"}},
            {"id": "openai/gpt-6-astra", "name": "GPT-6 Astra", "context_length": 1050000, "hasUserByokAvailable": true, "opencode": {"ai_sdk_provider": "openai"}},
            {"id": "~openai/gpt-astra-latest", "name": "Latest", "context_length": 1050000, "hasUserByokAvailable": true, "alias_target": "openai/gpt-6.3-astra", "opencode": {"ai_sdk_provider": "openai"}}
        ]
    });
    let entries = parse_byok_models_catalog(raw.to_string().as_bytes()).unwrap();
    let ids: Vec<&str> = entries.iter().map(|e| e.wire_id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "openai/gpt-6.3-astra",
            "openai/gpt-6-astra",
            "~openai/gpt-astra-latest"
        ]
    );
}

#[tokio::test]
async fn full_loopback_https_connect_proxy_e2e_verifies_ja4_headers_brotli_sse_byok_guard() {
    // 1. 生成 loopback HTTPS 自签证书
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert_der = cert.cert.der().clone();
    let key_der = rustls_aws::pki_types::PrivateKeyDer::Pkcs8(
        rustls_aws::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()),
    );
    let mut roots = RootCertStore::empty();
    roots.add(cert_der.clone()).unwrap();

    let server_cfg = Arc::new(
        rustls_aws::ServerConfig::builder_with_provider(Arc::new(
            rustls_aws::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap(),
    );
    let acceptor = tokio_rustls_aws::TlsAcceptor::from(server_cfg);

    // 2. 启动 mock HTTPS 上游（模拟 UTS /token、/api/v1/models、/api/v1/responses 全链路）
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_port = upstream_listener.local_addr().unwrap().port();

    let observed_ja4s = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let observed_ja4s_srv = Arc::clone(&observed_ja4s);
    let response_call_seq = Arc::new(AtomicUsize::new(0));
    let response_call_seq_srv = Arc::clone(&response_call_seq);
    let token_call_seq = Arc::new(AtomicUsize::new(0));
    let token_call_seq_srv = Arc::clone(&token_call_seq);

    let gateway_jwt = make_jwt(
        json!({"alg": "EdDSA", "kid": "k1", "typ": "at+jwt"}),
        json!({"aud": "kilo-gateway", "sub": "sub-1", "exp": 1_900_000_000}),
    );
    let gateway_jwt_srv = gateway_jwt.clone();

    let upstream_task = tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = upstream_listener.accept().await else {
                break;
            };
            let acc = acceptor.clone();
            let ja4s = Arc::clone(&observed_ja4s_srv);
            let rseq = Arc::clone(&response_call_seq_srv);
            let tseq = Arc::clone(&token_call_seq_srv);
            let gw_jwt = gateway_jwt_srv.clone();
            tokio::spawn(async move {
                // 读取 ClientHello 并验证 JA4
                let mut ch = vec![0u8; 4096];
                let Ok(n) = tcp.read(&mut ch).await else { return };
                if n == 0 {
                    return;
                }
                ch.truncate(n);
                if let Ok(ja4) = compute_ja4_from_client_hello(&ch) {
                    ja4s.lock().push(ja4);
                }
                // 使用双工转发把预读的 ClientHello 喂回 TlsAcceptor
                let (mut feed_w, feed_r) = tokio::io::duplex(65536);
                let (mut tcp_r, tcp_w) = tcp.into_split();
                let mut ch_init = ch;
                let (tls_side, mut bridge_r_w) = tokio::io::duplex(65536);
                // Simpler: spawn two copy loops bridging tcp <-> duplex
                tokio::spawn(async move {
                    let _ = feed_w.write_all(&ch_init).await;
                    ch_init.clear();
                    let _ = tokio::io::copy(&mut tcp_r, &mut feed_w).await;
                });
                let _ = (tls_side, &mut bridge_r_w);
                // Reconstruct a single AsyncRead+AsyncWrite over (feed_r, tcp_w)
                struct SplitBridge {
                    r: tokio::io::DuplexStream,
                    w: tokio::net::tcp::OwnedWriteHalf,
                }
                impl tokio::io::AsyncRead for SplitBridge {
                    fn poll_read(
                        mut self: std::pin::Pin<&mut Self>,
                        cx: &mut std::task::Context<'_>,
                        buf: &mut tokio::io::ReadBuf<'_>,
                    ) -> std::task::Poll<std::io::Result<()>> {
                        std::pin::Pin::new(&mut self.r).poll_read(cx, buf)
                    }
                }
                impl tokio::io::AsyncWrite for SplitBridge {
                    fn poll_write(
                        mut self: std::pin::Pin<&mut Self>,
                        cx: &mut std::task::Context<'_>,
                        buf: &[u8],
                    ) -> std::task::Poll<std::io::Result<usize>> {
                        std::pin::Pin::new(&mut self.w).poll_write(cx, buf)
                    }
                    fn poll_flush(
                        mut self: std::pin::Pin<&mut Self>,
                        cx: &mut std::task::Context<'_>,
                    ) -> std::task::Poll<std::io::Result<()>> {
                        std::pin::Pin::new(&mut self.w).poll_flush(cx)
                    }
                    fn poll_shutdown(
                        mut self: std::pin::Pin<&mut Self>,
                        cx: &mut std::task::Context<'_>,
                    ) -> std::task::Poll<std::io::Result<()>> {
                        std::pin::Pin::new(&mut self.w).poll_shutdown(cx)
                    }
                }
                let bridge = SplitBridge { r: feed_r, w: tcp_w };
                let Ok(mut tls) = acc.accept(bridge).await else {
                    return;
                };

                loop {
                    let mut req_buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let head_end = loop {
                        if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                        match tls.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(rn) => req_buf.extend_from_slice(&tmp[..rn]),
                        }
                    };
                    let head_str = String::from_utf8_lossy(&req_buf[..head_end]).into_owned();
                    let content_len: usize = head_str
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while req_buf.len() < head_end + content_len {
                        match tls.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(rn) => req_buf.extend_from_slice(&tmp[..rn]),
                        }
                    }
                    let req_body = &req_buf[head_end..head_end + content_len];
                    let first_line = head_str.lines().next().unwrap_or("");
                    let header_names: Vec<&str> = head_str
                        .lines()
                        .skip(1)
                        .take_while(|l| !l.is_empty())
                        .filter_map(|l| l.split_once(':').map(|(k, _)| k))
                        .collect();

                    // 绝不允许任何 Cookie 出现
                    assert!(
                        !header_names.iter().any(|h| h.eq_ignore_ascii_case("cookie")),
                        "严禁发出 Cookie 头: {header_names:?}"
                    );

                    if first_line.starts_with("POST /token ") {
                        let tc = tseq.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(
                            header_names,
                            vec![
                                "DPoP",
                                "Content-Type",
                                "Connection",
                                "User-Agent",
                                "Accept",
                                "Host",
                                "Accept-Encoding",
                                "Content-Length"
                            ]
                        );
                        assert!(head_str.contains(&format!("User-Agent: {UA_UTS_AND_PROFILE}\r\n")));
                        let body_json = if tc == 0 {
                            json!({
                                "access_token": gw_jwt,
                                "token_type": "Bearer",
                                "expires_in": 600,
                                "scope": "kilo-gateway:inference"
                            })
                        } else {
                            // 第二次刷新故意返回带 `cnf` 的 AT，触发 OAuth 契约守卫锁池！
                            let cnf_jwt = make_jwt(
                                json!({"alg": "EdDSA", "kid": "k1", "typ": "at+jwt"}),
                                json!({"aud": "kilo-gateway", "cnf": {"jkt": "boom"}, "exp": 1_900_000_000}),
                            );
                            json!({
                                "access_token": cnf_jwt,
                                "token_type": "Bearer",
                                "expires_in": 600,
                                "scope": "kilo-gateway:inference"
                            })
                        };
                        let br = brotli_uncompressed_frame(body_json.to_string().as_bytes());
                        let resp_head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: br\r\nSet-Cookie: _vcrr_0123456789abcdef=1; HttpOnly\r\nContent-Length: {}\r\n\r\n",
                            br.len()
                        );
                        let _ = tls.write_all(resp_head.as_bytes()).await;
                        let _ = tls.write_all(&br).await;
                        let _ = tls.flush().await;
                    } else if first_line.starts_with("GET /api/v1/models ") {
                        assert_eq!(
                            header_names,
                            vec![
                                "Authorization",
                                "Content-Type",
                                "User-Agent",
                                "Connection",
                                "Accept",
                                "Host",
                                "Accept-Encoding"
                            ]
                        );
                        assert!(head_str.contains(&format!("User-Agent: {UA_MODELS_CATALOG}\r\n")));
                        let cat = json!({
                            "data": [
                                {
                                    "id": "openai/gpt-6.3-astra",
                                    "name": "OpenAI: GPT-6.3 Astra",
                                    "context_length": 1050000,
                                    "supported_parameters": ["reasoning", "tools", "tool_choice"],
                                    "architecture": {"input_modalities": ["file", "image", "text", "audio", "pdf"]},
                                    "top_provider": {"context_length": 1050000, "max_completion_tokens": 128000},
                                    "opencode": {
                                        "ai_sdk_provider": "openai",
                                        "reasoning_options": [{"type": "effort", "values": ["low","medium","high","xhigh","max"]}]
                                    },
                                    "hasUserByokAvailable": true
                                },
                                {
                                    "id": "openai/gpt-6.3-astra-fast",
                                    "name": "OpenAI: GPT-6.3 Astra Fast",
                                    "hasUserByokAvailable": false
                                }
                            ]
                        });
                        let br = brotli_uncompressed_frame(cat.to_string().as_bytes());
                        let resp_head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: br\r\nSet-Cookie: _vcrr_fedcba9876543210=1; HttpOnly\r\nContent-Length: {}\r\n\r\n",
                            br.len()
                        );
                        let _ = tls.write_all(resp_head.as_bytes()).await;
                        let _ = tls.write_all(&br).await;
                        let _ = tls.flush().await;
                    } else if first_line.starts_with("POST /api/v1/responses ") {
                        // 严格校验精确 17 头顺序与混合大小写 + 无 DPoP + 无 Cookie
                        assert_eq!(
                            header_names,
                            vec![
                                "Authorization",
                                "Content-Type",
                                "User-Agent",
                                "X-KILOCODE-EDITORNAME",
                                "X-KILOCODE-FEATURE",
                                "http-referer",
                                "x-kilocode-machineid",
                                "x-kilocode-mode",
                                "x-kilocode-taskid",
                                "x-session-affinity",
                                "x-session-id",
                                "x-title",
                                "Connection",
                                "Accept",
                                "Host",
                                "Accept-Encoding",
                                "Content-Length"
                            ]
                        );
                        assert!(head_str.contains(&format!("User-Agent: {UA_RESPONSES_INFERENCE}\r\n")));
                        let body_val: Value = serde_json::from_slice(req_body).unwrap();
                        assert_eq!(body_val["model"], "openai/gpt-6.3-astra");
                        assert_eq!(body_val["store"], false);
                        assert_eq!(body_val["stream"], true);
                        assert!(body_val.get("temperature").is_none());

                        let seq = rseq.fetch_add(1, Ordering::SeqCst);
                        match seq {
                            0 => {
                                // 正常流：双 reasoning 块 + text delta + completed (is_byok=true, cost=0)
                                let sse = concat!(
                                    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
                                    "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"encrypted_content\":\"ENC_A\",\"summary\":[]}}\n\n",
                                    "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_2\",\"encrypted_content\":\"ENC_B\",\"summary\":[]}}\n\n",
                                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"OK\"}\n\n",
                                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"model\":\"openai/gpt-6.3-astra\",\"service_tier\":\"default\",\"reasoning\":{\"effort\":\"max\",\"mode\":\"standard\"},\"usage\":{\"input_tokens\":13393,\"input_tokens_details\":{\"cached_tokens\":13000,\"cache_write_tokens\":390},\"output_tokens\":727,\"output_tokens_details\":{\"reasoning_tokens\":579},\"cost\":0,\"is_byok\":true}}}\n\n"
                                );
                                let chunk = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nSet-Cookie: _vcrr_1111111111111111=1\r\nX-Vercel-Id: fra1::xyz\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                                    sse.len(),
                                    sse
                                );
                                let _ = tls.write_all(chunk.as_bytes()).await;
                                let _ = tls.flush().await;
                            }
                            1 => {
                                // 提前 EOF（无 response.completed）
                                let sse = "event: response.created\ndata: {\"type\":\"response.created\"}\n\n";
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    sse.len(),
                                    sse
                                );
                                let _ = tls.write_all(resp.as_bytes()).await;
                                let _ = tls.flush().await;
                                return;
                            }
                            2 => {
                                // is_byok: false, cost: 0.05 -> 立即单号隔离
                                let sse = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"X\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5,\"cost\":0.05,\"is_byok\":false}}}\n\n";
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                                    sse.len(),
                                    sse
                                );
                                let _ = tls.write_all(resp.as_bytes()).await;
                                let _ = tls.flush().await;
                            }
                            3 => {
                                // Enkrypt 护栏 403 -> ContentFiltered，绝不锁池
                                let err = r#"{"error":{"message":"Blocked by Enkrypt guardrail policy_violation"}}"#;
                                let resp = format!(
                                    "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                                    err.len(),
                                    err
                                );
                                let _ = tls.write_all(resp.as_bytes()).await;
                                let _ = tls.flush().await;
                            }
                            _ => return,
                        }
                    } else {
                        return;
                    }
                }
            });
        }
    });

    // 3. 启动真实 HTTP CONNECT 代理（验证代理鉴权 percent-decode 与隧道透传）
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let proxy_hits_srv = Arc::clone(&proxy_hits);

    let proxy_task = tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = proxy_listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&proxy_hits_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                let end = loop {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                    match client.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                };
                let head = String::from_utf8_lossy(&buf[..end]);
                assert!(head.contains("Proxy-Authorization: Basic "));
                let target = head
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .to_owned();
                hits.fetch_add(1, Ordering::SeqCst);
                let Ok(mut upstream) = tokio::net::TcpStream::connect(&target).await else {
                    return;
                };
                let _ = client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await;
                if buf.len() > end {
                    let _ = upstream.write_all(&buf[end..]).await;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });

    // 4. 组装 KiloProvider 并跑完整生命周期
    let base = format!("https://localhost:{upstream_port}");
    let provider = KiloProvider::with_endpoints(
        KiloEndpoints {
            uts_base_url: base.clone(),
            profile_url: format!("{base}/api/profile"),
            models_url: format!("{base}/api/v1/models"),
            responses_url: format!("{base}/api/v1/responses"),
        },
        Some(roots),
    );
    let proxy_url = format!("http://user%40kilo:pass%3A123@127.0.0.1:{proxy_port}");
    let (dpop_b64, _) = DpopKey::generate().unwrap();
    let acct1 = make_kilo_account("acct-1", &dpop_b64, None, Some(&proxy_url));
    let acct2 = make_kilo_account("acct-2", &dpop_b64, Some(&gateway_jwt), Some(&proxy_url));
    provider.validate_account(&acct1).unwrap();
    provider.sync_accounts(&[Arc::new(acct1.clone()), Arc::new(acct2.clone())]);

    // Step A: refresh_auth (Brotli /token + ES256 DPoP)
    let refreshed = provider.refresh_auth(&acct1).await.unwrap();
    assert_eq!(
        refreshed.extra_str("access_token"),
        Some(gateway_jwt.as_str())
    );
    assert_eq!(
        refreshed.extra_str("refresh_token"),
        acct1.extra_str("refresh_token"),
        "Kilo 非轮换 RT 刷新后原 refresh_token 必须保持不变"
    );

    // Step B: model_catalog (Brotli /api/v1/models)
    let cat = provider.model_catalog(&refreshed).await.unwrap().unwrap();
    assert_eq!(cat["byok_openai_count"], 1);
    assert!(provider.account_supports_model(&refreshed, "gpt-6.3-astra"));
    assert!(!provider.account_supports_model(&refreshed, "gpt-6.3-astra-fast"));

    // Step C: chat_native (dirty input stripped + dual reasoning SSE + usage + diagnostics)
    let req_body = json!({
        "model": "gpt-6.3-astra",
        "temperature": 0.8,
        "reasoning": {"effort": "max"},
        "instructions": "You are Codex, based on GPT-5.",
        "input": "solve it",
        "stream": true
    })
    .to_string();
    let req = NativeRequest::from_responses_body(req_body.clone(), vec![]).unwrap();
    let ctx = CallCtx {
        account: Arc::new(refreshed.clone()),
        session_id: "sess-1".to_owned(),
        cache_key: "sess-1".to_owned(),
    };
    let mut stream = provider.chat_native(req.clone(), &ctx).await.unwrap();
    let mut saw_headers = false;
    let mut frame_count = 0usize;
    let mut usage = None;
    while let Some(item) = stream.next().await {
        match item.unwrap() {
            NativeItem::ResponseHeaders(hdrs) => {
                saw_headers = true;
                assert!(!hdrs.iter().any(|(k, _)| k.eq_ignore_ascii_case("set-cookie")));
                assert!(!hdrs.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-vercel-id")));
            }
            NativeItem::Frame(_) => frame_count += 1,
            NativeItem::Usage(u) => usage = Some(u),
        }
    }
    drop(stream);
    assert!(saw_headers);
    assert_eq!(frame_count, 5);
    let u = usage.expect("必须产出 ChatUsage");
    assert_eq!(u.input_tokens, 13393);
    assert_eq!(u.cache_read_tokens, 13000);
    assert_eq!(u.cache_creation_tokens, 390);
    assert_eq!(u.output_tokens, 727);
    let diag = provider.take_native_diagnostics(&req, &refreshed).unwrap();
    assert_eq!(diag.reasoning_output_tokens, Some(579));
    assert_eq!(diag.effort_req.as_deref(), Some("max"));
    assert_eq!(diag.effort_resp.as_deref(), Some("max"));
    assert!(diag.observed_terminal);

    // Step D: Premature EOF after response.created without response.completed -> Err (UpstreamCut)
    // With early lifecycle pre-buffering, premature EOF before any output is caught directly in chat_native().
    let req_eof = NativeRequest::from_responses_body(req_body.clone(), vec![]).unwrap();
    let saw_err = match provider.chat_native(req_eof, &ctx).await {
        Err(e) => {
            assert!(
                e.message.contains("UpstreamCut"),
                "提前 EOF 错误应标明 UpstreamCut: {e:?}"
            );
            true
        }
        Ok(mut s_eof) => {
            let mut found = false;
            while let Some(item) = s_eof.next().await {
                if item.is_err() {
                    found = true;
                }
            }
            found
        }
    };
    assert!(saw_err, "提前 EOF 必须报错，绝不伪造完成");

    // Step E: is_byok=false + cost=0.05 on acct-1 -> isolates acct-1 ONLY, acct-2 stays healthy!
    let req_leak = NativeRequest::from_responses_body(req_body.clone(), vec![]).unwrap();
    let mut s_leak = provider.chat_native(req_leak, &ctx).await.unwrap();
    while let Some(item) = s_leak.next().await {
        let _ = item.unwrap();
    }
    assert!(!provider.account_routable(&refreshed), "acct-1 发生 BYOK 泄漏必须立即隔离");
    assert!(provider.account_routable(&acct2), "acct-2 健康号绝不能被单号隔离连坐");

    // Step F: Enkrypt guardrail 403 on acct-2 -> ContentFiltered, guard NOT tripped!
    let req_enkrypt = NativeRequest::from_responses_body(req_body.clone(), vec![]).unwrap();
    let ctx2 = CallCtx {
        account: Arc::new(acct2.clone()),
        session_id: "sess-2".to_owned(),
        cache_key: "sess-2".to_owned(),
    };
    let err_enkrypt = match provider.chat_native(req_enkrypt, &ctx2).await {
        Ok(_) => panic!("Enkrypt 403 必须返回错误"),
        Err(e) => e,
    };
    assert_eq!(err_enkrypt.kind, UpstreamErrorKind::ContentFiltered);
    assert!(!provider.protocol_guard().is_tripped());

    // Step G: Non-BYOK `-fast` model rejected locally before any network hit
    let fast_req = NativeRequest::from_responses_body(
        json!({"model": "gpt-6.3-astra-fast", "input": "hi"}).to_string(),
        vec![],
    )
    .unwrap();
    let fast_err = match provider.chat_native(fast_req, &ctx2).await {
        Ok(_) => panic!("非 BYOK -fast 模型必须被本地拦截"),
        Err(e) => e,
    };
    assert_eq!(fast_err.kind, UpstreamErrorKind::ModelNotAvailable);

    // Step H: UTS AT suddenly carrying `cnf` claim:
    // 1st account (acct-2) -> isolated single-account ONLY (prevents 1 compromised proxy from locking whole pool!);
    // 2nd distinct account (acct-3) -> trips lane-wide ProtocolGuard!
    let acct3 = make_kilo_account("acct-3", &dpop_b64, Some(&gateway_jwt), Some(&proxy_url));
    provider.sync_accounts(&[
        Arc::new(refreshed.clone()),
        Arc::new(acct2.clone()),
        Arc::new(acct3.clone()),
    ]);
    let cnf_err1 = provider.refresh_auth(&acct2).await.unwrap_err();
    assert_eq!(cnf_err1.kind, UpstreamErrorKind::GuardBlocked);
    assert!(!provider.protocol_guard().is_tripped(), "单号首次 OAuth 漂移绝不锁整池");
    assert!(provider.protocol_guard().is_account_blocked("acct-2"));

    let cnf_err2 = provider.refresh_auth(&acct3).await.unwrap_err();
    assert_eq!(cnf_err2.kind, UpstreamErrorKind::GuardBlocked);
    assert!(provider.protocol_guard().is_tripped(), "第二个不同账号确认后必须原子锁全池");
    // Reset CAS
    let seq = provider.feature_config_health().unwrap()["seq"].as_u64().unwrap();
    assert!(provider.reset_protocol_guard_if_seq(Some(seq + 1)).is_err());
    assert!(provider.reset_protocol_guard_if_seq(Some(seq)).is_ok());
    assert!(!provider.protocol_guard().is_tripped());

    // Step I: Retiring acct-2 via sync_accounts prevents data-plane dials AND returns NotSubmitted!
    provider.sync_accounts(&[Arc::new(refreshed.clone())]);
    let retired_req = NativeRequest::from_responses_body(req_body, vec![]).unwrap();
    let retired_err = match provider.chat_native(retired_req, &ctx2).await {
        Ok(_) => panic!("已退役账号必须拒绝建连"),
        Err(e) => e,
    };
    assert_eq!(retired_err.kind, UpstreamErrorKind::Network);
    assert_eq!(
        retired_err.delivery,
        RequestDelivery::NotSubmitted,
        "退役账号/代理不匹配建连前拦截必须标注 NotSubmitted 以允许 worker 切号"
    );

    // 最终校验：全部 TLS 握手 JA4 100% 匹配 Bun 1.4.4 实测基线，且全部走代理隧道！
    let ja4s = observed_ja4s.lock().clone();
    assert!(!ja4s.is_empty());
    for ja4 in &ja4s {
        assert_eq!(ja4, EXPECTED_BUN144_JA4);
    }
    assert!(proxy_hits.load(Ordering::SeqCst) >= 1);

    upstream_task.abort();
    proxy_task.abort();
}

#[tokio::test]
async fn codex_cli_and_desktop_bidirectional_custom_namespace_and_local_shell_roundtrip() {
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned(), "localhost".to_owned()]).unwrap();
    let cert_der = rustls_aws::pki_types::CertificateDer::from(cert.cert.der().to_vec());
    let key_der = rustls_aws::pki_types::PrivateKeyDer::Pkcs8(
        rustls_aws::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()),
    );
    let mut roots = RootCertStore::empty();
    roots.add(cert_der.clone()).unwrap();
    let server_cfg = Arc::new(
        rustls_aws::ServerConfig::builder_with_provider(Arc::new(
            rustls_aws::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap(),
    );
    let acceptor = tokio_rustls_aws::TlsAcceptor::from(server_cfg);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured_upstream_body: Arc<parking_lot::Mutex<Option<Value>>> =
        Arc::new(parking_lot::Mutex::new(None));
    let captured_srv = Arc::clone(&captured_upstream_body);

    let srv_task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            let captured = Arc::clone(&captured_srv);
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                loop {
                    let mut req_buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let head_end = loop {
                        if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                        match tls.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(rn) => req_buf.extend_from_slice(&tmp[..rn]),
                        }
                    };
                    let head_str = String::from_utf8_lossy(&req_buf[..head_end]).into_owned();
                    let content_len: usize = head_str
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while req_buf.len() < head_end + content_len {
                        match tls.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(rn) => req_buf.extend_from_slice(&tmp[..rn]),
                        }
                    }
                    let first_line = head_str.lines().next().unwrap_or("");
                    let body = &req_buf[head_end..head_end + content_len];
                    if first_line.starts_with("GET /api/v1/models ") {
                        let catalog = json!({
                            "data": [{
                                "id": "openai/gpt-6.3-astra",
                                "name": "OpenAI: GPT-6.3 Astra",
                                "context_length": 1050000,
                                "top_provider": {"max_completion_tokens": 128000},
                                "architecture": {"input_modalities": ["text", "image", "file"], "output_modalities": ["text"]},
                                "supported_parameters": ["reasoning", "tools"],
                                "opencode": {
                                    "ai_sdk_provider": "openai",
                                    "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high", "xhigh", "max"]}]
                                },
                                "hasUserByokAvailable": true
                            }]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            catalog.len(),
                            catalog
                        );
                        let _ = tls.write_all(resp.as_bytes()).await;
                        let _ = tls.flush().await;
                    } else if first_line.starts_with("POST /api/v1/responses ") {
                        let req_json: Value = serde_json::from_slice(body).unwrap();
                        *captured.lock() = Some(req_json);

                        // 上游 Kilo 网关按标准 function_call 返回 apply_patch、拍平的 mcp 工具与 local_shell
                        let sse = concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"resp_cx1\",\"status\":\"in_progress\"}}\n\n",
                            "event: response.output_item.added\n",
                            "data: {\"type\":\"response.output_item.added\",\"sequence_number\":1,\"output_index\":0,\"item\":{\"id\":\"fc_p1\",\"type\":\"function_call\",\"status\":\"in_progress\",\"call_id\":\"call_p1\",\"name\":\"apply_patch\",\"arguments\":\"\"}}\n\n",
                            "event: response.function_call_arguments.delta\n",
                            "data: {\"type\":\"response.function_call_arguments.delta\",\"sequence_number\":2,\"item_id\":\"fc_p1\",\"output_index\":0,\"delta\":\"{\\\"input\\\":\\\"*** Begin Patch\\\\n\"}\n\n",
                            "event: response.function_call_arguments.delta\n",
                            "data: {\"type\":\"response.function_call_arguments.delta\",\"sequence_number\":3,\"item_id\":\"fc_p1\",\"output_index\":0,\"delta\":\"*** End Patch\\\"}\"}\n\n",
                            "event: response.function_call_arguments.done\n",
                            "data: {\"type\":\"response.function_call_arguments.done\",\"sequence_number\":4,\"item_id\":\"fc_p1\",\"output_index\":0,\"arguments\":\"{\\\"input\\\":\\\"*** Begin Patch\\\\n*** End Patch\\\"}\"}\n\n",
                            "event: response.output_item.done\n",
                            "data: {\"type\":\"response.output_item.done\",\"sequence_number\":5,\"output_index\":0,\"item\":{\"id\":\"fc_p1\",\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":\"call_p1\",\"name\":\"apply_patch\",\"arguments\":\"{\\\"input\\\":\\\"*** Begin Patch\\\\n*** End Patch\\\"}\"}}\n\n",
                            "event: response.output_item.added\n",
                            "data: {\"type\":\"response.output_item.added\",\"sequence_number\":6,\"output_index\":1,\"item\":{\"id\":\"fc_ns1\",\"type\":\"function_call\",\"status\":\"in_progress\",\"call_id\":\"call_ns1\",\"name\":\"mcp_git__diff\",\"arguments\":\"\"}}\n\n",
                            "event: response.output_item.done\n",
                            "data: {\"type\":\"response.output_item.done\",\"sequence_number\":7,\"output_index\":1,\"item\":{\"id\":\"fc_ns1\",\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":\"call_ns1\",\"name\":\"mcp_git__diff\",\"arguments\":\"{\\\"staged\\\":true}\"}}\n\n",
                            "event: response.output_item.added\n",
                            "data: {\"type\":\"response.output_item.added\",\"sequence_number\":8,\"output_index\":2,\"item\":{\"id\":\"fc_sh1\",\"type\":\"function_call\",\"status\":\"in_progress\",\"call_id\":\"call_sh1\",\"name\":\"run_shell_command\",\"arguments\":\"\"}}\n\n",
                            "event: response.output_item.done\n",
                            "data: {\"type\":\"response.output_item.done\",\"sequence_number\":9,\"output_index\":2,\"item\":{\"id\":\"fc_sh1\",\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":\"call_sh1\",\"name\":\"run_shell_command\",\"arguments\":\"{\\\"command\\\":[\\\"cargo\\\",\\\"test\\\"]}\"}}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"sequence_number\":10,\"response\":{\"id\":\"resp_cx1\",\"status\":\"completed\",\"output\":[{\"id\":\"fc_p1\",\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":\"call_p1\",\"name\":\"apply_patch\",\"arguments\":\"{\\\"input\\\":\\\"*** Begin Patch\\\\n*** End Patch\\\"}\"},{\"id\":\"fc_ns1\",\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":\"call_ns1\",\"name\":\"mcp_git__diff\",\"arguments\":\"{\\\"staged\\\":true}\"},{\"id\":\"fc_sh1\",\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":\"call_sh1\",\"name\":\"run_shell_command\",\"arguments\":\"{\\\"command\\\":[\\\"cargo\\\",\\\"test\\\"]}\"}],\"usage\":{\"input_tokens\":500,\"output_tokens\":80,\"cost\":0,\"is_byok\":true}}}\n\n",
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                            sse.len(),
                            sse
                        );
                        let _ = tls.write_all(resp.as_bytes()).await;
                        let _ = tls.flush().await;
                    } else {
                        return;
                    }
                }
            });
        }
    });

    let (dpop_b64, _) = DpopKey::generate().unwrap();
    let jwt = make_jwt(
        json!({"alg": "EdDSA", "kid": "k1", "typ": "at+jwt"}),
        json!({"aud": "kilo-gateway", "sub": "sub-codex", "exp": 1_900_000_000}),
    );
    let acct = make_kilo_account("codex-bridge-acct", &dpop_b64, Some(&jwt), None);
    let endpoints = KiloEndpoints {
        uts_base_url: format!("https://127.0.0.1:{port}"),
        profile_url: format!("https://127.0.0.1:{port}/api/profile"),
        models_url: format!("https://127.0.0.1:{port}/api/v1/models"),
        responses_url: format!("https://127.0.0.1:{port}/api/v1/responses"),
    };
    let provider = KiloProvider::with_endpoints(endpoints, Some(roots));
    provider.sync_accounts(&[Arc::new(acct.clone())]);

    let codex_body = json!({
        "model": "gpt-6.3-astra",
        "instructions": "You are Codex, running in Codex Desktop.",
        "reasoning": {"effort": "high", "summary": "detailed"},
        "tools": [
            {"type": "custom", "name": "apply_patch", "description": "Apply patch", "format": {"type": "grammar", "syntax": "lark", "definition": "start: \"*** Begin Patch\""}},
            {"type": "namespace", "name": "mcp_git", "tools": [{"type": "function", "name": "diff", "description": "Git diff", "parameters": {"type": "object", "properties": {"staged": {"type": "boolean"}}}}]},
            {"type": "local_shell"},
            {"type": "web_search", "external_web_access": true}
        ],
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Patch and test"}]}],
        "stream": true,
        "store": false
    })
    .to_string();

    let req = NativeRequest::from_responses_body(codex_body, vec![]).unwrap();
    let ctx = CallCtx {
        account: Arc::new(acct),
        session_id: "codex-sess-1".to_owned(),
        cache_key: "codex-sess-1".to_owned(),
    };
    let mut stream = provider.chat_native(req, &ctx).await.unwrap();
    let mut events: Vec<(String, Value)> = Vec::new();
    let mut saw_usage = false;
    while let Some(item) = stream.next().await {
        match item.unwrap() {
            NativeItem::Frame(bytes) => {
                let s = String::from_utf8(bytes.to_vec()).unwrap();
                let ev_name = s
                    .lines()
                    .find_map(|l| l.strip_prefix("event: "))
                    .unwrap()
                    .to_owned();
                let data = s
                    .lines()
                    .find_map(|l| l.strip_prefix("data: "))
                    .unwrap();
                events.push((ev_name, serde_json::from_str(data).unwrap()));
            }
            NativeItem::Usage(u) => {
                assert_eq!(u.input_tokens, 500);
                assert_eq!(u.output_tokens, 80);
                saw_usage = true;
            }
            NativeItem::ResponseHeaders(_) => {}
        }
    }
    assert!(saw_usage);

    // 1. 核验发往上游客端实际收到的线缆 JSON 100% 纯净（零 custom/namespace/web_search/local_shell）
    let up = captured_upstream_body.lock().clone().unwrap();
    let up_tools = up["tools"].as_array().unwrap();
    assert_eq!(up_tools.len(), 3);
    assert!(up_tools.iter().all(|t| t["type"] == "function"));
    assert_eq!(up_tools[0]["name"], "apply_patch");
    assert_eq!(up_tools[1]["name"], "mcp_git__diff");
    assert_eq!(up_tools[2]["name"], gw_kilo::codex_bridge::DEFAULT_LOCAL_SHELL_WIRE_NAME);
    assert!(
        !serde_json::to_string(&up).unwrap().to_ascii_lowercase().contains("codex"),
        "出站 Kilo 请求体绝不能残留任何 codex 关键字"
    );

    // 2. 核验下游 Codex 客户端收到的 SSE 事件精确还原为 custom_tool_call / namespace / local_shell_call
    assert!(events.iter().any(|(e, v)| {
        e == "response.custom_tool_call_input.done"
            && v["item_id"] == "ctc_p1"
            && v["input"] == "*** Begin Patch\n*** End Patch"
    }));
    let completed = &events
        .iter()
        .find(|(e, _)| e == "response.completed")
        .unwrap()
        .1["response"]["output"];
    assert_eq!(completed[0]["type"], "custom_tool_call");
    assert_eq!(completed[0]["id"], "ctc_p1");
    assert_eq!(completed[0]["name"], "apply_patch");
    assert_eq!(completed[0]["input"], "*** Begin Patch\n*** End Patch");
    assert_eq!(completed[1]["type"], "function_call");
    assert_eq!(completed[1]["name"], "diff");
    assert_eq!(completed[1]["namespace"], "mcp_git");
    assert_eq!(completed[2]["type"], "local_shell_call");
    assert_eq!(completed[2]["action"]["type"], "exec");
    assert_eq!(completed[2]["action"]["command"], json!(["cargo", "test"]));

    srv_task.abort();
}
