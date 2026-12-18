//! `chat_ref(&req)`(worker 保留原请求时的发送入口)与 `chat(req.clone())` 发到 dario 进程的字节和头必须
//! 完全一致。只连回环上的模拟管理器 / dario 进程,不碰任何账号或外部服务。
//! 单独一个测试二进制:envnorm 配置与翻译开关都是进程级全局。
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use gw_core::account::Account;
use gw_core::config::EnvNormalizeConfig;
use gw_core::error::UpstreamError;
use gw_core::provider::{CallCtx, ChatRequest, ChatStream, Provider};
use gw_dario::{DarioConfig, DarioProvider};
use serde_json::{json, Value};

type Seen = Arc<Mutex<Vec<(Vec<(String, String)>, Vec<u8>)>>>;

async fn mock_messages(State(seen): State<Seen>, headers: HeaderMap, body: Bytes) -> impl axum::response::IntoResponse {
    let headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string())).collect();
    seen.lock().unwrap().push((headers, body.to_vec()));
    let sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":0}}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    ([("content-type", "text/event-stream")], sse)
}

async fn listen(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

fn bodies() -> Vec<(&'static str, Value, Option<&'static str>)> {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let env = "# Environment\n - Platform: win32\n - OS Version: Windows 11 Home China 10.0.22631\n\ngitStatus: x\nGit user: 张三";
    vec![
        // 原生 CC:on 模式走透传(带控制 beta),含工具、图片、thinking、fast 档、环境段。
        ("native-cc", json!({
            "model": "claude-opus-5-5", "stream": false, "max_tokens": 64000, "service_tier": "auto",
            "system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.318;"},
                {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
                {"type": "text", "text": env, "cache_control": {"type": "ephemeral"}}
            ],
            "tools": [{"name": "Bash", "description": "Run", "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}}}],
            "thinking": {"type": "enabled", "budget_tokens": 31999},
            "metadata": {"user_id": "user_x_account__session_11111111-2222-4333-8444-555555555555"},
            "messages": [
                {"role": "user", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": png}},
                    {"type": "text", "text": "<omo-env>\n  Timezone: Asia/Shanghai\n  Locale: zh-CN\n</omo-env>\n看图 😀"}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "EqQBCkYIBxgCKkA="},
                    {"type": "tool_use", "id": "toolu_01", "name": "Bash", "input": {"command": "dir C:\\项目"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_01", "content": "ok\r\n"}]}
            ]
        }), Some("per-turn-control-2026-07-01")),
        // OpenCode:on 模式走翻译(不继承客户端 beta)。
        ("opencode", json!({
            "model": "claude-opus-5-5", "max_tokens": 16,
            "system": "You are OpenCode.\n<env>\n  Platform: win32\n  Timezone: Asia/Shanghai\n</env>",
            "messages": [{"role": "user", "content": "Synthetic input"}]
        }), Some("per-turn-control-2026-07-01")),
        // 裸 API 调用(没有可改的环境段)。on 模式认不出客户端 → 本地拒绝。
        ("plain", json!({
            "model": "claude-sonnet-4-6", "max_tokens": 8, "temperature": 0.5,
            "messages": [{"role": "user", "content": "hi"}]
        }), None),
    ]
}

/// 改造前 legacy 路径的字节:自有 body 就地覆盖两个字段后由 reqwest `.json()` 序列化。
fn legacy_bytes(mut body: Value) -> Vec<u8> {
    let m = body.as_object_mut().unwrap();
    m.insert("stream".into(), Value::Bool(true));
    m.insert("service_tier".into(), Value::String("standard_only".into()));
    serde_json::to_vec(&body).unwrap()
}

async fn drain(r: Result<ChatStream, UpstreamError>) -> Result<(), String> {
    let mut s = r.map_err(|e| format!("{:?} {e}", e.kind))?;
    while let Some(i) = s.next().await {
        i.map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tokio::test]
async fn chat_ref_sends_the_same_bytes_and_headers_as_chat_on_a_clone() {
    let seen = Seen::default();
    let dario = listen(Router::new().route("/v1/messages", post(mock_messages)).with_state(seen.clone())).await;
    let port = reqwest::Url::parse(&dario).unwrap().port().unwrap();
    let sup = listen(Router::new()
        .route("/status", get(|| async { Json(json!({"nodes": []})) }))
        .route("/accounts/{id}", get(|| async { Json(json!({"rev": "rt-fake", "port": 1, "proxy": null, "needsRelogin": false})) }))
        .route("/accounts/{id}/ensure", post(move || async move { Json(json!({"port": port})) }))).await;
    let client = reqwest::Client::builder().no_proxy().timeout(std::time::Duration::from_secs(5)).build().unwrap();
    let p = DarioProvider::with_clients(DarioConfig {
        sidecar_url: sup.clone(), hub_url: sup, api_key: "synthetic-key".into(),
        cc_template_path: concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/pi-cc-template.json").into(),
    }, client.clone(), client);
    let account = Arc::new(Account {
        account_id: "synthetic-wire".into(), provider: "claude-dario".into(), max_concurrency: 2, disabled: false, created_at: 0,
        extra: BTreeMap::from([("dario_rev".into(), json!("rt-fake")), ("env_persona".into(), json!("p2"))]),
    });
    let ctx = CallCtx { account, session_id: "GRP\0sess-wire".into(), cache_key: String::new() };

    let mut compared = 0;
    for envnorm_on in [false, true] {
        let providers = if envnorm_on { vec!["claude-dario".into()] } else { vec![] };
        gw_core::envnorm::set_config(&EnvNormalizeConfig { providers, ..EnvNormalizeConfig::default() }).unwrap();
        for mode in ["off", "observe", "on"] {
            p.apply_hot_settings(&json!({"dario_cc_translate": mode})).unwrap();
            for (name, body, beta) in bodies() {
                let mut req = ChatRequest::from_anthropic_body(body.clone());
                if let Some(b) = beta {
                    req.set_anthropic_beta([b]);
                }
                let before = seen.lock().unwrap().len();
                let by_value = drain(p.chat(req.clone(), &ctx).await).await;
                let by_ref = drain(p.chat_ref(&req, &ctx).await).await;
                assert_eq!(req.body, body, "chat_ref 不得改动调用方的请求");
                assert_eq!(by_value, by_ref, "{name} mode={mode} envnorm={envnorm_on}");
                let captured = seen.lock().unwrap()[before..].to_vec();
                if by_value.is_err() {
                    assert!(captured.is_empty(), "本地拒绝不发上游: {name} {mode}");
                    assert_eq!((name, mode), ("plain", "on"), "{by_value:?}");
                    continue;
                }
                assert_eq!(captured.len(), 2, "{name} {mode}");
                let ((h1, b1), (h2, b2)) = (&captured[0], &captured[1]);
                assert_eq!(b1, b2, "报文字节不一致: {name} mode={mode} envnorm={envnorm_on}");
                assert_eq!(h1, h2, "头不一致: {name} mode={mode} envnorm={envnorm_on}");
                if mode != "on" {
                    let sent = String::from_utf8(b1.clone()).unwrap();
                    let had = body.to_string().contains("Asia/Shanghai");
                    assert_eq!(sent.contains("Asia/Shanghai"), had && !envnorm_on, "{name} {mode}: {sent}");
                    if !envnorm_on {
                        assert_eq!(b1, &legacy_bytes(body.clone()), "legacy 路径与改造前逐字节一致: {name}");
                    }
                }
                let header = |k: &str| h1.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
                let expected = format!("caio-session-v1-{}", gw_core::routing::short_hash(&["dario-sidecar-v1", &ctx.session_id]));
                assert_eq!(header("x-session-id"), Some(expected.as_str()));
                assert_eq!(header("content-type"), Some("application/json"));
                assert_eq!(h1.iter().filter(|(n, _)| n == "content-type").count(), 1);
                assert_eq!(header("anthropic-beta"), (mode == "on" && name == "native-cc").then_some("per-turn-control-2026-07-01"));
                compared += 1;
            }
        }
    }
    assert_eq!(compared, 16, "2 个 envnorm 状态 × (off/observe 各 3 条 + on 2 条)");
    p.apply_hot_settings(&json!({"dario_cc_translate": "off"})).unwrap();
    let req = ChatRequest::from_anthropic_body(bodies().remove(0).1);
    let mut sessions = std::collections::HashSet::new();
    // 旧映射全都折为 GRP~sess；实际 HTTP 捕获必须彼此不同。
    for sid in ["GRP\0sess", "GRP~sess", "GRP中sess", "GRP文sess"] {
        let ctx = CallCtx { account: ctx.account.clone(), session_id: sid.into(), cache_key: String::new() };
        drain(p.chat_ref(&req, &ctx).await).await.unwrap();
        let captured = seen.lock().unwrap();
        let (headers, _) = captured.last().unwrap();
        let sent = &headers.iter().find(|(name, _)| name == "x-session-id").unwrap().1;
        assert!(sent.is_ascii() && sent.starts_with("caio-session-v1-"));
        assert!(sessions.insert(sent.clone()), "不同命名空间不得折叠到同一个 sidecar key");
    }
    gw_core::envnorm::set_config(&EnvNormalizeConfig::default()).unwrap();
}
