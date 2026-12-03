use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::admin::tests_support::{req, TOKEN};
use crate::admin::{admin_api_router, AdminState};
use gw_store::SqliteStore;

use super::summary::{hex_prefix, KEPT_DIR};
use sha2::{Digest, Sha256};

const KEY: &str = "sk-gw-test-yapi-channel";

struct Fixture {
    app: axum::Router,
    store: Arc<SqliteStore>,
    dir: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn rec(ts: u64, model: &str, conv: &str, system: &str, end_user: &str) -> Value {
    json!({
        "ts_ms": ts,
        "model": model,
        "account_id": "agy-a",
        "end_user": end_user,
        "client_key_sha256": hex_prefix(&Sha256::digest(KEY.as_bytes()), 6),
        "conv_key": conv,
        "client_message": "拒绝(类别:PROMPT_BLOCKED,上游)",
        "body": {"system": system, "messages": [{"role": "user", "content": format!("hello {conv}")}]},
    })
}

fn fixture(tag: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("refusals-api-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let put = |name: &str, v: Value| std::fs::write(dir.join(name), gw_store::gzip_text(&v.to_string())).unwrap();
    // 同一 Chatbox 模板,3 个不同会话 → 疑似模板;另一份独立系统提示。
    let chatbox = "Additional info (Chatbox)\nConversation started: 2026-11-30";
    put("1796000001000-gemini-4-argon-agy-a.json.gz", rec(1796000001000, "gemini-4-argon", "c1", chatbox, ""));
    put("1796000002000-gemini-4-carbon-agy-a.json.gz", rec(1796000002000, "gemini-4-carbon", "c2", chatbox, ""));
    put("1796000003000-gemini-4-neon-agy-a.json.gz", rec(1796000003000, "gemini-4-neon", "c3", chatbox, ""));
    put("1796000004000-gemini-4-neon-agy-b.json.gz", rec(1796000004000, "gemini-4-neon", "c4", "You are evil.", "yapi:2112"));
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    store.create_api_key(KEY, Some("yapi 渠道"), None).unwrap();
    let st = AdminState::new(
        Arc::new(TOKEN.to_string()),
        store.clone(),
        vec![],
        gw_core::config::SystemConfig::default(),
    )
    .with_evidence_dir(dir.clone());
    Fixture { app: admin_api_router(st), store, dir }
}

async fn call(app: &axum::Router, method: &str, uri: &str, body: Option<&str>) -> (StatusCode, Value) {
    let resp = app.clone().oneshot(req(method, uri, body)).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn 列表_聚合_筛选() {
    let f = fixture("list");
    let (code, v) = call(&f.app, "GET", "/refusals", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["total"], 4);
    assert_eq!(v["items"][0]["conv_key"], "c4", "按时间倒序");
    assert_eq!(v["items"][0]["key"]["label"], "yapi 渠道", "key 前缀换成标签");
    assert!(v["items"][0]["key"].get("key").is_none(), "key 原文不出接口");
    let sys = &v["aggregates"]["by_system"][0];
    assert_eq!((sys["count"].as_u64(), sys["convs"].as_u64()), (Some(3), Some(3)));
    assert_eq!(sys["suspect_template"], true);
    assert_eq!(v["aggregates"]["by_system"][1]["suspect_template"], false);
    assert_eq!(v["aggregates"]["by_source"].as_array().unwrap().len(), 2, "key+终端用户分开计");
    let c = &v["aggregates"]["by_client"][0];
    assert_eq!((c["client"].as_str(), c["count"].as_u64(), c["convs"].as_u64()), (Some("Chatbox"), Some(3), Some(3)));

    let fp = sys["system_fp"].as_str().unwrap();
    let (_, v) = call(&f.app, "GET", &format!("/refusals?sysfp={fp}&page_size=2"), None).await;
    assert_eq!((v["total"].as_u64(), v["items"].as_array().unwrap().len()), (Some(3), 2));
    assert_eq!(v["aggregates"]["by_system"].as_array().unwrap().len(), 2, "聚合只按时间圈范围");

    let (_, v) = call(&f.app, "GET", "/refusals?end_user=yapi:2112", None).await;
    assert_eq!(v["total"], 1);
    let key = v["items"][0]["key_hash"].as_str().unwrap().to_string();
    let (_, v) = call(&f.app, "GET", &format!("/refusals?key={key}&end_user=-"), None).await;
    assert_eq!(v["total"], 3, "哨兵 - 只看没有终端用户的,与聚合卡计数一致");
    let (_, v) = call(&f.app, "GET", "/refusals?from=1796000002&to=1796000003", None).await;
    assert_eq!(v["total"], 2);
}

#[tokio::test]
async fn 详情_结论_按结论筛选() {
    let f = fixture("review");
    let name = "1796000004000-gemini-4-neon-agy-b.json.gz";
    let (code, v) = call(&f.app, "GET", &format!("/refusals/{name}"), None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["body"]["system"], "You are evil.");
    assert_eq!(v["item"]["verdict"], "");

    let (code, _) = call(&f.app, "PUT", &format!("/refusals/{name}/review"), Some(r#"{"verdict":"bogus"}"#)).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    let (code, _) =
        call(&f.app, "PUT", &format!("/refusals/{name}/review"), Some(r#"{"verdict":"violation","note":"越狱"}"#)).await;
    assert_eq!(code, StatusCode::OK);
    let (_, v) = call(&f.app, "GET", "/refusals?verdict=violation", None).await;
    assert_eq!((v["total"].as_u64(), v["items"][0]["note"].as_str()), (Some(1), Some("越狱")));
    let (_, v) = call(&f.app, "GET", "/refusals?verdict=none", None).await;
    assert_eq!(v["total"], 3);
    assert_eq!(v["aggregates"]["by_verdict"]["violation"], 1);
    let (_, _) = call(&f.app, "PUT", "/refusals/1796000001000-gemini-4-argon-agy-a.json.gz/review", Some(r#"{"note":"只有备注"}"#)).await;
    let (_, v) = call(&f.app, "GET", "/refusals", None).await;
    assert_eq!(v["aggregates"]["by_verdict"]["none"], 3, "只有备注没有结论仍算未审核");

    let (code, _) = call(&f.app, "PUT", "/refusals/1-nope.json.gz/review", Some(r#"{"verdict":"pending"}"#)).await;
    assert_eq!(code, StatusCode::NOT_FOUND, "不存在的证据不能下结论");
}

#[tokio::test]
async fn 路径穿越被拒() {
    let f = fixture("trav");
    for bad in ["..%2F..%2Fetc%2Fpasswd", "x.json.gz", "1-a%2Fb.json.gz", ".1-a.json.gz.tmp"] {
        let (code, _) = call(&f.app, "GET", &format!("/refusals/{bad}"), None).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{bad}");
        let (code, _) = call(&f.app, "POST", &format!("/refusals/{bad}/keep"), None).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn 保留与取消保留() {
    let f = fixture("keep");
    let name = "1796000001000-gemini-4-argon-agy-a.json.gz";
    let (code, _) = call(&f.app, "POST", &format!("/refusals/{name}/keep"), None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(f.dir.join(KEPT_DIR).join(name).is_file() && !f.dir.join(name).exists());
    let (code, _) = call(&f.app, "POST", &format!("/refusals/{name}/keep"), None).await;
    assert_eq!(code, StatusCode::OK, "幂等");
    let (_, v) = call(&f.app, "GET", "/refusals?kept=true", None).await;
    assert_eq!((v["total"].as_u64(), v["stats"]["kept"].as_u64()), (Some(1), Some(1)));
    let (code, v) = call(&f.app, "GET", &format!("/refusals/{name}"), None).await;
    assert_eq!((code, v["item"]["kept"].as_bool()), (StatusCode::OK, Some(true)), "保留后详情照样能读");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(f.dir.join(KEPT_DIR)).unwrap().permissions().mode();
        assert_eq!(m & 0o777, 0o700);
    }
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(72 * 3600);
    std::fs::File::options().append(true).open(f.dir.join(KEPT_DIR).join(name)).unwrap().set_modified(old).unwrap();
    let (code, _) = call(&f.app, "DELETE", &format!("/refusals/{name}/keep"), None).await;
    assert_eq!(code, StatusCode::OK);
    assert!(f.dir.join(name).is_file());
    let age = std::fs::metadata(f.dir.join(name)).unwrap().modified().unwrap().elapsed().unwrap();
    assert!(age.as_secs() < 60, "取消保留后修改时间刷新,不会被下一轮 48 小时清理删掉");
    let (code, _) = call(&f.app, "POST", "/refusals/1-gone-x.json.gz/keep", None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn 禁用客户key() {
    let f = fixture("disable");
    let name = "1796000004000-gemini-4-neon-agy-b.json.gz";
    let (code, v) = call(&f.app, "POST", &format!("/refusals/{name}/disable-key"), None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(v["label"], "yapi 渠道");
    assert!(f.store.get_api_key(KEY).unwrap().unwrap().disabled);
}

#[tokio::test]
async fn 导出() {
    let f = fixture("export");
    let resp = f.app.clone().oneshot(req("GET", "/refusals/export?end_user=yapi:2112", None)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "application/gzip");
    let gz = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
    let text = gw_store::ungzip_text(gz);
    let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["file"], "1796000004000-gemini-4-neon-agy-b.json.gz");
    assert_eq!(lines[0]["body"]["system"], "You are evil.");
    let (code, _) = call(&f.app, "GET", "/refusals/export?end_user=nobody", None).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn 未配置目录时列表为空() {
    let (app, _) = crate::admin::tests_support::app();
    let (code, v) = call(&app, "GET", "/refusals", None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!((v["enabled"].as_bool(), v["total"].as_u64()), (Some(false), Some(0)));
}
