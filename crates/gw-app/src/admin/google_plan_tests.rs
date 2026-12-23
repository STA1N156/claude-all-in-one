//! Google AI Ultra 3P 管理面集成与边界回归测试（从 `admin/accounts.rs` 拆出）。

use axum::http::StatusCode;
use tower::ServiceExt;

use super::tests::{complete, json_body, spawn_fake_worker};
use crate::admin::tests_support::{app, app_with_workers, req};

/// google-plan 网页 OAuth 上号（支持粘贴完整 loopback 回调 URL）+ 原位 7 天续签（保留原 proxy，更新 RT/dpop_key 并触发 /sync + /reset）。
#[tokio::test]
async fn oauth_google_plan_onboard_and_in_place_reauth_preserves_proxy() {
    use axum::routing::{get, post};
    use axum::Json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let (dk1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let (dk2, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let dk1_c = dk1.clone();
    let dk2_c = dk2.clone();
    let reset_hits = Arc::new(AtomicUsize::new(0));
    let seen_proxies = Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
    let call_no = Arc::new(AtomicUsize::new(0));

    let reset_hits_c = reset_hits.clone();
    let seen_proxies_c = seen_proxies.clone();
    let call_no_c = call_no.clone();

    let router = axum::Router::new()
        .route(
            "/health",
            get(|| async { Json(serde_json::json!({ "provider": "google-plan" })) }),
        )
        .route(
            "/oauth/exchange",
            post(move |Json(b): Json<serde_json::Value>| {
                let seen = seen_proxies_c.clone();
                let n = call_no_c.fetch_add(1, Ordering::SeqCst);
                let d1 = dk1_c.clone();
                let d2 = dk2_c.clone();
                async move {
                    seen.lock()
                        .unwrap()
                        .push(b.get("proxy").and_then(|v| v.as_str()).map(str::to_string));
                    let body = if n == 0 {
                        serde_json::json!({
                            "access_token": "at-gp-1",
                            "refresh_token": "rt-gp-1",
                            "dpop_key": d1,
                            "expires_at": "2026-12-11T15:00:00Z",
                            "auth_issued_at": "2026-12-11T14:00:00Z",
                            "client_profile": "opencode"
                        })
                    } else {
                        serde_json::json!({
                            "access_token": "at-gp-2",
                            "refresh_token": "rt-gp-2",
                            "dpop_key": d2,
                            "expires_at": "2026-12-18T15:00:00Z",
                            "auth_issued_at": "2026-12-18T14:00:00Z",
                            "client_profile": "opencode"
                        })
                    };
                    (axum::http::StatusCode::OK, Json(body))
                }
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route(
            "/accounts/{id}/reset",
            post(move || {
                let hits = reset_hits_c.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({ "reset": true }))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let worker = gw_core::config::WorkerConfig {
        instance: 7,
        listen: addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "GOOGLE_PLAN".into(),
    };

    let (app, store) = app_with_workers(vec![worker]);
    store.create_group("GOOGLE_PLAN", "", "").unwrap();
    store
        .upsert_settings(r#"{"egress_pool":["http://user:pass@127.0.0.1:18080"]}"#)
        .unwrap();

    // 1) 新建上号：指定 egress 索引 0
    let start_body = serde_json::json!({
        "account_id": "gplan-u1",
        "group": "GOOGLE_PLAN",
        "egress": "0"
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_body)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = json_body(resp).await;
    assert_eq!(v["provider"], "google-plan");
    assert_eq!(v["reauth"], false);
    let url = v["authorize_url"].as_str().unwrap();
    assert!(url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"), "{url}");
    assert!(!url.contains("prompt=consent"), "首次上号不强制 prompt=consent: {url}");
    let state = v["state"].as_str().unwrap().to_string();

    // 粘贴完整 loopback 回调 URL
    let pasted_url = format!("http://127.0.0.1:18472/oauth2callback?code=gp-code-1&state={state}");
    let (s1, view1) = complete(&app, &state, &pasted_url).await;
    assert_eq!(s1, StatusCode::CREATED);
    assert!(
        !view1["extra"]["dpop_key"].as_str().unwrap().contains(&dk1),
        "dpop_key 必须脱敏"
    );
    let row1 = store.get_account("gplan-u1").unwrap().unwrap();
    assert_eq!(row1.provider, "google-plan");
    let extra1: serde_json::Value = serde_json::from_str(&row1.extra).unwrap();
    assert_eq!(extra1["refresh_token"], "rt-gp-1");
    assert_eq!(extra1["proxy"], "http://user:pass@127.0.0.1:18080");

    // 2) 原位 7 天续签（reauth: true）：自动沿用原 proxy、加 prompt=consent、覆盖 RT/dpop_key 并触发 /reset
    let reauth_body = serde_json::json!({
        "account_id": "gplan-u1",
        "reauth": true
    })
    .to_string();
    let resp2 = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&reauth_body)))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let v2 = json_body(resp2).await;
    assert_eq!(v2["reauth"], true);
    let url2 = v2["authorize_url"].as_str().unwrap();
    assert!(url2.contains("prompt=consent"), "原位续签应带 prompt=consent: {url2}");
    let state2 = v2["state"].as_str().unwrap().to_string();

    let (s2, _view2) = complete(&app, &state2, &format!("http://127.0.0.1:18472/oauth2callback?code=gp-code-2&state={state2}")).await;
    assert_eq!(s2, StatusCode::OK);
    let row2 = store.get_account("gplan-u1").unwrap().unwrap();
    let extra2: serde_json::Value = serde_json::from_str(&row2.extra).unwrap();
    assert_eq!(extra2["refresh_token"], "rt-gp-2");
    assert_eq!(extra2["dpop_key"], dk2);
    assert_eq!(extra2["proxy"], "http://user:pass@127.0.0.1:18080", "续签必须沿用原 proxy");
    assert_eq!(reset_hits.load(Ordering::SeqCst), 1, "续签后应捅 worker /accounts/{{id}}/reset");
    let proxies = seen_proxies.lock().unwrap().clone();
    assert_eq!(
        proxies,
        vec![
            Some("http://user:pass@127.0.0.1:18080".to_string()),
            Some("http://user:pass@127.0.0.1:18080".to_string()),
        ]
    );
}

#[tokio::test]
async fn oauth_reauth_guards_provider_mismatch_callback_error_and_proxy_drift() {
    use axum::routing::{get, post};
    use axum::Json;

    let (dk_ok, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let router = axum::Router::new()
        .route(
            "/health",
            get(|| async { Json(serde_json::json!({ "provider": "google-plan" })) }),
        )
        .route(
            "/oauth/exchange",
            post(move || {
                let dk = dk_ok.clone();
                async move {
                    (
                        axum::http::StatusCode::OK,
                        Json(serde_json::json!({
                            "access_token": "at-ok",
                            "refresh_token": "rt-ok",
                            "dpop_key": dk,
                            "expires_at": "2026-12-18T15:00:00Z",
                            "auth_issued_at": "2026-12-18T14:00:00Z",
                            "client_profile": "opencode"
                        })),
                    )
                }
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route(
            "/accounts/{id}/reset",
            post(|| async { Json(serde_json::json!({ "reset": true })) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let worker = gw_core::config::WorkerConfig {
        instance: 7,
        listen: addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "GOOGLE_PLAN".into(),
    };

    let (app, store) = app_with_workers(vec![worker]);
    store.create_group("GOOGLE_PLAN", "", "").unwrap();

    // 1) provider 不一致（库中为 claude-dario，但组 worker 是 google-plan）→ 400 拒绝。
    store
        .create_account("mismatch-acc", "GOOGLE_PLAN", "claude-dario", 2, "{}")
        .unwrap();
    let mismatch_body = serde_json::json!({
        "account_id": "mismatch-acc",
        "reauth": true
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&mismatch_body)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "worker 渠道与原账号不一致必须拒绝");

    // 2) 正常发起 google-plan 续签：先粘贴 ?error=access_denied 应返回 400 且保留会话。
    store
        .create_account(
            "gp-drift",
            "GOOGLE_PLAN",
            "google-plan",
            2,
            r#"{"proxy":"http://user:pass@127.0.0.1:18080"}"#,
        )
        .unwrap();
    let start_body = serde_json::json!({
        "account_id": "gp-drift",
        "reauth": true
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_body)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let state = json_body(resp).await["state"].as_str().unwrap().to_string();

    let (s_err, _) = complete(
        &app,
        &state,
        &format!("http://127.0.0.1:18472/oauth2callback?error=access_denied&state={state}"),
    )
    .await;
    assert_eq!(s_err, StatusCode::BAD_REQUEST, "回调错误应返回 400 且不消费会话");

    // 3) 续签期间 DB proxy 漂移 → 409 CONFLICT 且消费失效（M6.7: 禁止保留漂移后的残缺 pending）。
    let drift_patch = gw_core::store::AccountPatch {
        group_name: None,
        max_concurrency: None,
        disabled: None,
        extra: Some(r#"{"proxy":"http://user:pass@127.0.0.1:19999"}"#.to_string()),
    };
    store
        .update_account_from_admin("gp-drift", &drift_patch, gw_store::AccountExtraEdit::Merge)
        .unwrap();
    let valid_cb = format!("http://127.0.0.1:18472/oauth2callback?code=gp-ok&state={state}");
    let (s_drift, _) = complete(&app, &state, &valid_cb).await;
    assert_eq!(s_drift, StatusCode::CONFLICT, "proxy 漂移应返回 409");

    // 恢复原 proxy 后旧 state 仍已失效（400），重新发起续签后方可完成。
    let restore_patch = gw_core::store::AccountPatch {
        group_name: None,
        max_concurrency: None,
        disabled: None,
        extra: Some(r#"{"proxy":"http://user:pass@127.0.0.1:18080"}"#.to_string()),
    };
    store
        .update_account_from_admin("gp-drift", &restore_patch, gw_store::AccountExtraEdit::Merge)
        .unwrap();
    let (s_stale, _) = complete(&app, &state, &valid_cb).await;
    assert_eq!(s_stale, StatusCode::BAD_REQUEST, "漂移 409 后旧会话必须失效");

    let resp_retry = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_body)))
        .await
        .unwrap();
    assert_eq!(resp_retry.status(), StatusCode::OK);
    let state_new = json_body(resp_retry).await["state"].as_str().unwrap().to_string();
    let valid_cb_new =
        format!("http://127.0.0.1:18472/oauth2callback?code=gp-ok2&state={state_new}");
    let (s_ok, _) = complete(&app, &state_new, &valid_cb_new).await;
    assert_eq!(s_ok, StatusCode::OK, "重新发起授权后应可完成续签");
}

/// AGY 账号内置 3P 通道全生命周期：
/// 首次绑定 → 前缀存储(不碰 AGY refresh_token) + 只捅 /reset-google-plan(绝不捅 /reset) →
/// PATCH 开关/优先级(保留 google_plan_enabled=false) → 7 天续签保留开关 →
/// 独立 /reset-google-plan 端点 → unbind_google_plan 原子清前缀并保留 AGY 凭据。
#[tokio::test]
async fn oauth_bind_reauth_toggle_reset_and_unbind_google_plan_on_agy_account() {
    use axum::routing::{get, post};
    use axum::Json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let (dk_emb1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let (dk_emb2, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let dk_emb1_c = dk_emb1.clone();
    let dk_emb2_c = dk_emb2.clone();
    let agy_reset_hits = Arc::new(AtomicUsize::new(0));
    let gp_reset_hits = Arc::new(AtomicUsize::new(0));
    let sync_hits = Arc::new(AtomicUsize::new(0));
    let call_no = Arc::new(AtomicUsize::new(0));
    let seen_proxies = Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));

    let agy_reset_c = agy_reset_hits.clone();
    let gp_reset_c = gp_reset_hits.clone();
    let sync_c = sync_hits.clone();
    let call_no_c = call_no.clone();
    let seen_proxies_c = seen_proxies.clone();

    let router = axum::Router::new()
        .route(
            "/health",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "capabilities": ["google_plan_embedded"]
                }))
            }),
        )
        .route(
            "/oauth/exchange",
            post(move |Json(b): Json<serde_json::Value>| {
                let seen = seen_proxies_c.clone();
                let n = call_no_c.fetch_add(1, Ordering::SeqCst);
                let d1 = dk_emb1_c.clone();
                let d2 = dk_emb2_c.clone();
                async move {
                    seen.lock()
                        .unwrap()
                        .push(b.get("proxy").and_then(|v| v.as_str()).map(str::to_string));
                    let body = if n == 0 {
                        serde_json::json!({
                            "access_token": "at-emb-secret-1111",
                            "refresh_token": "rt-emb-secret-2222",
                            "dpop_key": d1,
                            "expires_at": "2026-12-11T15:00:00Z",
                            "auth_issued_at": "2026-12-11T14:00:00Z",
                            "client_profile": "opencode",
                            "email": "emb@example.com",
                            "sub": "sub-emb-1"
                        })
                    } else {
                        serde_json::json!({
                            "access_token": "at-emb-secret-4444",
                            "refresh_token": "rt-emb-secret-5555",
                            "dpop_key": d2,
                            "expires_at": "2026-12-18T15:00:00Z",
                            "auth_issued_at": "2026-12-18T14:00:00Z",
                            "client_profile": "opencode",
                            "email": "emb@example.com",
                            "sub": "sub-emb-1"
                        })
                    };
                    (axum::http::StatusCode::OK, Json(body))
                }
            }),
        )
        .route(
            "/sync",
            post(move || {
                let s = sync_c.clone();
                async move {
                    s.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({ "ok": true }))
                }
            }),
        )
        .route(
            "/accounts/{id}/reset",
            post(move || {
                let h = agy_reset_c.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({ "reset": true }))
                }
            }),
        )
        .route(
            "/accounts/{id}/reset-google-plan",
            post(move || {
                let h = gp_reset_c.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({ "reset": true }))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let worker = gw_core::config::WorkerConfig {
        instance: 5,
        listen: addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "AGY".into(),
    };
    let (app, store) = app_with_workers(vec![worker]);
    store.create_group("AGY", "", "").unwrap();
    store
        .create_account(
            "agy-u1",
            "AGY",
            "agy",
            2,
            r#"{"refresh_token":"agy-rt-keep-9999","proxy":"http://user:pass@127.0.0.1:18080"}"#,
        )
        .unwrap();

    // 0) 绑定前 redacted_view 默认便捷字段
    let list_v = json_body(app.clone().oneshot(req("GET", "/accounts", None)).await.unwrap()).await;
    let row0 = &list_v.as_array().unwrap()[0];
    assert_eq!(row0["google_plan_bound"], false);
    assert_eq!(row0["google_plan_enabled"], true);
    assert_eq!(row0["google_plan_priority"], "inherit");
    assert!(row0["google_plan_email"].is_null());
    assert!(row0["google_plan_auth_issued_at"].is_null());
    assert_eq!(row0["agy_disabled"], false);

    // 不带 provider="google-plan" 对 agy 账号 reauth 必须 400
    let bad_reauth = serde_json::json!({ "account_id": "agy-u1", "reauth": true }).to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&bad_reauth)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 1) 首次绑定 3P 到 agy-u1
    let bind_start = serde_json::json!({
        "account_id": "agy-u1",
        "reauth": true,
        "provider": "google-plan"
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&bind_start)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sv1 = json_body(resp).await;
    assert_eq!(sv1["provider"], "google-plan");
    assert_eq!(sv1["embed_on_agy"], true);
    assert!(
        sv1["authorize_url"].as_str().unwrap().contains("prompt=consent"),
        "绑定内置 3P 必须带 prompt=consent"
    );
    let state1 = sv1["state"].as_str().unwrap().to_string();

    let (s1, view1) = complete(
        &app,
        &state1,
        &format!("http://127.0.0.1:18472/oauth2callback?code=emb-c1&state={state1}"),
    )
    .await;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(view1["google_plan_bound"], true);
    assert_eq!(view1["google_plan_enabled"], true);
    assert_eq!(view1["google_plan_email"], "emb@example.com");
    assert_eq!(view1["google_plan_auth_issued_at"], "2026-12-11T14:00:00Z");
    // 敏感前缀凭据必须脱敏
    assert!(!view1["extra"]["google_plan_refresh_token"].as_str().unwrap().contains("rt-emb-secret"));
    assert!(!view1["extra"]["google_plan_access_token"].as_str().unwrap().contains("at-emb-secret"));
    assert!(!view1["extra"]["google_plan_dpop_key"].as_str().unwrap().contains(&dk_emb1));

    // DB 校验：前缀凭据落地，原 AGY refresh_token 与 proxy 丝毫未动
    let db1 = store.get_account("agy-u1").unwrap().unwrap();
    let ex1: serde_json::Value = serde_json::from_str(&db1.extra).unwrap();
    assert_eq!(ex1["refresh_token"], "agy-rt-keep-9999", "绝不得覆盖 AGY 自身 refresh_token");
    assert_eq!(ex1["google_plan_refresh_token"], "rt-emb-secret-2222");
    assert_eq!(ex1["google_plan_dpop_key"], dk_emb1);
    assert_eq!(ex1["google_plan_email"], "emb@example.com");
    assert_eq!(ex1["google_plan_sub"], "sub-emb-1");
    assert_eq!(ex1["google_plan_enabled"], true);
    assert_eq!(gp_reset_hits.load(Ordering::SeqCst), 1, "应捅 /reset-google-plan");
    assert_eq!(agy_reset_hits.load(Ordering::SeqCst), 0, "绝不得捅 AGY /reset");

    // 2) PATCH 开关 & 优先级（含非法 priority 拒绝）
    let bad_pri = app
        .clone()
        .oneshot(req("PATCH", "/accounts/agy-u1", Some(r#"{"google_plan_priority":"bogus"}"#)))
        .await
        .unwrap();
    assert_eq!(bad_pri.status(), StatusCode::BAD_REQUEST);

    let patch_resp = app
        .clone()
        .oneshot(req(
            "PATCH",
            "/accounts/agy-u1",
            Some(r#"{"google_plan_enabled":false,"agy_disabled":true,"google_plan_priority":"agy_first"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), StatusCode::OK);
    let pv = json_body(patch_resp).await;
    assert_eq!(pv["google_plan_enabled"], false);
    assert_eq!(pv["agy_disabled"], true);
    assert_eq!(pv["google_plan_priority"], "agy_first");
    assert_eq!(pv["google_plan_bound"], true);

    // 3) 7 天续签：更新前缀凭据，但保留已有 google_plan_enabled=false 与 AGY 凭据，且不捅 /reset
    let resp2 = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&bind_start)))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let state2 = json_body(resp2).await["state"].as_str().unwrap().to_string();
    let (s2, view2) = complete(
        &app,
        &state2,
        &format!("http://127.0.0.1:18472/oauth2callback?code=emb-c2&state={state2}"),
    )
    .await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(view2["google_plan_enabled"], false, "已有手动关闭的 3P 开关在续签时必须保留");
    assert_eq!(view2["agy_disabled"], true);
    assert_eq!(view2["google_plan_auth_issued_at"], "2026-12-18T14:00:00Z");

    let db2 = store.get_account("agy-u1").unwrap().unwrap();
    let ex2: serde_json::Value = serde_json::from_str(&db2.extra).unwrap();
    assert_eq!(ex2["refresh_token"], "agy-rt-keep-9999");
    assert_eq!(ex2["google_plan_refresh_token"], "rt-emb-secret-5555");
    assert_eq!(ex2["google_plan_dpop_key"], dk_emb2);
    assert_eq!(ex2["google_plan_enabled"], false);
    assert_eq!(gp_reset_hits.load(Ordering::SeqCst), 2);
    assert_eq!(agy_reset_hits.load(Ordering::SeqCst), 0);
    assert_eq!(
        seen_proxies.lock().unwrap().clone(),
        vec![
            Some("http://user:pass@127.0.0.1:18080".to_string()),
            Some("http://user:pass@127.0.0.1:18080".to_string()),
        ]
    );

    // 4) 独立路由 POST /accounts/{id}/reset-google-plan
    let r_gp = app
        .clone()
        .oneshot(req("POST", "/accounts/agy-u1/reset-google-plan", None))
        .await
        .unwrap();
    assert_eq!(r_gp.status(), StatusCode::OK);
    let r_gp_v = json_body(r_gp).await;
    assert_eq!(r_gp_v["reset"], true);
    assert_eq!(r_gp_v["workers"], serde_json::json!([5]));
    assert_eq!(gp_reset_hits.load(Ordering::SeqCst), 3);
    assert_eq!(agy_reset_hits.load(Ordering::SeqCst), 0);

    // 5) PATCH unbind_google_plan=true：清除全部 google_plan_* 键、触发 /sync + /reset-google-plan，保留 AGY 凭据与 agy_disabled
    let sync_before = sync_hits.load(Ordering::SeqCst);
    let unbind_resp = app
        .clone()
        .oneshot(req("PATCH", "/accounts/agy-u1", Some(r#"{"unbind_google_plan":true}"#)))
        .await
        .unwrap();
    assert_eq!(unbind_resp.status(), StatusCode::OK);
    let uv = json_body(unbind_resp).await;
    assert_eq!(uv["google_plan_bound"], false);
    assert!(uv["google_plan_email"].is_null());
    assert!(uv["google_plan_auth_issued_at"].is_null());
    assert_eq!(uv["google_plan_priority"], "inherit");
    assert_eq!(uv["agy_disabled"], true, "解绑 3P 不影响 agy_disabled");
    let db3 = store.get_account("agy-u1").unwrap().unwrap();
    let ex3: serde_json::Value = serde_json::from_str(&db3.extra).unwrap();
    assert_eq!(ex3["refresh_token"], "agy-rt-keep-9999");
    assert!(ex3.get("google_plan_refresh_token").is_none());
    assert!(ex3.get("google_plan_dpop_key").is_none());
    assert!(sync_hits.load(Ordering::SeqCst) > sync_before);
    assert_eq!(gp_reset_hits.load(Ordering::SeqCst), 4);
    assert_eq!(agy_reset_hits.load(Ordering::SeqCst), 0);
}

/// AGY worker 缺少 google_plan_embedded 能力时拒绝绑定；有能力时校验 google_plan_proxy 优先与漂移保护。
#[tokio::test]
async fn oauth_embed_on_agy_guards_capability_and_proxy_drift() {
    use axum::routing::{get, post};
    use axum::Json;

    let legacy_router = axum::Router::new().route(
        "/health",
        get(|| async { Json(serde_json::json!({ "provider": "agy", "capabilities": [] })) }),
    );
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a1 = l1.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l1, legacy_router).await.unwrap() });

    let (dk_m, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let modern_router = axum::Router::new()
        .route(
            "/health",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "capabilities": ["google_plan_embedded"]
                }))
            }),
        )
        .route(
            "/oauth/exchange",
            post(move || {
                let dk = dk_m.clone();
                async move {
                    (
                        axum::http::StatusCode::OK,
                        Json(serde_json::json!({
                            "access_token": "at-m",
                            "refresh_token": "rt-m",
                            "dpop_key": dk,
                            "expires_at": "2026-12-18T15:00:00Z",
                            "auth_issued_at": "2026-12-18T14:00:00Z"
                        })),
                    )
                }
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route(
            "/accounts/{id}/reset-google-plan",
            post(|| async { Json(serde_json::json!({ "reset": true })) }),
        );
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a2 = l2.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l2, modern_router).await.unwrap() });

    let (app, store) = app_with_workers(vec![
        gw_core::config::WorkerConfig {
            instance: 1,
            listen: a1.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_OLD".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 2,
            listen: a2.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_NEW".into(),
        },
    ]);
    store.create_group("AGY_OLD", "", "").unwrap();
    store.create_group("AGY_NEW", "", "").unwrap();
    store.create_account("old-agy", "AGY_OLD", "agy", 2, "{}").unwrap();
    store
        .create_account(
            "new-agy",
            "AGY_NEW",
            "agy",
            2,
            r#"{"proxy":"http://u:p@127.0.0.1:18080","google_plan_proxy":"http://u:p@127.0.0.1:18081"}"#,
        )
        .unwrap();

    // 1) 无 google_plan_embedded 能力 → 400
    let start_old = serde_json::json!({
        "account_id": "old-agy",
        "reauth": true,
        "provider": "google-plan"
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_old)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 2) 有能力且配了 google_plan_proxy：续签期间修改 google_plan_proxy → 409 CONFLICT 且保留会话
    let start_new = serde_json::json!({
        "account_id": "new-agy",
        "reauth": true,
        "provider": "google-plan"
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_new)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let state = json_body(resp).await["state"].as_str().unwrap().to_string();

    let drift_patch = gw_core::store::AccountPatch {
        group_name: None,
        max_concurrency: None,
        disabled: None,
        extra: Some(r#"{"google_plan_proxy":"http://u:p@127.0.0.1:19999"}"#.to_string()),
    };
    store
        .update_account_from_admin("new-agy", &drift_patch, gw_store::AccountExtraEdit::Merge)
        .unwrap();
    let cb = format!("http://127.0.0.1:18472/oauth2callback?code=c-ok&state={state}");
    let (s_drift, _) = complete(&app, &state, &cb).await;
    assert_eq!(s_drift, StatusCode::CONFLICT);

    // 恢复原 google_plan_proxy 后旧 state 已失效（M6.7），重新发起续签后成功
    let restore_patch = gw_core::store::AccountPatch {
        group_name: None,
        max_concurrency: None,
        disabled: None,
        extra: Some(r#"{"google_plan_proxy":"http://u:p@127.0.0.1:18081"}"#.to_string()),
    };
    store
        .update_account_from_admin("new-agy", &restore_patch, gw_store::AccountExtraEdit::Merge)
        .unwrap();
    let (s_stale, _) = complete(&app, &state, &cb).await;
    assert_eq!(s_stale, StatusCode::BAD_REQUEST, "漂移 409 后旧会话必须失效");

    let resp_retry = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_new)))
        .await
        .unwrap();
    assert_eq!(resp_retry.status(), StatusCode::OK);
    let state2 = json_body(resp_retry).await["state"].as_str().unwrap().to_string();
    let cb2 = format!("http://127.0.0.1:18472/oauth2callback?code=c-ok2&state={state2}");
    let (s_ok, v_ok) = complete(&app, &state2, &cb2).await;
    assert_eq!(s_ok, StatusCode::OK);
    assert_eq!(v_ok["google_plan_bound"], true);
    assert_eq!(
        v_ok["extra"]["google_plan_proxy"], "http://u:***@127.0.0.1:18081",
        "google_plan_proxy 密码段也必须脱敏"
    );
}

#[tokio::test]
async fn redacted_view_emits_agy_has_credentials_and_aligns_agy_disabled() {
    let (app, store) = app();
    store.create_group("AGY", "", "").unwrap();
    // 1) AGY with credentials and agy_disabled=false
    store
        .create_account("agy-full", "AGY", "agy", 2, r#"{"refresh_token":"1//agy-rt"}"#)
        .unwrap();
    // 2) 3P-only AGY without refresh_token -> agy_has_credentials=false, agy_disabled=true
    store
        .create_account(
            "agy-3p-only",
            "AGY",
            "agy",
            2,
            r#"{"google_plan_refresh_token":"1//gp-rt","google_plan_dpop_key":"dpop"}"#,
        )
        .unwrap();
    // 3) AGY with whitespace-only refresh_token -> agy_has_credentials=false, agy_disabled=true
    store
        .create_account("agy-blank-rt", "AGY", "agy", 2, r#"{"refresh_token":"   "}"#)
        .unwrap();
    // 4) AGY with credentials but explicit agy_disabled=true -> agy_has_credentials=true, agy_disabled=true
    store
        .create_account(
            "agy-explicit-off",
            "AGY",
            "agy",
            2,
            r#"{"refresh_token":"1//agy-rt2","agy_disabled":true}"#,
        )
        .unwrap();

    let resp = app
        .oneshot(req("GET", "/accounts", None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let list = json_body(resp).await;
    let by_id = |id: &str| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|v| v["account_id"] == id)
            .cloned()
            .unwrap()
    };

    let full = by_id("agy-full");
    assert_eq!(full["agy_has_credentials"], true);
    assert_eq!(full["agy_disabled"], false);

    let tp_only = by_id("agy-3p-only");
    assert_eq!(tp_only["agy_has_credentials"], false);
    assert_eq!(tp_only["agy_disabled"], true);

    let blank = by_id("agy-blank-rt");
    assert_eq!(blank["agy_has_credentials"], false);
    assert_eq!(blank["agy_disabled"], true);

    let off = by_id("agy-explicit-off");
    assert_eq!(off["agy_has_credentials"], true);
    assert_eq!(off["agy_disabled"], true);
}

#[tokio::test]
async fn oauth_complete_preserves_pending_session_on_503_guard_blocked() {
    use super::super::tests_support::app_with_workers;
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::Json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let blocked = Arc::new(AtomicBool::new(true));
    let blocked_ex = blocked.clone();

    let worker_router = axum::Router::new()
        .route(
            "/health",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "capabilities": ["google_plan_embedded"]
                }))
            }),
        )
        .route(
            "/oauth/exchange",
            post({
                let (dk_reset, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
                move || {
                    let is_blocked = blocked_ex.load(Ordering::SeqCst);
                    let dk = dk_reset.clone();
                    async move {
                        if is_blocked {
                            (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(serde_json::json!({
                                    "type": "error",
                                    "error": {
                                        "type": "overloaded_error",
                                        "message": "GuardBlocked: guard_blocked: scope=google_plan code=inference_dpop_required",
                                        "not_submitted": true
                                    }
                                })),
                            )
                                .into_response()
                        } else {
                            (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "access_token": "at-after-reset",
                                    "refresh_token": "rt-after-reset",
                                    "dpop_key": dk,
                                    "expires_at": "2026-12-18T15:00:00Z",
                                    "auth_issued_at": "2026-12-18T14:00:00Z"
                                })),
                            )
                                .into_response()
                        }
                    }
                }
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route(
            "/accounts/{id}/reset-google-plan",
            post(|| async { Json(serde_json::json!({ "reset": true })) }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, worker_router).await.unwrap() });

    let (app, store) = app_with_workers(vec![gw_core::config::WorkerConfig {
        instance: 5,
        listen: addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "AGY_GUARD".into(),
    }]);
    store.create_group("AGY_GUARD", "", "").unwrap();
    store
        .create_account("agy-guard-1", "AGY_GUARD", "agy", 2, r#"{"refresh_token":"1//agy"}"#)
        .unwrap();

    let start_body = serde_json::json!({
        "account_id": "agy-guard-1",
        "reauth": true,
        "provider": "google-plan",
        "allow_direct": true
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_body)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let state = json_body(resp).await["state"].as_str().unwrap().to_string();

    // 1) Worker returns 503 guard_blocked -> admin returns 503 AND preserves pending session
    let cb = format!("http://127.0.0.1:18472/oauth2callback?code=c-guard&state={state}");
    let (s1, v1) = complete(&app, &state, &cb).await;
    assert_eq!(s1, StatusCode::SERVICE_UNAVAILABLE);
    assert!(v1["error"]["message"]
        .as_str()
        .is_some_and(|m| m.contains("guard_blocked")));

    // 2) After resetting guard, retrying the exact same state+code succeeds without re-consent
    blocked.store(false, Ordering::SeqCst);
    let (s2, v2) = complete(&app, &state, &cb).await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(v2["google_plan_bound"], true);
}

#[tokio::test]
async fn import_google_plan_json_creates_pure_3p_merges_existing_agy_and_rejects_bare_rt() {
    let (app, store) = super::super::tests_support::app_with_workers(vec![]);
    store.create_group("AGY", "", "").unwrap();
    let (dpop1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let (dpop2, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    // 1) Bare RT without dpop_key -> rejected with clear 400
    let bad_payload = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "bare@gmail.com",
            "refresh_token": "1//0bare-rt"
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&bad_payload)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let err_v = json_body(resp).await;
    assert!(err_v["error"]["message"]
        .as_str()
        .is_some_and(|m| m.contains("dpop_key")));

    // 2) Brand-new pure-3P Ultra account (no AGY RT required!)
    let new_payload = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "pure3p.user@gmail.com",
            "sub": "sub-pure",
            "client_profile": "opencode",
            "refresh_token": "1//0gp-new",
            "access_token": "ya29.gp-new",
            "expires_at": 1799000000i64,
            "dpop_key": dpop1,
            "auth_issued_at": "2026-12-12T07:00:00Z"
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&new_payload)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = json_body(resp).await;
    assert_eq!(v["created"], 1);
    let row = store.get_account("agy-pure3p-user").unwrap().unwrap();
    assert_eq!(row.provider, "agy");
    let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
    assert!(extra.get("refresh_token").is_none());
    assert_eq!(extra["agy_disabled"], true);
    assert_eq!(extra["google_plan_enabled"], true);
    assert_eq!(extra["google_plan_refresh_token"], "1//0gp-new");
    assert_eq!(extra["google_plan_dpop_key"], dpop1);

    // 3) Existing AGY account with custom account_id matched by email -> merges 3P without touching AGY RT
    store
        .create_account(
            "my-custom-ultra",
            "AGY",
            "agy",
            2,
            r#"{"refresh_token":"1//0agy-primary","email":"dual@gmail.com","google_plan_enabled":false}"#,
        )
        .unwrap();
    let merge_payload = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "dual@gmail.com",
            "refresh_token": "1//0gp-merged",
            "dpop_key": dpop2,
            "auth_issued_at": "2026-12-12T07:10:00Z"
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&merge_payload)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mv = json_body(resp).await;
    assert_eq!(mv["merged"], 1);
    assert_eq!(mv["items"][0]["account_id"], "my-custom-ultra");
    let merged_row = store.get_account("my-custom-ultra").unwrap().unwrap();
    let m_extra: serde_json::Value = serde_json::from_str(&merged_row.extra).unwrap();
    assert_eq!(m_extra["refresh_token"], "1//0agy-primary");
    assert_eq!(m_extra["google_plan_refresh_token"], "1//0gp-merged");
    assert_eq!(m_extra["google_plan_dpop_key"], dpop2);
    // Preserves operator's explicit google_plan_enabled: false on merge
    assert_eq!(m_extra["google_plan_enabled"], false);

    // 4) Different email with same local-part slug -> derives -2 instead of cross-binding
    let collide_payload = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "pure3p.user@example.com",
            "refresh_token": "1//0gp-other",
            "dpop_key": dpop2
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&collide_payload)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cv = json_body(resp).await;
    assert_eq!(cv["created"], 1);
    assert_eq!(cv["items"][0]["account_id"], "agy-pure3p-user-2");
    assert_eq!(cv["items"][0]["import_lane"], "google-plan");
    // Verify M1: numeric Unix expires_at in step 2 was normalized to RFC3339 UTC string
    assert_eq!(
        extra["google_plan_expires_at"],
        gw_google_plan::auth::format_rfc3339_z(1799000000)
    );
    assert_eq!(v["items"][0]["import_lane"], "google-plan");
    assert_eq!(mv["items"][0]["import_lane"], "google-plan");
}

#[tokio::test]
async fn oauth_embed_on_agy_rejects_resurrection_after_concurrent_unbind() {
    use super::super::tests_support::app_with_workers;
    use axum::routing::{get, post};
    use axum::Json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let exchange_hits = Arc::new(AtomicUsize::new(0));
    let exchange_hits_w = exchange_hits.clone();
    let unbind_mid_flight: Arc<tokio::sync::Mutex<Option<Arc<gw_store::SqliteStore>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let unbind_mid_flight_w = unbind_mid_flight.clone();

    let worker_router = axum::Router::new()
        .route(
            "/health",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "capabilities": ["google_plan_embedded"]
                }))
            }),
        )
        .route(
            "/oauth/exchange",
            post({
                let (dk_stale, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
                move || {
                    let hits = exchange_hits_w.clone();
                    let mid = unbind_mid_flight_w.clone();
                    let dk = dk_stale.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        if let Some(store) = mid.lock().await.take() {
                            store.unbind_google_plan("agy-h2").unwrap();
                        }
                        Json(serde_json::json!({
                            "access_token": "at-stale",
                            "refresh_token": "rt-stale",
                            "dpop_key": dk,
                            "expires_at": "2026-12-18T15:00:00Z"
                        }))
                    }
                }
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route(
            "/accounts/{id}/reset-google-plan",
            post(|| async { Json(serde_json::json!({ "reset": true })) }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, worker_router).await.unwrap() });

    let (app, store) = app_with_workers(vec![gw_core::config::WorkerConfig {
        instance: 5,
        listen: addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "AGY_H2".into(),
    }]);
    store.create_group("AGY_H2", "", "").unwrap();
    store
        .create_account(
            "agy-h2",
            "AGY_H2",
            "agy",
            2,
            r#"{"refresh_token":"1//agy","google_plan_refresh_token":"1//gp-old","google_plan_dpop_key":"dk-old"}"#,
        )
        .unwrap();

    let start_body = serde_json::json!({
        "account_id": "agy-h2",
        "reauth": true,
        "provider": "google-plan",
        "allow_direct": true
    })
    .to_string();

    // 1) Pre-exchange unbind: oauth/complete MUST return 409 Conflict without calling /oauth/exchange
    let resp1 = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_body)))
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let state1 = json_body(resp1).await["state"].as_str().unwrap().to_string();

    let unbind_resp = app
        .clone()
        .oneshot(req("PATCH", "/accounts/agy-h2", Some(r#"{"unbind_google_plan":true}"#)))
        .await
        .unwrap();
    assert_eq!(unbind_resp.status(), StatusCode::OK);

    let cb1 = format!("http://127.0.0.1:18472/oauth2callback?code=c1&state={state1}");
    let (s1, v1) = complete(&app, &state1, &cb1).await;
    assert_eq!(s1, StatusCode::CONFLICT);
    assert!(v1["error"]["message"]
        .as_str()
        .is_some_and(|m| m.contains("3P 绑定状态已变更")));
    assert_eq!(exchange_hits.load(Ordering::SeqCst), 0, "换码前已检测到修订号变化，不应打 /oauth/exchange");
    assert!(!store.has_google_plan_bound_in_owner("AGY_H2").unwrap());

    // 2) Mid-exchange unbind: unbind happens while /oauth/exchange is in flight -> finish_oauth_account MUST reject with 409 and NOT resurrect!
    let resp2 = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_body)))
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let state2 = json_body(resp2).await["state"].as_str().unwrap().to_string();
    *unbind_mid_flight.lock().await = Some(store.clone());

    let cb2 = format!("http://127.0.0.1:18472/oauth2callback?code=c2&state={state2}");
    let (s2, v2) = complete(&app, &state2, &cb2).await;
    assert_eq!(s2, StatusCode::CONFLICT);
    assert!(v2["error"]["message"]
        .as_str()
        .is_some_and(|m| m.contains("3P 绑定状态已变更")));
    assert_eq!(exchange_hits.load(Ordering::SeqCst), 1);
    assert!(
        !store.has_google_plan_bound_in_owner("AGY_H2").unwrap(),
        "换码期间并发解绑后绝不能把 3P 凭据写回复活"
    );
}

#[tokio::test]
async fn oauth_complete_consumes_pending_session_on_503_guard_blocked_when_already_submitted() {
    use super::super::tests_support::app_with_workers;
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::Json;

    let worker_router = axum::Router::new()
        .route(
            "/health",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "capabilities": ["google_plan_embedded"]
                }))
            }),
        )
        .route(
            "/oauth/exchange",
            post(|| async {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({
                        "type": "error",
                        "error": {
                            "type": "overloaded_error",
                            "message": "GuardBlocked: guard_blocked: scope=google_plan code=step2_failed",
                            "not_submitted": false
                        }
                    })),
                )
                    .into_response()
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, worker_router).await.unwrap() });

    let (app, store) = app_with_workers(vec![gw_core::config::WorkerConfig {
        instance: 5,
        listen: addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "AGY_M7".into(),
    }]);
    store.create_group("AGY_M7", "", "").unwrap();
    store
        .create_account("agy-m7", "AGY_M7", "agy", 2, r#"{"refresh_token":"1//agy"}"#)
        .unwrap();

    let start_body = serde_json::json!({
        "account_id": "agy-m7",
        "reauth": true,
        "provider": "google-plan",
        "allow_direct": true
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_body)))
        .await
        .unwrap();
    let state = json_body(resp).await["state"].as_str().unwrap().to_string();
    let cb = format!("http://127.0.0.1:18472/oauth2callback?code=c-m7&state={state}");

    let (s1, _) = complete(&app, &state, &cb).await;
    assert_eq!(s1, StatusCode::SERVICE_UNAVAILABLE);

    // Second call MUST fail with 400 (session consumed because not_submitted == false)
    let (s2, _) = complete(&app, &state, &cb).await;
    assert_eq!(s2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn import_google_plan_json_preserves_host_proxy_isolates_groups_and_validates_explicit_id() {
    let (app, store) = super::super::tests_support::app_with_workers(vec![]);
    store.create_group("AGY_A", "", "").unwrap();
    store.create_group("AGY_B", "", "").unwrap();
    store.create_group("KIRO", "", "").unwrap();
    let (dpop1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let (dpop2, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    // Host AGY account in AGY_A with its own proxy
    store
        .create_account(
            "agy-host-a",
            "AGY_A",
            "agy",
            2,
            r#"{"refresh_token":"1//agy-a","email":"shared@gmail.com","proxy":"http://host-agy-proxy:8080"}"#,
        )
        .unwrap();
    // Same email AGY account in AGY_B (different group!)
    store
        .create_account(
            "agy-host-b",
            "AGY_B",
            "agy",
            2,
            r#"{"refresh_token":"1//agy-b","email":"othergroup@gmail.com"}"#,
        )
        .unwrap();
    // Non-AGY account
    store
        .create_account("kiro-1", "KIRO", "kiro", 2, r#"{"refresh_token":"k-rt"}"#)
        .unwrap();

    // 1a) P2-H9 / H2: AGY 主通道未关闭时，导入偏离宿主 proxy 的 batch_proxy 必须被拒绝跳过，不得写入双 IP 分裂
    let split_merge_req = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY_A",
        "batch_proxy": "http://3p-batch-proxy:9090",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "shared@gmail.com",
            "sub": "sub-a",
            "refresh_token": "1//gp-a",
            "access_token": "ya29.gp-a",
            "dpop_key": dpop1,
            "expires_at": "2026-12-20T12:34:56.789Z"
        }).to_string()
    })
    .to_string();
    let split_resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&split_merge_req)))
        .await
        .unwrap();
    assert_eq!(split_resp.status(), StatusCode::OK);
    let sv = json_body(split_resp).await;
    assert_eq!(sv["skipped"], 1, "活跃 AGY 主通道禁止偏离宿主 proxy 的 3P 批量代理");
    assert_eq!(sv["merged"], 0);
    let row_a_unmodified = store.get_account("agy-host-a").unwrap().unwrap();
    let ex_a0: serde_json::Value = serde_json::from_str(&row_a_unmodified.extra).unwrap();
    assert_eq!(ex_a0["proxy"], "http://host-agy-proxy:8080");
    assert!(ex_a0.get("google_plan_proxy").is_none());

    // 1b) H5 + M1 + H7 + H2: 与宿主 proxy 对齐的 batch_proxy 合法合并，保留宿主 AGY proxy、归一 RFC3339 expires_at、推进 google_plan_rev、标 import_lane
    let merge_req = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY_A",
        "batch_proxy": "http://host-agy-proxy:8080",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "shared@gmail.com",
            "sub": "sub-a",
            "refresh_token": "1//gp-a",
            "access_token": "ya29.gp-a",
            "dpop_key": dpop1,
            "expires_at": "2026-12-20T12:34:56.789Z"
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&merge_req)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = json_body(resp).await;
    assert_eq!(v["merged"], 1);
    assert_eq!(v["items"][0]["account_id"], "agy-host-a");
    assert_eq!(v["items"][0]["import_lane"], "google-plan");
    let row_a = store.get_account("agy-host-a").unwrap().unwrap();
    let ex_a: serde_json::Value = serde_json::from_str(&row_a.extra).unwrap();
    assert_eq!(ex_a["proxy"], "http://host-agy-proxy:8080", "H5: 不得覆盖宿主 AGY proxy");
    assert_eq!(ex_a["google_plan_proxy"], "http://host-agy-proxy:8080");
    assert_eq!(ex_a["google_plan_expires_at"], "2026-12-20T12:34:56Z");
    assert!(ex_a["google_plan_rev"].as_str().is_some_and(|s| !s.is_empty()));

    // 2) H6 cross-group isolation: importing othergroup@gmail.com into AGY_A MUST NOT touch agy-host-b in AGY_B
    let cross_req = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY_A",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "othergroup@gmail.com",
            "refresh_token": "1//gp-cross",
            "dpop_key": dpop2
        }).to_string()
    })
    .to_string();
    let resp_c = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&cross_req)))
        .await
        .unwrap();
    assert_eq!(resp_c.status(), StatusCode::OK);
    let vc = json_body(resp_c).await;
    assert_eq!(vc["created"], 1);
    assert_eq!(vc["items"][0]["account_id"], "agy-othergroup");
    assert_eq!(vc["items"][0]["import_lane"], "google-plan");
    let row_b = store.get_account("agy-host-b").unwrap().unwrap();
    assert!(!row_b.extra.contains("google_plan_refresh_token"), "跨组账号绝不能被污染");

    // 3) H6 ambiguous email within same group -> skipped with clear reason
    store
        .create_account("dup-1", "AGY_A", "agy", 2, r#"{"email":"dup@gmail.com"}"#)
        .unwrap();
    store
        .create_account("dup-2", "AGY_A", "agy", 2, r#"{"email":"dup@gmail.com"}"#)
        .unwrap();
    let ambig_req = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY_A",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "dup@gmail.com",
            "refresh_token": "1//gp-dup",
            "dpop_key": dpop1
        }).to_string()
    })
    .to_string();
    let v_amb = json_body(
        app.clone()
            .oneshot(req("POST", "/accounts/import", Some(&ambig_req)))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(v_amb["skipped"], 1);
    assert!(v_amb["items"][0]["reason"]
        .as_str()
        .is_some_and(|r| r.contains("显式指定 account_id")));

    // 4) H6 explicit account_id conflict checks: wrong group, non-AGY provider, sub conflict
    for (explicit_id, sub, email, expected_substr) in [
        ("agy-host-b", "sub-x", "othergroup@gmail.com", "不一致"),
        ("kiro-1", "sub-x", "k@gmail.com", "不是 AGY 账号"),
        ("agy-host-a", "sub-different", "shared@gmail.com", "不同 Google sub"),
    ] {
        let body = serde_json::json!({
            "allow_direct": true,
            "group_name": "AGY_A",
            "json": serde_json::json!({
                "type": "google-plan",
                "account_id": explicit_id,
                "sub": sub,
                "email": email,
                "refresh_token": "1//gp-exp",
                "dpop_key": dpop2
            }).to_string()
        })
        .to_string();
        let vr = json_body(
            app.clone()
                .oneshot(req("POST", "/accounts/import", Some(&body)))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(vr["skipped"], 1, "explicit conflict for {explicit_id}: {vr}");
        assert!(
            vr["items"][0]["reason"]
                .as_str()
                .is_some_and(|r| r.contains(expected_substr)),
            "unexpected reason for {explicit_id}: {vr}"
        );
    }

    // 5) H6 derived ID collision with another group's existing account_id derives -2 cleanly
    store
        .create_account(
            "agy-collide-grp",
            "AGY_B",
            "agy",
            2,
            r#"{"email":"collide.grp@gmail.com"}"#,
        )
        .unwrap();
    let derive_req = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY_A",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "collide.grp@gmail.com",
            "refresh_token": "1//gp-derive",
            "dpop_key": dpop2
        }).to_string()
    })
    .to_string();
    let vd = json_body(
        app.oneshot(req("POST", "/accounts/import", Some(&derive_req)))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(vd["created"], 1);
    assert_eq!(vd["items"][0]["account_id"], "agy-collide-grp-2");
}

#[tokio::test]
async fn import_google_plan_validates_agy_group_expires_at_and_batch_proxy_precedence() {
    let (app, store) = super::super::tests_support::app_with_workers(vec![]);
    store.create_group("AGY", "", "").unwrap();
    store.create_group("KIRO", "", "").unwrap();
    store
        .create_account("kiro-existing", "KIRO", "kiro", 2, r#"{"refresh_token":"k"}"#)
        .unwrap();
    let (dpop1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    // 1) M-13: importing 3P into a non-AGY group is rejected with 400
    let wrong_grp = serde_json::json!({
        "group_name": "KIRO",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "u1@gmail.com",
            "refresh_token": "1//gp-1",
            "dpop_key": dpop1
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&wrong_grp)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = json_body(resp).await;
    assert!(body["error"]["message"]
        .as_str()
        .is_some_and(|m| m.contains("AGY 分组")));

    // 2) M-09: explicit unparseable expires_at returns 400
    let bad_exp = serde_json::json!({
        "group_name": "AGY",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "u2@gmail.com",
            "refresh_token": "1//gp-2",
            "dpop_key": dpop1,
            "expires_at": "not-a-timestamp"
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&bad_exp)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 3) M-09 + M-01: RFC3339 +08:00 offset normalizes to UTC Z, and batch_proxy overrides JSON google_plan_proxy on creation
    let good = serde_json::json!({
        "group_name": "AGY",
        "batch_proxy": "http://batch-wins:9999",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "u3@gmail.com",
            "refresh_token": "1//gp-3",
            "dpop_key": dpop1,
            "google_plan_proxy": "http://json-loses:8888",
            "expires_at": "2026-12-20T20:34:56+08:00"
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&good)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let row = store.get_account("agy-u3").unwrap().unwrap();
    let ex: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
    assert_eq!(ex["google_plan_expires_at"], "2026-12-20T12:34:56Z");
    assert_eq!(ex["google_plan_proxy"], "http://batch-wins:9999");
    assert_eq!(ex["proxy"], "http://batch-wins:9999");
}

#[tokio::test]
async fn oauth_complete_does_not_restore_pending_after_post_delivery_disconnect() {
    // TCP listener that accepts connection and immediately drops it (non-connect error -> uncertain delivery)
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    let w = gw_core::config::WorkerConfig {
        instance: 1,
        listen: addr.to_string(),
        account_group: "AGY".into(),
        egress: gw_core::config::EgressConfig::Direct,
    };
    let (app, store) = super::super::tests_support::app_with_workers(vec![w]);
    store.create_group("AGY", "", "").unwrap();
    store
        .create_account("agy-m08", "AGY", "agy", 2, r#"{"refresh_token":"1//agy"}"#)
        .unwrap();
    let state_key = format!("state-m08-{}", uuid::Uuid::new_v4());
    super::insert_pending(
        state_key.clone(),
        super::PendingOAuth {
            provider: "google-plan".into(),
            verifier: "v".into(),
            nonce: Some("n".into()),
            redirect_uri: Some("http://127.0.0.1:1/cb".into()),
            client_profile: None,
            existing_dpop_key: None,
            codex_identity: None,
            direct_mint_only: false,
            reauth: true,
            embed_on_agy: true,
            expected_gp_rev: None,
            was_gp_bound: false,
            expected_created_at: None,
            proxy: None,
            egress_lease: None,
            node: None,
            account_id: "agy-m08".into(),
            group: "AGY".into(),
            max_concurrency: 2,
            created_at: std::time::Instant::now(),
        },
    );
    let body = serde_json::json!({
        "state": state_key,
        "code": format!("4/0A-uncertain#{state_key}")
    })
    .to_string();
    let resp1 = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/complete", Some(&body)))
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::GATEWAY_TIMEOUT);
    // Session must NOT have been restored
    assert!(super::take_pending(&state_key).is_none());
}

#[tokio::test]
async fn import_google_plan_validates_auth_issued_at_and_only_resets_worker_on_credential_rotation() {
    use super::super::tests_support::app_with_workers;
    use axum::routing::{get, post};
    use axum::Json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let reset_gp_hits = Arc::new(AtomicUsize::new(0));
    let reset_gp_hits_w = reset_gp_hits.clone();

    let worker_router = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "capabilities": ["google_plan_embedded"],
                    "google_plan_control": true
                }))
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route(
            "/accounts/{id}/reset-google-plan",
            post(move || {
                reset_gp_hits_w.fetch_add(1, Ordering::SeqCst);
                async { Json(serde_json::json!({ "reset": true })) }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, worker_router).await.unwrap() });

    let (app, store) = app_with_workers(vec![gw_core::config::WorkerConfig {
        instance: 5,
        listen: addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "AGY_P08".into(),
    }]);
    store.create_group("AGY_P08", "", "").unwrap();
    let (dpop1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    // 1) Unparseable explicit auth_issued_at -> 400
    let bad_issued = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY_P08",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "p08@gmail.com",
            "refresh_token": "1//gp-p08",
            "dpop_key": dpop1,
            "auth_issued_at": "not-a-valid-date"
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&bad_issued)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 2) Initial creation with RFC3339 +08:00 offset -> normalized to UTC Z
    let create_req = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY_P08",
        "json": serde_json::json!({
            "type": "google-plan",
            "account_id": "agy-p08",
            "email": "p08@gmail.com",
            "refresh_token": "1//gp-p08-v1",
            "dpop_key": dpop1,
            "auth_issued_at": "2026-12-12T15:30:00+08:00"
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&create_req)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let row = store.get_account("agy-p08").unwrap().unwrap();
    let ex: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
    assert_eq!(ex["google_plan_auth_issued_at"], "2026-12-12T07:30:00Z");
    assert_eq!(reset_gp_hits.load(Ordering::SeqCst), 0);

    // 3) Metadata-only merge (same RT + DPoP, only adding proxy / changing profile) -> merged, NO reset-google-plan
    let meta_req = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY_P08",
        "json": serde_json::json!({
            "type": "google-plan",
            "account_id": "agy-p08",
            "email": "p08@gmail.com",
            "refresh_token": "1//gp-p08-v1",
            "dpop_key": dpop1,
            "google_plan_proxy": "http://meta-proxy:8080"
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&meta_req)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mv = json_body(resp).await;
    assert_eq!(mv["merged"], 1);
    assert_eq!(
        reset_gp_hits.load(Ordering::SeqCst),
        0,
        "仅元数据合并不得触发 /reset-google-plan"
    );

    // 4) Exact duplicate re-import (without explicit auth_issued_at) -> duplicate, NO reset-google-plan
    let dup_resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&meta_req)))
        .await
        .unwrap();
    assert_eq!(dup_resp.status(), StatusCode::OK);
    let dv = json_body(dup_resp).await;
    assert_eq!(dv["duplicate"], 1);
    assert_eq!(reset_gp_hits.load(Ordering::SeqCst), 0);

    // 5) Credential rotation (new RT + Unix integer auth_issued_at) -> merged AND pokes /reset-google-plan
    let rotate_req = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY_P08",
        "json": serde_json::json!({
            "type": "google-plan",
            "account_id": "agy-p08",
            "email": "p08@gmail.com",
            "refresh_token": "1//gp-p08-v2",
            "dpop_key": dpop1,
            "auth_issued_at": 1797100000i64
        }).to_string()
    })
    .to_string();
    let rot_resp = app
        .oneshot(req("POST", "/accounts/import", Some(&rotate_req)))
        .await
        .unwrap();
    assert_eq!(rot_resp.status(), StatusCode::OK);
    let rv = json_body(rot_resp).await;
    assert_eq!(rv["merged"], 1);
    assert_eq!(
        reset_gp_hits.load(Ordering::SeqCst),
        1,
        "凭据轮换合并必须触发 /reset-google-plan"
    );
    let row2 = store.get_account("agy-p08").unwrap().unwrap();
    let ex2: serde_json::Value = serde_json::from_str(&row2.extra).unwrap();
    assert_eq!(
        ex2["google_plan_auth_issued_at"],
        gw_google_plan::auth::format_rfc3339_z(1797100000)
    );
}

#[tokio::test]
async fn google_plan_capability_gates_import_agy_disabled_and_oauth_start() {
    use super::super::tests_support::app_with_workers;
    use axum::routing::{get, post};
    use axum::Json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let (dpop1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    // 1) Legacy AGY worker without google_plan_embedded capability
    let legacy_agy = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async { Json(serde_json::json!({ "provider": "agy", "capabilities": [] })) }),
        )
        .route(
            "/health",
            get(|| async { Json(serde_json::json!({ "provider": "agy", "capabilities": [] })) }),
        );
    let l_legacy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_legacy = l_legacy.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_legacy, legacy_agy).await.unwrap() });

    // 2) Upgraded AGY worker advertising google_plan_embedded on /settings-sync (should NOT call /health)
    let upgraded_health_hits = Arc::new(AtomicUsize::new(0));
    let upgraded_health_hits_w = upgraded_health_hits.clone();
    let upgraded_agy = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "capabilities": ["google_plan_embedded"],
                    "google_plan_control": true
                }))
            }),
        )
        .route(
            "/health",
            get(move || {
                upgraded_health_hits_w.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(serde_json::json!({
                        "provider": "agy",
                        "capabilities": ["google_plan_embedded"]
                    }))
                }
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }));
    let l_up = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_up = l_up.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_up, upgraded_agy).await.unwrap() });

    // 3) Standalone google-plan worker with google_plan_control: false
    let gp_no_ctrl = axum::Router::new().route(
        "/settings-sync",
        get(|| async {
            Json(serde_json::json!({
                "provider": "google-plan",
                "capabilities": [],
                "google_plan_control": false
            }))
        }),
    );
    let l_gp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_gp = l_gp.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_gp, gp_no_ctrl).await.unwrap() });

    let (app, store) = app_with_workers(vec![
        gw_core::config::WorkerConfig {
            instance: 1,
            listen: a_legacy.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_OLD".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 2,
            listen: a_up.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_NEW".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 3,
            listen: a_gp.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "GP_NO_CTRL".into(),
        },
    ]);
    store.create_group("AGY_OLD", "", "").unwrap();
    store.create_group("AGY_NEW", "", "").unwrap();
    store.create_group("GP_NO_CTRL", "", "").unwrap();
    store
        .create_account("agy-old-1", "AGY_OLD", "agy", 2, r#"{"refresh_token":"1//old"}"#)
        .unwrap();
    store
        .create_account("agy-new-1", "AGY_NEW", "agy", 2, r#"{"refresh_token":"1//new"}"#)
        .unwrap();

    // Legacy group rejects 3P import
    let imp_old = serde_json::json!({
        "group_name": "AGY_OLD",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "old@gmail.com",
            "refresh_token": "1//gp",
            "dpop_key": dpop1
        }).to_string()
    })
    .to_string();
    let r = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&imp_old)))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // Legacy group rejects agy_disabled: true without touching DB
    let r = app
        .clone()
        .oneshot(req(
            "PATCH",
            "/accounts/agy-old-1",
            Some(r#"{"max_concurrency":9,"agy_disabled":true}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(store.get_account("agy-old-1").unwrap().unwrap().max_concurrency, 2);

    // Upgraded group allows 3P import, agy_disabled: true, and oauth_start WITHOUT hitting /health
    let imp_new = serde_json::json!({
        "group_name": "AGY_NEW",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "new@gmail.com",
            "refresh_token": "1//gp",
            "dpop_key": dpop1
        }).to_string()
    })
    .to_string();
    assert_eq!(
        app.clone()
            .oneshot(req("POST", "/accounts/import", Some(&imp_new)))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        app.clone()
            .oneshot(req("PATCH", "/accounts/agy-new-1", Some(r#"{"agy_disabled":true}"#)))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let oauth_agy = serde_json::json!({
        "account_id": "agy-new-1",
        "reauth": true,
        "provider": "google-plan",
        "allow_direct": true
    })
    .to_string();
    assert_eq!(
        app.clone()
            .oneshot(req("POST", "/accounts/oauth/start", Some(&oauth_agy)))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        upgraded_health_hits.load(Ordering::SeqCst),
        0,
        "新版 worker 在 /settings-sync 已声明 provider+capabilities，不得回落重接口 /health"
    );

    // Standalone google-plan worker with google_plan_control=false -> oauth_start rejected with 400
    let oauth_gp = serde_json::json!({
        "account_id": "gp-no-ctrl-1",
        "group": "GP_NO_CTRL"
    })
    .to_string();
    let r = app
        .oneshot(req("POST", "/accounts/oauth/start", Some(&oauth_gp)))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let v = json_body(r).await;
    assert!(v["error"]["message"]
        .as_str()
        .is_some_and(|m| m.contains("google_plan_control")));
}

#[tokio::test]
async fn patch_account_prevalidates_all_fields_before_db_write_and_supports_gp_proxy_url() {
    let (app, store) = super::super::tests_support::app();
    store.create_group("AGY", "", "").unwrap();
    store
        .create_account("agy-p1", "AGY", "agy", 2, r#"{"refresh_token":"1//agy"}"#)
        .unwrap();

    // 1) create_account rejects invalid extra.google_plan_proxy
    let bad_create = serde_json::json!({
        "account_id": "agy-bad-create",
        "group": "AGY",
        "provider": "agy",
        "extra": { "google_plan_proxy": "not a url" }
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts", Some(&bad_create)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 2) PATCH with valid max_concurrency + invalid field -> 400 AND max_concurrency NOT partially written
    // (审查 S4:不带 scheme 的主机名同 main 按 http 代理接受,故非法代理改用带空格、无法解析的串)
    for bad_patch in [
        r#"{"max_concurrency":9,"proxy_url":"not a proxy"}"#,
        r#"{"max_concurrency":9,"google_plan_proxy_url":"not a proxy"}"#,
        r#"{"max_concurrency":9,"model_allowlist":"*"}"#,
        r#"{"max_concurrency":9,"driver":"bogus"}"#,
        r#"{"max_concurrency":9,"pool":"bogus"}"#,
        r#"{"max_concurrency":9,"extra_merge":true,"extra":{"google_plan_proxy":"not a proxy"}}"#,
        r#"{"max_concurrency":9,"extra_merge":true,"extra":{"proxy":"not a proxy"}}"#,
    ] {
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/agy-p1", Some(bad_patch)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "expected 400 for {bad_patch}");
        assert_eq!(
            store.get_account("agy-p1").unwrap().unwrap().max_concurrency,
            2,
            "400 时不得发生部分写入: {bad_patch}"
        );
    }

    // 2b) Masked google_plan_proxy_url on account WITHOUT google_plan_proxy -> 400 without mutating DB
    for bad_sentinel in [
        r#"{"max_concurrency":9,"google_plan_proxy_url":"***"}"#,
        r#"{"max_concurrency":9,"google_plan_proxy_url":"http://u:***@gp-proxy:8080"}"#,
    ] {
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/agy-p1", Some(bad_sentinel)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "expected 400 for {bad_sentinel}");
        assert_eq!(
            store.get_account("agy-p1").unwrap().unwrap().max_concurrency,
            2,
            "无现有 google_plan_proxy 时掩码哨兵必须 400 且不改库: {bad_sentinel}"
        );
        let raw0: serde_json::Value =
            serde_json::from_str(&store.get_account("agy-p1").unwrap().unwrap().extra).unwrap();
        assert!(raw0.get("google_plan_proxy").is_none());
    }

    // 3) H2: AGY 主通道未关闭时，设置偏离宿主 proxy 的 google_plan_proxy_url 必须 400 拒绝（防双 IP 分裂）。
    let split_resp = app
        .clone()
        .oneshot(req(
            "PATCH",
            "/accounts/agy-p1",
            Some(r#"{"max_concurrency":9,"google_plan_proxy_url":"http://u:secret@gp-proxy:8080"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(split_resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(store.get_account("agy-p1").unwrap().unwrap().max_concurrency, 2);

    // 先置 agy_disabled=true 关闭 AGY 主通道后，google_plan_proxy_url 允许设置、精确脱敏哨兵保留、其余 400、空串清除。
    let set_resp = app
        .clone()
        .oneshot(req(
            "PATCH",
            "/accounts/agy-p1",
            Some(r#"{"agy_disabled":true,"google_plan_proxy_url":"  http://u:secret@gp-proxy:8080  "}"#),
        ))
        .await
        .unwrap();
    assert_eq!(set_resp.status(), StatusCode::OK);
    let set_view = json_body(set_resp).await;
    assert_eq!(set_view["extra"]["google_plan_proxy"], "http://u:***@gp-proxy:8080");
    let raw1: serde_json::Value =
        serde_json::from_str(&store.get_account("agy-p1").unwrap().unwrap().extra).unwrap();
    assert_eq!(raw1["google_plan_proxy"], "http://u:secret@gp-proxy:8080");

    // Exact redact_proxy_url match returns 200 and preserves existing value
    let keep_resp = app
        .clone()
        .oneshot(req(
            "PATCH",
            "/accounts/agy-p1",
            Some(r#"{"google_plan_proxy_url":"http://u:***@gp-proxy:8080"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(keep_resp.status(), StatusCode::OK);
    let raw_keep: serde_json::Value =
        serde_json::from_str(&store.get_account("agy-p1").unwrap().unwrap().extra).unwrap();
    assert_eq!(raw_keep["google_plan_proxy"], "http://u:secret@gp-proxy:8080");

    // Bare "***" and edited masked host/port return 400 without mutating DB
    for bad_masked in [
        r#"{"max_concurrency":9,"google_plan_proxy_url":"***"}"#,
        r#"{"max_concurrency":9,"google_plan_proxy_url":"http://u:***@other:9090"}"#,
    ] {
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/agy-p1", Some(bad_masked)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "expected 400 for {bad_masked}");
        let row_after = store.get_account("agy-p1").unwrap().unwrap();
        assert_eq!(row_after.max_concurrency, 2, "400 时不得发生部分写入: {bad_masked}");
        let raw_after: serde_json::Value = serde_json::from_str(&row_after.extra).unwrap();
        assert_eq!(raw_after["google_plan_proxy"], "http://u:secret@gp-proxy:8080");
    }

    // Empty string clears google_plan_proxy
    let clear_resp = app
        .clone()
        .oneshot(req("PATCH", "/accounts/agy-p1", Some(r#"{"google_plan_proxy_url":""}"#)))
        .await
        .unwrap();
    assert_eq!(clear_resp.status(), StatusCode::OK);
    let raw_clear: serde_json::Value =
        serde_json::from_str(&store.get_account("agy-p1").unwrap().unwrap().extra).unwrap();
    assert!(raw_clear["google_plan_proxy"].is_null());

    // After clearing, masked URL is rejected with 400 without mutating DB
    let after_clear_masked = app
        .oneshot(req(
            "PATCH",
            "/accounts/agy-p1",
            Some(r#"{"max_concurrency":9,"google_plan_proxy_url":"http://u:***@gp-proxy:8080"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(after_clear_masked.status(), StatusCode::BAD_REQUEST);
    assert_eq!(store.get_account("agy-p1").unwrap().unwrap().max_concurrency, 2);
}

#[tokio::test]
async fn oauth_complete_ignores_404_worker_and_breaks_after_upstream_delivery() {
    use super::super::tests_support::app_with_workers;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::Json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    // Scenario 1: worker 1 -> 404, worker 2 -> 503 guard_blocked (not_submitted=true) => preserves pending session
    let w404 = axum::Router::new();
    let l404 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a404 = l404.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l404, w404).await.unwrap() });

    let w_guard = axum::Router::new().route(
        "/oauth/exchange",
        post(|| async {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": "overloaded_error",
                        "message": "guard_blocked: protocol guard",
                        "not_submitted": true
                    }
                })),
            )
                .into_response()
        }),
    );
    let l_guard = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_guard = l_guard.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_guard, w_guard).await.unwrap() });

    let (app1, store1) = app_with_workers(vec![
        gw_core::config::WorkerConfig {
            instance: 1,
            listen: a404.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_F1".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 2,
            listen: a_guard.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_F1".into(),
        },
    ]);
    store1.create_group("AGY_F1", "", "").unwrap();
    store1
        .create_account("agy-f1", "AGY_F1", "agy", 2, r#"{"refresh_token":"1//agy"}"#)
        .unwrap();
    let state1 = format!("state-f1-{}", uuid::Uuid::new_v4());
    super::insert_pending(
        state1.clone(),
        super::PendingOAuth {
            provider: "google-plan".into(),
            verifier: "v".into(),
            nonce: Some("n".into()),
            redirect_uri: Some("http://127.0.0.1:1/cb".into()),
            client_profile: None,
            existing_dpop_key: None,
            codex_identity: None,
            direct_mint_only: false,
            reauth: true,
            embed_on_agy: true,
            expected_gp_rev: None,
            was_gp_bound: false,
            expected_created_at: None,
            proxy: None,
            egress_lease: None,
            node: None,
            account_id: "agy-f1".into(),
            group: "AGY_F1".into(),
            max_concurrency: 2,
            created_at: std::time::Instant::now(),
        },
    );
    let (s1, _) = complete(&app1, &state1, &format!("code-1#{state1}")).await;
    assert_eq!(s1, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        super::take_pending(&state1).is_some(),
        "worker1 的 404 不得污染 any_delivered_to_upstream，503 not_submitted 会话必须保留"
    );

    // Scenario 2: worker 1 -> 400 (delivered to upstream), worker 2 MUST NOT be called
    let w2_hits = Arc::new(AtomicUsize::new(0));
    let w2_hits_c = w2_hits.clone();
    let w_bad = axum::Router::new().route(
        "/oauth/exchange",
        post(|| async {
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": { "message": "invalid_grant" } })),
            )
                .into_response()
        }),
    );
    let l_bad = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_bad = l_bad.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_bad, w_bad).await.unwrap() });

    let w_second = axum::Router::new().route(
        "/oauth/exchange",
        post(move || {
            w2_hits_c.fetch_add(1, Ordering::SeqCst);
            async { Json(serde_json::json!({ "refresh_token": "should-never-run" })) }
        }),
    );
    let l_second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_second = l_second.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_second, w_second).await.unwrap() });

    let (app2, store2) = app_with_workers(vec![
        gw_core::config::WorkerConfig {
            instance: 1,
            listen: a_bad.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_F2".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 2,
            listen: a_second.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_F2".into(),
        },
    ]);
    store2.create_group("AGY_F2", "", "").unwrap();
    store2
        .create_account("agy-f2", "AGY_F2", "agy", 2, r#"{"refresh_token":"1//agy"}"#)
        .unwrap();
    let state2 = format!("state-f2-{}", uuid::Uuid::new_v4());
    super::insert_pending(
        state2.clone(),
        super::PendingOAuth {
            provider: "google-plan".into(),
            verifier: "v".into(),
            nonce: Some("n".into()),
            redirect_uri: Some("http://127.0.0.1:1/cb".into()),
            client_profile: None,
            existing_dpop_key: None,
            codex_identity: None,
            direct_mint_only: false,
            reauth: true,
            embed_on_agy: true,
            expected_gp_rev: None,
            was_gp_bound: false,
            expected_created_at: None,
            proxy: None,
            egress_lease: None,
            node: None,
            account_id: "agy-f2".into(),
            group: "AGY_F2".into(),
            max_concurrency: 2,
            created_at: std::time::Instant::now(),
        },
    );
    let (s2, _) = complete(&app2, &state2, &format!("code-2#{state2}")).await;
    assert_eq!(s2, StatusCode::BAD_REQUEST);
    assert_eq!(
        w2_hits.load(Ordering::SeqCst),
        0,
        "code 已递交上游后必须立即 break，绝不能向第二个 worker 重放"
    );
    assert!(super::take_pending(&state2).is_none());
}

#[tokio::test]
async fn import_pure_3p_with_google_plan_proxy_skips_egress_picker() {
    let (app, store) = super::super::tests_support::app();
    store.create_group("AGY", "", "").unwrap();
    store
        .upsert_settings(&serde_json::json!({ "egress_pool": ["http://pool-unused:9999"] }).to_string())
        .unwrap();
    let (dpop1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    let payload = serde_json::json!({
        "group_name": "AGY",
        "egress": "auto",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "gpproxy@gmail.com",
            "refresh_token": "1//gp-only",
            "dpop_key": dpop1,
            "google_plan_proxy": "http://dedicated-3p:8080"
        }).to_string()
    })
    .to_string();
    let resp = app
        .oneshot(req("POST", "/accounts/import", Some(&payload)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let row = store.get_account("agy-gpproxy").unwrap().unwrap();
    let ex: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
    assert_eq!(ex["google_plan_proxy"], "http://dedicated-3p:8080");
    assert!(
        ex.get("proxy").is_none(),
        "纯 3P 导入已带 google_plan_proxy 时不应调用 egress_picker 写入无用的 extra.proxy: {ex}"
    );
}

#[tokio::test]
async fn oauth_complete_breaks_immediately_on_503_guard_blocked_without_calling_second_worker() {
    use super::super::tests_support::app_with_workers;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::Json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let w1_guard = axum::Router::new().route(
        "/oauth/exchange",
        post(|| async {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": "overloaded_error",
                        "message": "guard_blocked: protocol guard tripped on worker 1",
                        "not_submitted": true
                    }
                })),
            )
                .into_response()
        }),
    );
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a1 = l1.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l1, w1_guard).await.unwrap() });

    let w2_calls = Arc::new(AtomicUsize::new(0));
    let w2_calls_c = w2_calls.clone();
    let w2_ok = axum::Router::new().route(
        "/oauth/exchange",
        post(move || {
            w2_calls_c.fetch_add(1, Ordering::SeqCst);
            async {
                Json(serde_json::json!({
                    "refresh_token": "1//should-never-bypass-guard",
                    "dpop_key": "{}"
                }))
            }
        }),
    );
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a2 = l2.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l2, w2_ok).await.unwrap() });

    let (app, store) = app_with_workers(vec![
        gw_core::config::WorkerConfig {
            instance: 1,
            listen: a1.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_G1".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 2,
            listen: a2.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_G1".into(),
        },
    ]);
    store.create_group("AGY_G1", "", "").unwrap();
    store
        .create_account("agy-g1", "AGY_G1", "agy", 2, r#"{"refresh_token":"1//agy"}"#)
        .unwrap();

    let state = format!("state-guard-halt-{}", uuid::Uuid::new_v4());
    super::insert_pending(
        state.clone(),
        super::PendingOAuth {
            provider: "google-plan".into(),
            verifier: "v".into(),
            nonce: Some("n".into()),
            redirect_uri: Some("http://127.0.0.1:1/cb".into()),
            client_profile: None,
            existing_dpop_key: None,
            codex_identity: None,
            direct_mint_only: false,
            reauth: true,
            embed_on_agy: true,
            expected_gp_rev: None,
            was_gp_bound: false,
            expected_created_at: None,
            proxy: None,
            egress_lease: None,
            node: None,
            account_id: "agy-g1".into(),
            group: "AGY_G1".into(),
            max_concurrency: 2,
            created_at: std::time::Instant::now(),
        },
    );

    let (status, body) = complete(&app, &state, &format!("code-guard-1#{state}")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("guard_blocked")),
        "unexpected error body: {body}"
    );
    assert_eq!(
        w2_calls.load(Ordering::SeqCst),
        0,
        "Worker 1 触发 guard_blocked 后必须立即 break，绝不能把 code 扇出给 Worker 2"
    );
    assert!(
        super::take_pending(&state).is_some(),
        "503 guard_blocked (not_submitted=true) 必须保留 pending 会话供重试"
    );
}

#[tokio::test]
async fn patch_account_group_move_rejects_agy_3p_or_disabled_to_legacy_group() {
    use super::super::tests_support::app_with_workers;
    use axum::routing::{get, post};
    use axum::Json;

    let (dpop1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    let legacy_agy = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async { Json(serde_json::json!({ "provider": "agy", "capabilities": [] })) }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }));
    let l_old = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_old = l_old.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_old, legacy_agy).await.unwrap() });

    let upgraded_agy = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "capabilities": ["google_plan_embedded"]
                }))
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }));
    let l_new = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_new = l_new.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_new, upgraded_agy).await.unwrap() });

    let (app, store) = app_with_workers(vec![
        gw_core::config::WorkerConfig {
            instance: 1,
            listen: a_old.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_OLD".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 2,
            listen: a_new.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_NEW".into(),
        },
    ]);
    store.create_group("AGY_OLD", "", "").unwrap();
    store.create_group("AGY_NEW", "", "").unwrap();
    store.create_group("AGY_PLAIN_SRC", "", "").unwrap();
    store.create_group("AGY_UNBIND_SRC", "", "").unwrap();

    let pure_3p_extra = serde_json::json!({
        "google_plan_refresh_token": "1//gp-pure",
        "google_plan_dpop_key": dpop1,
        "agy_disabled": true
    })
    .to_string();
    let gp_bound_extra = serde_json::json!({
        "refresh_token": "1//agy-bound",
        "google_plan_refresh_token": "1//gp-bound",
        "google_plan_dpop_key": dpop1
    })
    .to_string();
    store
        .create_account("agy-pure-3p", "AGY_NEW", "agy", 2, &pure_3p_extra)
        .unwrap();
    store
        .create_account("agy-no-creds", "AGY_NEW", "agy", 2, "{}")
        .unwrap();
    store
        .create_account(
            "agy-disabled-only",
            "AGY_NEW",
            "agy",
            2,
            r#"{"refresh_token":"1//agy-dis","agy_disabled":true}"#,
        )
        .unwrap();
    store
        .create_account("agy-gp-bound", "AGY_UNBIND_SRC", "agy", 2, &gp_bound_extra)
        .unwrap();
    store
        .create_account(
            "agy-plain",
            "AGY_PLAIN_SRC",
            "agy",
            2,
            r#"{"refresh_token":"1//agy-plain"}"#,
        )
        .unwrap();

    for (blocked_id, orig_group) in [
        ("agy-pure-3p", "AGY_NEW"),
        ("agy-no-creds", "AGY_NEW"),
        ("agy-disabled-only", "AGY_NEW"),
        ("agy-gp-bound", "AGY_UNBIND_SRC"),
    ] {
        let resp = app
            .clone()
            .oneshot(req(
                "PATCH",
                &format!("/accounts/{blocked_id}"),
                Some(r#"{"group_name":"AGY_OLD"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "moving {blocked_id} to legacy AGY_OLD must be rejected with 400"
        );
        assert_eq!(
            store.get_account(blocked_id).unwrap().unwrap().group_name,
            orig_group,
            "{blocked_id} must remain in {orig_group} after rejected move"
        );
    }

    // Plain AGY account with refresh_token and no 3P/agy_disabled can still move to AGY_OLD
    let ok_resp = app
        .clone()
        .oneshot(req("PATCH", "/accounts/agy-plain", Some(r#"{"group_name":"AGY_OLD"}"#)))
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    assert_eq!(store.get_account("agy-plain").unwrap().unwrap().group_name, "AGY_OLD");

    // Unbinding 3P while moving a dual-bound account to AGY_OLD succeeds
    let unbind_move = app
        .oneshot(req(
            "PATCH",
            "/accounts/agy-gp-bound",
            Some(r#"{"group_name":"AGY_OLD","unbind_google_plan":true}"#),
        ))
        .await
        .unwrap();
    assert_eq!(unbind_move.status(), StatusCode::OK);
    assert_eq!(
        store.get_account("agy-gp-bound").unwrap().unwrap().group_name,
        "AGY_OLD"
    );
}

#[tokio::test]
async fn import_google_plan_namespace_isolation_and_mixed_key_rejection() {
    let (app, store) = app();
    store.create_group("AGY", "", "").unwrap();
    let (dpop1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let (dpop2, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    // 1) Hybrid AGY+3P JSON: must read ONLY google_plan_* auth fields and NEVER copy host AGY access_token/expires_at/auth_issued_at
    let hybrid_payload = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY",
        "json": serde_json::json!({
            "email": "hybrid@gmail.com",
            "refresh_token": "1//agy-host-rt",
            "access_token": "ya29.agy-host-at",
            "expires_at": "2026-12-31T00:00:00Z",
            "auth_issued_at": "2026-12-01T00:00:00Z",
            "google_plan_refresh_token": "1//gp-real-rt",
            "google_plan_dpop_key": dpop1
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&hybrid_payload)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let row = store.get_account("agy-hybrid").unwrap().unwrap();
    let ex: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
    assert_eq!(ex["google_plan_refresh_token"], "1//gp-real-rt");
    assert_eq!(ex["google_plan_dpop_key"], dpop1);
    assert!(
        ex.get("google_plan_access_token").is_none(),
        "混合 AGY+3P JSON 不得把宿主 AGY access_token 写入 google_plan_access_token: {ex}"
    );
    assert!(
        ex.get("google_plan_expires_at").is_none(),
        "混合 AGY+3P JSON 不得把宿主 AGY expires_at 写入 google_plan_expires_at: {ex}"
    );
    assert_ne!(
        ex["google_plan_auth_issued_at"],
        "2026-12-01T00:00:00Z",
        "混合 AGY+3P JSON 不得把宿主 AGY auth_issued_at 写入 google_plan_auth_issued_at: {ex}"
    );

    // 2) Per-record namespace selection inside an array: record 1 prefixed, record 2 unprefixed standard get-rt.ps1
    let arr_payload = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY",
        "json": serde_json::json!([
            {
                "email": "arr.prefixed@gmail.com",
                "refresh_token": "1//agy-1",
                "access_token": "ya29.agy-1",
                "expires_at": "2026-12-30T00:00:00Z",
                "google_plan_refresh_token": "1//gp-arr-1",
                "google_plan_dpop_key": dpop1
            },
            {
                "type": "google-plan",
                "email": "arr.plain@gmail.com",
                "refresh_token": "1//gp-arr-2",
                "dpop_key": dpop2,
                "access_token": "ya29.gp-arr-2",
                "expires_at": 1799000000i64
            }
        ]).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&arr_payload)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let ex1: serde_json::Value =
        serde_json::from_str(&store.get_account("agy-arr-prefixed").unwrap().unwrap().extra)
            .unwrap();
    assert!(ex1.get("google_plan_access_token").is_none());
    assert!(ex1.get("google_plan_expires_at").is_none());
    let ex2: serde_json::Value =
        serde_json::from_str(&store.get_account("agy-arr-plain").unwrap().unwrap().extra)
            .unwrap();
    assert_eq!(ex2["google_plan_access_token"], "ya29.gp-arr-2");
    assert_eq!(
        ex2["google_plan_expires_at"],
        gw_google_plan::auth::format_rfc3339_z(1799000000)
    );

    // 3) Mixed prefixed-DPoP + unprefixed-RT (without google_plan_refresh_token) -> 400
    let mixed_dpop_rt = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY",
        "json": serde_json::json!({
            "email": "mixed1@gmail.com",
            "refresh_token": "1//agy-rt-not-gp",
            "google_plan_dpop_key": dpop1
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&mixed_dpop_rt)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 4) Mixed prefixed-RT + unprefixed-DPoP (without google_plan_dpop_key) -> 400
    let mixed_rt_dpop = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY",
        "json": serde_json::json!({
            "email": "mixed2@gmail.com",
            "google_plan_refresh_token": "1//gp-rt",
            "dpop_key": dpop1
        }).to_string()
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&mixed_rt_dpop)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 5) Conflicting google_plan_dpop_key and unprefixed dpop_key -> 400
    let conflict_dpop = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY",
        "json": serde_json::json!({
            "email": "mixed3@gmail.com",
            "google_plan_refresh_token": "1//gp-rt",
            "google_plan_dpop_key": dpop1,
            "dpop_key": dpop2
        }).to_string()
    })
    .to_string();
    let resp = app
        .oneshot(req("POST", "/accounts/import", Some(&conflict_dpop)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn import_google_plan_derived_id_never_merges_unmatched_agy_and_sub_conflict_skips() {
    let (app, store) = app();
    store.create_group("AGY", "", "").unwrap();
    let (dpop1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let (dpop2, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    // Trigger A: legacy email-less, sub-less AGY account exists with the exact derived ID -> must NOT merge blindly; must allocate -2 pure-3P account
    store
        .create_account(
            "agy-legacy-user",
            "AGY",
            "agy",
            2,
            r#"{"refresh_token":"1//agy-legacy-only"}"#,
        )
        .unwrap();
    let trigger_a = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "legacy.user@gmail.com",
            "sub": "sub-legacy-3p",
            "refresh_token": "1//gp-legacy-new",
            "dpop_key": dpop1
        }).to_string()
    })
    .to_string();
    let resp_a = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&trigger_a)))
        .await
        .unwrap();
    assert_eq!(resp_a.status(), StatusCode::OK);
    let va = json_body(resp_a).await;
    assert_eq!(va["created"], 1);
    assert_eq!(va["merged"], 0);
    assert_eq!(va["items"][0]["account_id"], "agy-legacy-user-2");
    assert_eq!(va["items"][0]["derived_from"], "agy-legacy-user");
    let legacy_row = store.get_account("agy-legacy-user").unwrap().unwrap();
    assert!(
        !legacy_row.extra.contains("google_plan_refresh_token"),
        "历史无邮箱/无 sub AGY 账号绝不能被派生 ID 盲目覆盖合并"
    );
    let derived_row = store.get_account("agy-legacy-user-2").unwrap().unwrap();
    let derived_ex: serde_json::Value = serde_json::from_str(&derived_row.extra).unwrap();
    assert_eq!(derived_ex["agy_disabled"], true);
    assert_eq!(derived_ex["google_plan_refresh_token"], "1//gp-legacy-new");

    // Trigger B: SubIndex uniquely matches an existing AGY account, but email conflicts -> must skip with explicit conflict and NOT create -2 duplicate
    let existing_sub_extra = serde_json::json!({
        "refresh_token": "1//agy-sub-owner",
        "email": "owner@gmail.com",
        "google_plan_sub": "sub-locked",
        "google_plan_refresh_token": "1//gp-v1",
        "google_plan_dpop_key": dpop1
    })
    .to_string();
    store
        .create_account("agy-sub-owner", "AGY", "agy", 2, &existing_sub_extra)
        .unwrap();
    let trigger_b = serde_json::json!({
        "allow_direct": true,
        "group_name": "AGY",
        "json": serde_json::json!({
            "type": "google-plan",
            "sub": "sub-locked",
            "email": "other@gmail.com",
            "refresh_token": "1//gp-v2",
            "dpop_key": dpop2
        }).to_string()
    })
    .to_string();
    let resp_b = app
        .oneshot(req("POST", "/accounts/import", Some(&trigger_b)))
        .await
        .unwrap();
    assert_eq!(resp_b.status(), StatusCode::OK);
    let vb = json_body(resp_b).await;
    assert_eq!(vb["skipped"], 1, "SubIndex 命中但邮箱冲突必须显式跳过: {vb}");
    assert_eq!(vb["created"], 0);
    assert_eq!(vb["merged"], 0);
    assert_eq!(vb["items"][0]["account_id"], "agy-sub-owner");
    assert!(
        vb["items"][0]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("邮箱")),
        "unexpected conflict reason: {vb}"
    );
    assert!(store.get_account("agy-other").unwrap().is_none());
    assert!(store.get_account("agy-other-2").unwrap().is_none());
    assert!(store.get_account("agy-sub-owner-2").unwrap().is_none());
    let owner_after: serde_json::Value =
        serde_json::from_str(&store.get_account("agy-sub-owner").unwrap().unwrap().extra)
            .unwrap();
    assert_eq!(owner_after["google_plan_refresh_token"], "1//gp-v1");
}

#[tokio::test]
async fn oauth_reauth_rejects_delete_and_recreate_aba() {
    use axum::routing::{get, post};
    use axum::Json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let agy_exchange_hits = Arc::new(AtomicUsize::new(0));
    let agy_exchange_hits_w = agy_exchange_hits.clone();
    let agy_recreate_mid: Arc<tokio::sync::Mutex<Option<Arc<gw_store::SqliteStore>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let agy_recreate_mid_w = agy_recreate_mid.clone();

    let agy_worker = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "capabilities": ["google_plan_embedded"],
                    "google_plan_control": true
                }))
            }),
        )
        .route(
            "/oauth/exchange",
            post({
                let (dk_aba, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
                move || {
                    let hits = agy_exchange_hits_w.clone();
                    let mid = agy_recreate_mid_w.clone();
                    let dk = dk_aba.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        if let Some(store) = mid.lock().await.take() {
                            store.delete_account("agy-aba").unwrap();
                            tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
                            store
                                .create_account(
                                    "agy-aba",
                                    "AGY_ABA",
                                    "agy",
                                    2,
                                    r#"{"refresh_token":"1//agy-recreated-mid"}"#,
                                )
                                .unwrap();
                        }
                        Json(serde_json::json!({
                            "access_token": "at-stale-aba",
                            "refresh_token": "rt-stale-aba",
                            "dpop_key": dk,
                            "expires_at": "2026-12-18T15:00:00Z"
                        }))
                    }
                }
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route(
            "/accounts/{id}/reset-google-plan",
            post(|| async { Json(serde_json::json!({ "reset": true })) }),
        );
    let l_agy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_agy = l_agy.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_agy, agy_worker).await.unwrap() });

    let gp_recreate_mid: Arc<tokio::sync::Mutex<Option<Arc<gw_store::SqliteStore>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let gp_recreate_mid_w = gp_recreate_mid.clone();
    let gp_worker = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "google-plan",
                    "capabilities": [],
                    "google_plan_control": true
                }))
            }),
        )
        .route(
            "/oauth/exchange",
            post({
                let (dk_gp_aba, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
                move || {
                    let mid = gp_recreate_mid_w.clone();
                    let dk = dk_gp_aba.clone();
                    async move {
                        if let Some(store) = mid.lock().await.take() {
                            store.delete_account("gp-aba").unwrap();
                            tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
                            store
                                .create_account(
                                    "gp-aba",
                                    "GP_ABA",
                                    "google-plan",
                                    2,
                                    r#"{"refresh_token":"1//fresh-recreated-gp"}"#,
                                )
                                .unwrap();
                        }
                        Json(serde_json::json!({
                            "access_token": "at-stale-gp",
                            "refresh_token": "1//stale-gp-rt",
                            "dpop_key": dk,
                            "expires_at": "2026-12-18T15:00:00Z"
                        }))
                    }
                }
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route(
            "/accounts/{id}/reset",
            post(|| async { Json(serde_json::json!({ "reset": true })) }),
        );
    let l_gp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_gp = l_gp.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_gp, gp_worker).await.unwrap() });

    let (app, store) = app_with_workers(vec![
        gw_core::config::WorkerConfig {
            instance: 1,
            listen: a_agy.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_ABA".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 2,
            listen: a_gp.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "GP_ABA".into(),
        },
    ]);
    store.create_group("AGY_ABA", "", "").unwrap();
    store.create_group("GP_ABA", "", "").unwrap();
    store
        .create_account("agy-aba", "AGY_ABA", "agy", 2, r#"{"refresh_token":"1//agy-v1"}"#)
        .unwrap();
    store
        .create_account(
            "gp-aba",
            "GP_ABA",
            "google-plan",
            2,
            r#"{"refresh_token":"1//gp-v1"}"#,
        )
        .unwrap();

    let start_agy = serde_json::json!({
        "account_id": "agy-aba",
        "reauth": true,
        "provider": "google-plan",
        "allow_direct": true
    })
    .to_string();

    // 1) Pre-exchange delete-and-recreate ABA on embed_on_agy -> 409 CONFLICT without calling /oauth/exchange
    let r1 = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_agy)))
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let state1 = json_body(r1).await["state"].as_str().unwrap().to_string();

    store.delete_account("agy-aba").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    store
        .create_account(
            "agy-aba",
            "AGY_ABA",
            "agy",
            2,
            r#"{"refresh_token":"1//agy-recreated-pre"}"#,
        )
        .unwrap();

    let cb1 = format!("http://127.0.0.1:18472/oauth2callback?code=c-aba-1&state={state1}");
    let (s1, _) = complete(&app, &state1, &cb1).await;
    assert_eq!(s1, StatusCode::CONFLICT);
    assert_eq!(
        agy_exchange_hits.load(Ordering::SeqCst),
        0,
        "换码前检测到 created_at 变化(ABA)不得调用 /oauth/exchange"
    );

    // 2) Mid-exchange delete-and-recreate ABA on embed_on_agy -> bind_google_plan_if_rev rejects with 409 CONFLICT
    let r2 = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_agy)))
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let state2 = json_body(r2).await["state"].as_str().unwrap().to_string();
    *agy_recreate_mid.lock().await = Some(store.clone());

    let cb2 = format!("http://127.0.0.1:18472/oauth2callback?code=c-aba-2&state={state2}");
    let (s2, _) = complete(&app, &state2, &cb2).await;
    assert_eq!(s2, StatusCode::CONFLICT);
    assert_eq!(agy_exchange_hits.load(Ordering::SeqCst), 1);
    let agy_after = store.get_account("agy-aba").unwrap().unwrap();
    assert!(
        !agy_after.extra.contains("rt-stale-aba"),
        "换码期间同名重建(ABA)后绝不能把旧 3P 凭据写到新账号: {}",
        agy_after.extra
    );

    // 3) Mid-exchange delete-and-recreate ABA on standalone reauth -> finish_oauth_account rejects with 409 CONFLICT
    let start_gp = serde_json::json!({
        "account_id": "gp-aba",
        "reauth": true,
        "allow_direct": true
    })
    .to_string();
    let r3 = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(&start_gp)))
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    let state3 = json_body(r3).await["state"].as_str().unwrap().to_string();
    *gp_recreate_mid.lock().await = Some(store.clone());

    let cb3 = format!("http://127.0.0.1:18472/oauth2callback?code=c-aba-3&state={state3}");
    let (s3, _) = complete(&app, &state3, &cb3).await;
    assert_eq!(s3, StatusCode::CONFLICT);
    let gp_after: serde_json::Value =
        serde_json::from_str(&store.get_account("gp-aba").unwrap().unwrap().extra).unwrap();
    assert_eq!(
        gp_after["refresh_token"],
        "1//fresh-recreated-gp",
        "独立续签换码期间同名重建(ABA)后绝不能覆盖新账号凭据"
    );
}

#[tokio::test]
async fn patch_account_group_move_rejects_agy_3p_or_disabled_to_non_agy_worker_group() {
    use axum::routing::{get, post};
    use axum::Json;

    let (dpop1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    let kiro_worker = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async { Json(serde_json::json!({ "provider": "kiro", "capabilities": [] })) }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }));
    let l_kiro = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_kiro = l_kiro.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_kiro, kiro_worker).await.unwrap() });

    let dario_worker = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({ "provider": "claude-dario", "capabilities": [] }))
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }));
    let l_dario = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_dario = l_dario.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_dario, dario_worker).await.unwrap() });

    let agy_worker = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "capabilities": ["google_plan_embedded"]
                }))
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }));
    let l_agy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_agy = l_agy.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_agy, agy_worker).await.unwrap() });

    let (app, store) = app_with_workers(vec![
        gw_core::config::WorkerConfig {
            instance: 1,
            listen: a_kiro.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "KIRO_ONLINE".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 2,
            listen: a_dario.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "DARIO_ONLINE".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 3,
            listen: a_agy.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_NEW".into(),
        },
    ]);
    for g in ["KIRO_ONLINE", "DARIO_ONLINE", "AGY_NEW", "PURE_DB_GRP"] {
        store.create_group(g, "", "").unwrap();
    }
    let pure_3p = serde_json::json!({
        "google_plan_refresh_token": "1//gp-m3",
        "google_plan_dpop_key": dpop1,
        "agy_disabled": true
    })
    .to_string();
    store.create_group("AGY_M3_3P_SRC", "", "").unwrap();
    store.create_group("AGY_M3_DIS_SRC", "", "").unwrap();
    store
        .create_account("agy-m3-3p", "AGY_M3_3P_SRC", "agy", 2, &pure_3p)
        .unwrap();
    store
        .create_account(
            "agy-m3-dis",
            "AGY_M3_DIS_SRC",
            "agy",
            2,
            r#"{"refresh_token":"1//agy-m3","agy_disabled":true}"#,
        )
        .unwrap();

    for (acc_id, orig_grp, target_grp) in [
        ("agy-m3-3p", "AGY_M3_3P_SRC", "KIRO_ONLINE"),
        ("agy-m3-3p", "AGY_M3_3P_SRC", "DARIO_ONLINE"),
        ("agy-m3-dis", "AGY_M3_DIS_SRC", "KIRO_ONLINE"),
        ("agy-m3-dis", "AGY_M3_DIS_SRC", "DARIO_ONLINE"),
    ] {
        let body = serde_json::json!({ "group_name": target_grp }).to_string();
        let resp = app
            .clone()
            .oneshot(req("PATCH", &format!("/accounts/{acc_id}"), Some(&body)))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "moving {acc_id} to non-AGY online group {target_grp} must return 400"
        );
        assert_eq!(
            store.get_account(acc_id).unwrap().unwrap().group_name,
            orig_grp
        );
    }

    // Pure-DB group without configured workers remains allowed
    let ok_db = app
        .oneshot(req(
            "PATCH",
            "/accounts/agy-m3-3p",
            Some(r#"{"group_name":"PURE_DB_GRP"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(ok_db.status(), StatusCode::OK);
    assert_eq!(
        store.get_account("agy-m3-3p").unwrap().unwrap().group_name,
        "PURE_DB_GRP"
    );
}

#[tokio::test]
async fn import_google_plan_explicit_egress_applies_to_merge_while_auto_inherits_host_proxy() {
    let (app, store) = app();
    store.create_group("AGY", "", "").unwrap();
    store
        .upsert_settings(
            &serde_json::json!({
                "egress_pool": ["http://gw0:8080", "http://gw1:8080"]
            })
            .to_string(),
        )
        .unwrap();
    let (dpop1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    // agy_disabled=true 的 AGY 账号允许独立 google_plan_proxy；活跃 AGY 主通道必须与宿主 proxy 对齐（H2 / P2-H9）。
    store
        .create_account(
            "agy-m6-fixed",
            "AGY",
            "agy",
            2,
            r#"{"refresh_token":"1//agy-1","agy_disabled":true,"email":"m6fixed@gmail.com","proxy":"http://host1:7000"}"#,
        )
        .unwrap();
    store
        .create_account(
            "agy-m6-auto",
            "AGY",
            "agy",
            2,
            r#"{"refresh_token":"1//agy-2","email":"m6auto@gmail.com","proxy":"http://host2:7000"}"#,
        )
        .unwrap();
    store
        .create_account(
            "agy-m6-batch",
            "AGY",
            "agy",
            2,
            r#"{"refresh_token":"1//agy-3","agy_disabled":true,"email":"m6batch@gmail.com","proxy":"http://host3:7000"}"#,
        )
        .unwrap();
    store
        .create_account(
            "agy-m6active",
            "AGY",
            "agy",
            2,
            r#"{"refresh_token":"1//agy-4","email":"m6active@gmail.com","proxy":"http://host4:7000"}"#,
        )
        .unwrap();

    // 1) Explicit fixed egress index ("1") applies to google_plan_proxy on merge without altering host AGY proxy
    let fixed_req = serde_json::json!({
        "group_name": "AGY",
        "egress": "1",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "m6fixed@gmail.com",
            "refresh_token": "1//gp-fixed",
            "dpop_key": dpop1
        }).to_string()
    })
    .to_string();
    let r1 = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&fixed_req)))
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let ex1: serde_json::Value =
        serde_json::from_str(&store.get_account("agy-m6-fixed").unwrap().unwrap().extra)
            .unwrap();
    assert_eq!(ex1["google_plan_proxy"], "http://gw1:8080");
    assert_eq!(ex1["proxy"], "http://host1:7000");

    // 2) egress="auto" does NOT override google_plan_proxy on merge (inherits host AGY proxy cleanly)
    let auto_req = serde_json::json!({
        "group_name": "AGY",
        "egress": "auto",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "m6auto@gmail.com",
            "refresh_token": "1//gp-auto",
            "dpop_key": dpop1
        }).to_string()
    })
    .to_string();
    let r2 = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&auto_req)))
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let ex2: serde_json::Value =
        serde_json::from_str(&store.get_account("agy-m6-auto").unwrap().unwrap().extra)
            .unwrap();
    assert!(
        ex2.get("google_plan_proxy").is_none(),
        "egress=auto 合并到已有 AGY 账号时应继承宿主代理，不得写入 google_plan_proxy: {ex2}"
    );
    assert_eq!(ex2["proxy"], "http://host2:7000");

    // 3) Explicit batch_proxy still takes precedence over explicit egress index ("0")
    let batch_req = serde_json::json!({
        "group_name": "AGY",
        "egress": "0",
        "batch_proxy": "http://batch-override:9090",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "m6batch@gmail.com",
            "refresh_token": "1//gp-batch",
            "dpop_key": dpop1
        }).to_string()
    })
    .to_string();
    let r3 = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&batch_req)))
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    let ex3: serde_json::Value =
        serde_json::from_str(&store.get_account("agy-m6-batch").unwrap().unwrap().extra)
            .unwrap();
    assert_eq!(ex3["google_plan_proxy"], "http://batch-override:9090");
    assert_eq!(ex3["proxy"], "http://host3:7000");

    // 4) P2-H9: 活跃 AGY 主通道（agy_disabled=false）拒绝偏离宿主 proxy 的固定 egress 3P 导入，
    //    同时普通 AGY 导入也不能用 batch_proxy 把已对齐的宿主 proxy 改离已有 google_plan_proxy！
    let split_3p = serde_json::json!({
        "group_name": "AGY",
        "egress": "1",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "m6active@gmail.com",
            "refresh_token": "1//gp-split",
            "dpop_key": dpop1
        }).to_string()
    })
    .to_string();
    let r4 = app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&split_3p)))
        .await
        .unwrap();
    assert_eq!(r4.status(), StatusCode::OK);
    let v4 = json_body(r4).await;
    assert_eq!(v4["skipped"], 1);
    assert_eq!(v4["merged"], 0);
    let ex4: serde_json::Value =
        serde_json::from_str(&store.get_account("agy-m6active").unwrap().unwrap().extra)
            .unwrap();
    assert!(ex4.get("google_plan_proxy").is_none());

    // 给 agy-m6active 写入与宿主 proxy 对齐的 google_plan_proxy，再尝试用普通 AGY 导入改写 batch_proxy -> 拒绝跳过
    store
        .merge_account_extra(
            "agy-m6active",
            &serde_json::json!({
                "google_plan_refresh_token": "1//gp-ok",
                "google_plan_dpop_key": dpop1,
                "google_plan_proxy": "http://host4:7000"
            })
            .to_string(),
        )
        .unwrap();
    let ordinary_split = serde_json::json!({
        "group_name": "AGY",
        "batch_proxy": "http://different-host:9999",
        "json": serde_json::json!({
            "type": "antigravity",
            "email": "m6active@gmail.com",
            "refresh_token": "1//agy-4"
        }).to_string()
    })
    .to_string();
    let r5 = app
        .oneshot(req("POST", "/accounts/import", Some(&ordinary_split)))
        .await
        .unwrap();
    assert_eq!(r5.status(), StatusCode::OK);
    let v5 = json_body(r5).await;
    assert_eq!(v5["skipped"], 1, "普通 AGY 导入改写 proxy 违背 H2 对齐必须跳过");
    assert_eq!(v5["merged"], 0);
    let ex5: serde_json::Value =
        serde_json::from_str(&store.get_account("agy-m6active").unwrap().unwrap().extra)
            .unwrap();
    assert_eq!(ex5["proxy"], "http://host4:7000");
    assert_eq!(ex5["google_plan_proxy"], "http://host4:7000");
}

#[tokio::test]
async fn egress_picker_fails_closed_on_empty_pool_and_oob_index_across_endpoints() {
    use axum::routing::get;
    use axum::Json;

    let gp_worker = axum::Router::new().route(
        "/settings-sync",
        get(|| async {
            Json(serde_json::json!({
                "provider": "google-plan",
                "google_plan_control": true
            }))
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, gp_worker).await.unwrap() });

    let (app, store) = app_with_workers(vec![gw_core::config::WorkerConfig {
        instance: 1,
        listen: addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "GP".into(),
    }]);
    store.create_group("GP", "", "").unwrap();

    // Empty egress_pool: egress="auto" and egress="0" must return Err (HTTP 400), never silent Direct.
    assert!(super::EgressPicker::build(&store, Some("auto")).is_err());
    assert!(super::EgressPicker::build(&store, Some("0")).is_err());
    assert!(super::EgressPicker::build(&store, Some("not-a-num")).is_err());
    assert!(super::EgressPicker::build(&store, Some("direct")).is_ok());

    let r_create = app
        .clone()
        .oneshot(req(
            "POST",
            "/accounts",
            Some(r#"{"account_id":"k-auto-fail","group":"GP","egress":"auto"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r_create.status(), StatusCode::BAD_REQUEST);
    assert!(store.get_account("k-auto-fail").unwrap().is_none());

    let r_oauth = app
        .clone()
        .oneshot(req(
            "POST",
            "/accounts/oauth/start",
            Some(r#"{"account_id":"gp-auto-fail","group":"GP","egress":"auto"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r_oauth.status(), StatusCode::BAD_REQUEST);

    let r_cursor = app
        .clone()
        .oneshot(req(
            "POST",
            "/accounts/cursor/login/start",
            Some(r#"{"account_id":"cur-auto-fail","group":"GP","egress":"auto"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r_cursor.status(), StatusCode::BAD_REQUEST);

    // Configure 1 pool item -> index "1" (OOB) still fails with 400.
    store
        .upsert_settings(r#"{"egress_pool":["http://gw0:8080"]}"#)
        .unwrap();
    assert!(super::EgressPicker::build(&store, Some("0")).is_ok());
    assert!(super::EgressPicker::build(&store, Some("1")).is_err());
    let r_oob = app
        .oneshot(req(
            "POST",
            "/accounts/oauth/start",
            Some(r#"{"account_id":"gp-oob","group":"GP","egress":"1"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r_oob.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn oauth_google_plan_enforces_allow_direct_random_port_profile_conc1_and_reauth_key_reuse() {
    use axum::routing::{get, post};
    use axum::Json;
    use std::sync::Arc;

    let (real_dpop, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let real_dpop_resp = real_dpop.clone();
    let seen_states: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_states_w = seen_states.clone();

    let worker_router = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "google-plan",
                    "google_plan_control": true
                }))
            }),
        )
        .route(
            "/oauth/exchange",
            post(move |Json(b): Json<serde_json::Value>| {
                let states = seen_states_w.clone();
                let dk = real_dpop_resp.clone();
                async move {
                    let st_raw = b["state"].as_str().unwrap_or("{}");
                    let st_val: serde_json::Value =
                        serde_json::from_str(st_raw).unwrap_or(serde_json::Value::Null);
                    states.lock().unwrap().push(st_val);
                    Json(serde_json::json!({
                        "access_token": "at-p3",
                        "refresh_token": "rt-p3",
                        "dpop_key": dk,
                        "sub": "sub-p3-1",
                        "expires_at": "2026-12-20T15:00:00Z",
                        "auth_issued_at": "2026-12-20T14:00:00Z",
                        "client_profile": "opencode"
                    }))
                }
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route(
            "/accounts/{id}/reset",
            post(|| async { Json(serde_json::json!({ "reset": true })) }),
        );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, worker_router).await.unwrap() });

    let (app, store) = app_with_workers(vec![gw_core::config::WorkerConfig {
        instance: 1,
        listen: addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "GP3".into(),
    }]);
    store.create_group("GP3", "", "").unwrap();
    store
        .upsert_settings(r#"{"egress_pool":["socks5://tokenonly@127.0.0.1:1080"]}"#)
        .unwrap();

    // 1) H1: google-plan with egress="direct" without allow_direct=true -> 400 fail-closed
    let r_no_direct = app
        .clone()
        .oneshot(req(
            "POST",
            "/accounts/oauth/start",
            Some(r#"{"account_id":"gp-direct","group":"GP3","egress":"direct"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r_no_direct.status(), StatusCode::BAD_REQUEST);

    // 2) M6.6: unknown client_profile -> 400 fail-closed
    let r_bad_prof = app
        .clone()
        .oneshot(req(
            "POST",
            "/accounts/oauth/start",
            Some(r#"{"account_id":"gp-prof","group":"GP3","egress":"0","client_profile":"unknown-cli"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r_bad_prof.status(), StatusCode::BAD_REQUEST);

    // 3) Valid start with pool egress: returns redacted resolved_proxy + ephemeral port in 49152..=65535
    let r_ok = app
        .clone()
        .oneshot(req(
            "POST",
            "/accounts/oauth/start",
            Some(r#"{"account_id":"gp-p3","group":"GP3","egress":"0"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r_ok.status(), StatusCode::OK);
    let v_ok = json_body(r_ok).await;
    assert_eq!(v_ok["resolved_proxy"], "socks5://***@127.0.0.1:1080");
    assert_eq!(v_ok["proxy"], "socks5://***@127.0.0.1:1080");
    let auth_url = reqwest::Url::parse(v_ok["authorize_url"].as_str().unwrap()).unwrap();
    let redir = auth_url
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri")
        .map(|(_, v)| v.into_owned())
        .unwrap();
    let redir_url = reqwest::Url::parse(&redir).unwrap();
    let port = redir_url.port().unwrap();
    assert!(
        (49152..=65535).contains(&port),
        "S4: redirect_uri 端口必须位于临时端口区间 49152..=65535，实际 {redir}"
    );
    let state1 = v_ok["state"].as_str().unwrap().to_string();

    // 4) Complete onboard -> default max_concurrency == 2; fresh onboard has no existing_dpop_key
    let cb1 = format!("{redir}?code=c-new&state={state1}");
    let (s1, _) = complete(&app, &state1, &cb1).await;
    assert_eq!(s1, StatusCode::CREATED);
    let row = store.get_account("gp-p3").unwrap().unwrap();
    assert_eq!(row.max_concurrency, 2, "独立 google-plan 默认并发须为 2");

    // 5) Reauth -> Phase 3.3 exchange_state includes account_id AND existing_dpop_key
    let r_re = app
        .clone()
        .oneshot(req(
            "POST",
            "/accounts/oauth/start",
            Some(r#"{"account_id":"gp-p3","reauth":true}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r_re.status(), StatusCode::OK);
    let state2 = json_body(r_re).await["state"].as_str().unwrap().to_string();
    let cb2 = format!("{redir}?code=c-re&state={state2}");
    let (s2, _) = complete(&app, &state2, &cb2).await;
    assert_eq!(s2, StatusCode::OK);

    let captured = seen_states.lock().unwrap().clone();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0]["account_id"], "gp-p3");
    assert!(captured[0].get("existing_dpop_key").is_none());
    assert_eq!(captured[1]["account_id"], "gp-p3");
    assert_eq!(captured[1]["existing_dpop_key"], real_dpop);
}

#[tokio::test]
async fn standalone_google_plan_reauth_checks_proxy_drift_sub_mismatch_and_dpop_key() {
    use axum::routing::{get, post};
    use axum::Json;
    use std::sync::Arc;

    let mid_action: Arc<tokio::sync::Mutex<Option<Box<dyn FnOnce(&gw_store::SqliteStore) + Send>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let next_resp: Arc<tokio::sync::Mutex<serde_json::Value>> =
        Arc::new(tokio::sync::Mutex::new(serde_json::json!({})));
    let mid_w = mid_action.clone();
    let resp_w = next_resp.clone();
    let store_holder: Arc<tokio::sync::Mutex<Option<Arc<gw_store::SqliteStore>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let store_w = store_holder.clone();

    let worker = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({ "provider": "google-plan", "google_plan_control": true }))
            }),
        )
        .route(
            "/oauth/exchange",
            post(move || {
                let mw = mid_w.clone();
                let rw = resp_w.clone();
                let sw = store_w.clone();
                async move {
                    if let Some(f) = mw.lock().await.take() {
                        if let Some(st) = sw.lock().await.as_ref() {
                            f(st);
                        }
                    }
                    Json(rw.lock().await.clone())
                }
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route(
            "/accounts/{id}/reset",
            post(|| async { Json(serde_json::json!({ "reset": true })) }),
        );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, worker).await.unwrap() });

    let (app, store) = app_with_workers(vec![gw_core::config::WorkerConfig {
        instance: 1,
        listen: addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "GP_H5".into(),
    }]);
    *store_holder.lock().await = Some(store.clone());
    store.create_group("GP_H5", "", "").unwrap();
    let (dk, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    store
        .create_account(
            "gp-h5",
            "GP_H5",
            "google-plan",
            1,
            &serde_json::json!({
                "refresh_token": "1//old-rt",
                "dpop_key": dk,
                "sub": "sub-orig",
                "proxy": "http://u:p@proxy-old:8080"
            })
            .to_string(),
        )
        .unwrap();

    // 1) Mid-exchange proxy change -> 409 Drifted AND live DB proxy is NOT overwritten by stale pending.proxy
    let start_req = r#"{"account_id":"gp-h5","reauth":true}"#;
    let r1 = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(start_req)))
        .await
        .unwrap();
    let st1 = json_body(r1).await["state"].as_str().unwrap().to_string();
    *next_resp.lock().await = serde_json::json!({
        "refresh_token": "1//new-rt",
        "dpop_key": dk,
        "sub": "sub-orig"
    });
    *mid_action.lock().await = Some(Box::new(|s| {
        s.merge_account_extra("gp-h5", r#"{"proxy":"http://u:p@proxy-live:9090"}"#)
            .unwrap();
    }));
    let (s1, _) = complete(&app, &st1, &format!("c1#{st1}")).await;
    assert_eq!(s1, StatusCode::CONFLICT, "H5: 换码期间 proxy 漂移必须返回 409");
    let after1: serde_json::Value =
        serde_json::from_str(&store.get_account("gp-h5").unwrap().unwrap().extra).unwrap();
    assert_eq!(
        after1["proxy"], "http://u:p@proxy-live:9090",
        "绝不得用旧 pending.proxy 覆盖并发改绑后的 live proxy"
    );
    assert_eq!(after1["refresh_token"], "1//old-rt");

    // 2) Sub mismatch -> 409 SubMismatch
    let r2 = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(start_req)))
        .await
        .unwrap();
    let st2 = json_body(r2).await["state"].as_str().unwrap().to_string();
    *next_resp.lock().await = serde_json::json!({
        "refresh_token": "1//wrong-sub-rt",
        "dpop_key": dk,
        "sub": "sub-different"
    });
    let (s2, _) = complete(&app, &st2, &format!("c2#{st2}")).await;
    assert_eq!(s2, StatusCode::CONFLICT, "H5: 独立续签 sub 不一致必须 409");

    // 3) Missing dpop_key -> 500 error without mutating DB
    let r3 = app
        .clone()
        .oneshot(req("POST", "/accounts/oauth/start", Some(start_req)))
        .await
        .unwrap();
    let st3 = json_body(r3).await["state"].as_str().unwrap().to_string();
    *next_resp.lock().await = serde_json::json!({
        "refresh_token": "1//missing-dk-rt",
        "sub": "sub-orig"
    });
    let (s3, _) = complete(&app, &st3, &format!("c3#{st3}")).await;
    assert_eq!(s3, StatusCode::INTERNAL_SERVER_ERROR, "H5: 缺 dpop_key 拒绝落库");
    let after3: serde_json::Value =
        serde_json::from_str(&store.get_account("gp-h5").unwrap().unwrap().extra).unwrap();
    assert_eq!(after3["refresh_token"], "1//old-rt");
}

#[tokio::test]
async fn capability_gate_fails_closed_502_when_all_group_workers_offline() {
    let dead_addr = {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };
    let (app, store) = app_with_workers(vec![gw_core::config::WorkerConfig {
        instance: 9,
        listen: dead_addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "AGY_DEAD".into(),
    }]);
    store.create_group("AGY_DEAD", "", "").unwrap();
    store
        .create_account("agy-dead-1", "AGY_DEAD", "agy", 2, r#"{"refresh_token":"1//agy"}"#)
        .unwrap();
    let (dk, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    // 1) PATCH agy_disabled=true against all-offline worker group -> 502 fail-closed
    let r_patch = app
        .clone()
        .oneshot(req("PATCH", "/accounts/agy-dead-1", Some(r#"{"agy_disabled":true}"#)))
        .await
        .unwrap();
    assert_eq!(r_patch.status(), StatusCode::BAD_GATEWAY);

    // 2) 3P import into all-offline worker group -> 502 fail-closed
    let imp = serde_json::json!({
        "group_name": "AGY_DEAD",
        "json": serde_json::json!({
            "type": "google-plan",
            "email": "dead@gmail.com",
            "refresh_token": "1//gp",
            "dpop_key": dk
        }).to_string()
    })
    .to_string();
    let r_imp = app
        .oneshot(req("POST", "/accounts/import", Some(&imp)))
        .await
        .unwrap();
    assert_eq!(r_imp.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn create_and_patch_account_enforce_3p_validation_h2_alignment_provider_check_and_reset_poke() {
    use axum::routing::{get, post};
    use axum::Json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let gp_reset_hits = Arc::new(AtomicUsize::new(0));
    let gp_reset_w = gp_reset_hits.clone();
    let agy_worker = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "capabilities": ["google_plan_embedded"]
                }))
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route(
            "/accounts/{id}/reset-google-plan",
            post(move || {
                gp_reset_w.fetch_add(1, Ordering::SeqCst);
                async { Json(serde_json::json!({ "reset": true })) }
            }),
        );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, agy_worker).await.unwrap() });

    let (app, store) = app_with_workers(vec![gw_core::config::WorkerConfig {
        instance: 2,
        listen: addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "AGY_V".into(),
    }]);
    store.create_group("AGY_V", "", "").unwrap();
    store.create_group("KIRO_V", "", "").unwrap();
    store
        .create_account("kiro-v1", "KIRO_V", "kiro", 2, r#"{"refresh_token":"k"}"#)
        .unwrap();
    store
        .create_account(
            "agy-v1",
            "AGY_V",
            "agy",
            2,
            r#"{"refresh_token":"1//agy","proxy":"http://host:8080"}"#,
        )
        .unwrap();
    let (valid_dk, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    // 1) Non-AGY account rejects top-level and extra 3P fields with 400
    for bad in [
        r#"{"google_plan_enabled":true}"#,
        r#"{"agy_disabled":true}"#,
        r#"{"extra_merge":true,"extra":{"google_plan_enabled":true}}"#,
    ] {
        let r = app
            .clone()
            .oneshot(req("PATCH", "/accounts/kiro-v1", Some(bad)))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "non-AGY must reject {bad}");
    }

    // 2) create_account validates standalone google-plan dpop_key & default max_concurrency=2
    let bad_gp_create = serde_json::json!({
        "account_id": "gp-bad-dk",
        "provider": "google-plan",
        "extra": { "refresh_token": "1//rt", "dpop_key": "not-valid-pkcs8" }
    })
    .to_string();
    assert_eq!(
        app.clone()
            .oneshot(req("POST", "/accounts", Some(&bad_gp_create)))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let ok_gp_create = serde_json::json!({
        "account_id": "gp-ok-create",
        "provider": "google-plan",
        "extra": { "refresh_token": "1//rt", "dpop_key": valid_dk }
    })
    .to_string();
    let r_ok_gp = app
        .clone()
        .oneshot(req("POST", "/accounts", Some(&ok_gp_create)))
        .await
        .unwrap();
    assert_eq!(r_ok_gp.status(), StatusCode::CREATED);
    assert_eq!(store.get_account("gp-ok-create").unwrap().unwrap().max_concurrency, 2);

    // 3) PATCH via extra["google_plan_*"] enforces dpop_key, pair check, H2 alignment, and pokes reset-google-plan
    let bad_extra_dk = serde_json::json!({
        "extra_merge": true,
        "extra": {
            "google_plan_refresh_token": "1//gp-rt",
            "google_plan_dpop_key": "garbage"
        }
    })
    .to_string();
    assert_eq!(
        app.clone()
            .oneshot(req("PATCH", "/accounts/agy-v1", Some(&bad_extra_dk)))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let bad_h2_split = serde_json::json!({
        "extra_merge": true,
        "extra": {
            "google_plan_proxy": "http://other:9090"
        }
    })
    .to_string();
    assert_eq!(
        app.clone()
            .oneshot(req("PATCH", "/accounts/agy-v1", Some(&bad_h2_split)))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    let ok_extra_gp = serde_json::json!({
        "max_concurrency": 3,
        "priority": 50,
        "extra_merge": true,
        "extra": {
            "google_plan_refresh_token": "1//gp-rt-ok",
            "google_plan_dpop_key": valid_dk
        }
    })
    .to_string();
    let r_ok = app
        .oneshot(req("PATCH", "/accounts/agy-v1", Some(&ok_extra_gp)))
        .await
        .unwrap();
    assert_eq!(r_ok.status(), StatusCode::OK);
    let row = store.get_account("agy-v1").unwrap().unwrap();
    assert_eq!(row.max_concurrency, 3);
    let ex: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
    assert_eq!(ex["priority"], 50);
    assert_eq!(ex["google_plan_refresh_token"], "1//gp-rt-ok");
    assert_eq!(
        gp_reset_hits.load(Ordering::SeqCst),
        1,
        "H5: 经 extra 修改 google_plan_* 必须触发 poke_workers_reset_google_plan"
    );
}

#[tokio::test]
async fn rebalance_egress_respects_google_plan_proxy_and_protects_3p_accounts() {
    let (app, store) = app();
    store
        .upsert_settings(r#"{"egress_pool":["http://gw0:8080","http://gw1:8080"]}"#)
        .unwrap();
    // Pure-3P account with ONLY google_plan_proxy (using gw0)
    store
        .create_account(
            "agy-pure3p",
            "",
            "agy",
            1,
            r#"{"agy_disabled":true,"google_plan_refresh_token":"1//r","google_plan_dpop_key":"d","google_plan_proxy":"http://gw0:8080"}"#,
        )
        .unwrap();
    // Dual-lane AGY+3P inheriting host proxy (using gw0)
    store
        .create_account(
            "agy-dual3p",
            "",
            "agy",
            1,
            r#"{"refresh_token":"1//a","google_plan_refresh_token":"1//r","google_plan_dpop_key":"d","proxy":"http://gw0:8080"}"#,
        )
        .unwrap();
    // Standalone google-plan with proxy
    store
        .create_account(
            "gp-solo",
            "",
            "google-plan",
            1,
            r#"{"refresh_token":"1//g","dpop_key":"d","proxy":"http://gw0:8080"}"#,
        )
        .unwrap();
    // Unassigned kiro account
    store
        .create_account("kiro-unassigned", "", "kiro", 2, r#"{"refresh_token":"k"}"#)
        .unwrap();

    // 1) only_unassigned=true: MUST NOT assign extra.proxy to agy-pure3p (has google_plan_proxy);
    //    12-18 起自动分配是池内随机,kiro-unassigned 落在池内任一出口即可(不再按存量负载挑 gw1)。
    let r1 = app
        .clone()
        .oneshot(req("POST", "/accounts/rebalance-egress", Some(r#"{"only_unassigned":true}"#)))
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let v1 = json_body(r1).await;
    assert_eq!(v1["assigned"], 1);
    let pure_ex: serde_json::Value =
        serde_json::from_str(&store.get_account("agy-pure3p").unwrap().unwrap().extra).unwrap();
    assert!(pure_ex.get("proxy").is_none(), "M3: 已有 google_plan_proxy 的账号绝不能被当成无代理写入 proxy");
    assert_eq!(pure_ex["google_plan_proxy"], "http://gw0:8080");
    let kiro_proxy =
        super::account_proxy(&store.get_account("kiro-unassigned").unwrap().unwrap().extra);
    assert!(
        matches!(kiro_proxy.as_deref(), Some("http://gw0:8080" | "http://gw1:8080")),
        "无代理号必须分到池内出口: {kiro_proxy:?}"
    );

    // 2) only_unassigned=false WITHOUT include_google_plan=true: protects all 3 3P accounts from IP switch!
    //    全量重铺须显式 confirm_reassign_all。
    let r2 = app
        .oneshot(req(
            "POST",
            "/accounts/rebalance-egress",
            Some(r#"{"only_unassigned":false,"confirm_reassign_all":true}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let v2 = json_body(r2).await;
    assert_eq!(v2["assigned"], 1, "只重铺非 3P 账号");
    assert_eq!(v2["skipped_google_plan"], 3, "全部 3 个 3P 相关账号均受保护未切 IP");
    assert_eq!(
        super::account_proxy(&store.get_account("agy-dual3p").unwrap().unwrap().extra).as_deref(),
        Some("http://gw0:8080")
    );
    assert_eq!(
        super::account_proxy(&store.get_account("gp-solo").unwrap().unwrap().extra).as_deref(),
        Some("http://gw0:8080")
    );
}

#[tokio::test]
async fn redacted_view_recursively_masks_nested_secrets_and_expanded_keys() {
    let (app, store) = app();
    let extra = serde_json::json!({
        "auth_method": "IdC",
        "auth_issued_at": "2026-12-12T00:00:00Z",
        "proxy": "socks5://tok-secret@1.2.3.4:1080?auth=qsec",
        "jwk": { "kty": "EC", "d": "private-scalar-secret" },
        "cookie": "sid=cookie-secret-9999",
        "session_id": "sess-secret-8888",
        "authorization": "Bearer top-secret-7777",
        "dpop_proof": "dpop-proof-secret-6666",
        "nested": {
            "meta": "visible",
            "items": [
                { "session": "nested-sess-1234", "cookie_jar": "nested-cookie-5678", "proxy_url": "http://u:pw@h:8080" }
            ]
        }
    })
    .to_string();
    store.create_account("sec-1", "", "kiro", 1, &extra).unwrap();

    let v = json_body(app.oneshot(req("GET", "/accounts", None)).await.unwrap()).await;
    let row = &v[0];
    let body_str = row.to_string();
    for leaked in [
        "tok-secret",
        "qsec",
        "private-scalar-secret",
        "cookie-secret",
        "sess-secret",
        "top-secret",
        "dpop-proof-secret",
        "nested-sess",
        "nested-cookie",
        "u:pw@",
    ] {
        assert!(!body_str.contains(leaked), "S6: redacted_view leaked {leaked:?} in {body_str}");
    }
    assert_eq!(row["extra"]["auth_method"], "IdC");
    assert_eq!(row["extra"]["auth_issued_at"], "2026-12-12T00:00:00Z");
    assert_eq!(row["extra"]["nested"]["meta"], "visible");
    assert_eq!(row["extra"]["proxy"], "socks5://***@1.2.3.4:1080?auth=***");
    assert_eq!(row["extra"]["jwk"], "***");
}

#[tokio::test]
async fn oauth_complete_m67_enforces_state_and_handles_malformed_2xx_body() {
    use axum::routing::{get, post};
    use axum::Json;

    let bad_2xx_worker = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({ "provider": "google-plan", "google_plan_control": true }))
            }),
        )
        .route("/oauth/exchange", post(|| async { (StatusCode::OK, "not-valid-json") }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, bad_2xx_worker).await.unwrap() });

    let (app, store) = app_with_workers(vec![gw_core::config::WorkerConfig {
        instance: 1,
        listen: addr.to_string(),
        egress: gw_core::config::EgressConfig::Direct,
        account_group: "GP_M67".into(),
    }]);
    store.create_group("GP_M67", "", "").unwrap();

    let r_start = app
        .clone()
        .oneshot(req(
            "POST",
            "/accounts/oauth/start",
            Some(r#"{"account_id":"gp-m67","group":"GP_M67","egress":"direct","allow_direct":true}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r_start.status(), StatusCode::OK);
    let state = json_body(r_start).await["state"].as_str().unwrap().to_string();

    // 1) Bare code without state on google-plan -> 400 AND preserves pending
    let (s_bare, _) = complete(&app, &state, "4/0A-bare-code-without-state").await;
    assert_eq!(s_bare, StatusCode::BAD_REQUEST, "M6.7: 禁止裸 code 跳过 state 核对");

    // 2) Callback URL without state query param -> 400 AND preserves pending
    let (s_url_no_st, _) =
        complete(&app, &state, "http://127.0.0.1:50000/oauth2callback?code=4/0A-no-st").await;
    assert_eq!(s_url_no_st, StatusCode::BAD_REQUEST);

    // 3) Valid callback with state hits worker returning 200 non-JSON -> 502 with clear message AND consumes pending
    let (s_2xx_bad, v_2xx_bad) = complete(
        &app,
        &state,
        &format!("http://127.0.0.1:50000/oauth2callback?code=4/0A-ok&state={state}"),
    )
    .await;
    assert_eq!(s_2xx_bad, StatusCode::BAD_GATEWAY);
    assert!(v_2xx_bad["error"]["message"]
        .as_str()
        .is_some_and(|m| m.contains("JSON 解析失败")));
    assert!(super::take_pending(&state).is_none());
}

#[tokio::test]
async fn codex_p2_m1_m12_m13_m14_guards_metadata_reset_providerless_probe_sentinels_and_oauth_dpop() {
    use axum::routing::{get, post};
    use axum::Json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let (valid_dk, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let gp_reset_hits = Arc::new(AtomicUsize::new(0));
    let gp_reset_w = gp_reset_hits.clone();

    // 1) Worker returning empty JSON `{}` without `provider` (P2-M12)
    let providerless_worker = axum::Router::new()
        .route("/settings-sync", get(|| async { Json(serde_json::json!({})) }))
        .route("/health", get(|| async { Json(serde_json::json!({})) }));
    let l_pl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_pl = l_pl.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_pl, providerless_worker).await.unwrap() });

    // 2) Legacy AGY worker without `google_plan_embedded` (P2-M12 google_plan_enabled:true gate)
    let legacy_agy = axum::Router::new().route(
        "/settings-sync",
        get(|| async { Json(serde_json::json!({ "provider": "agy", "capabilities": [] })) }),
    );
    let l_leg = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_leg = l_leg.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_leg, legacy_agy).await.unwrap() });

    // 3) Modern AGY worker + malformed dpop_key OAuth exchange (P2-M1 + P2-M14)
    let modern_agy = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({
                    "provider": "agy",
                    "capabilities": ["google_plan_embedded"],
                    "google_plan_control": true
                }))
            }),
        )
        .route(
            "/oauth/exchange",
            post(|| async {
                Json(serde_json::json!({
                    "access_token": "at-bad",
                    "refresh_token": "1//rt-bad",
                    "dpop_key": "not-a-valid-pkcs8-key"
                }))
            }),
        )
        .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route(
            "/accounts/{id}/reset-google-plan",
            post(move || {
                gp_reset_w.fetch_add(1, Ordering::SeqCst);
                async { Json(serde_json::json!({ "reset": true })) }
            }),
        );
    let l_mod = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_mod = l_mod.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_mod, modern_agy).await.unwrap() });

    // 4) Standalone google-plan worker returning malformed dpop_key (P2-M14)
    let bad_gp_worker = axum::Router::new()
        .route(
            "/settings-sync",
            get(|| async {
                Json(serde_json::json!({ "provider": "google-plan", "google_plan_control": true }))
            }),
        )
        .route(
            "/oauth/exchange",
            post(|| async {
                Json(serde_json::json!({
                    "access_token": "at-bad-gp",
                    "refresh_token": "1//rt-bad-gp",
                    "dpop_key": "not-a-valid-pkcs8-key"
                }))
            }),
        );
    let l_gp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a_gp = l_gp.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l_gp, bad_gp_worker).await.unwrap() });

    let (app, store) = app_with_workers(vec![
        gw_core::config::WorkerConfig {
            instance: 1,
            listen: a_pl.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_NO_PROV".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 2,
            listen: a_leg.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_LEG".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 3,
            listen: a_mod.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "AGY_MOD".into(),
        },
        gw_core::config::WorkerConfig {
            instance: 4,
            listen: a_gp.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "GP_BAD".into(),
        },
    ]);
    for g in ["AGY_NO_PROV", "AGY_LEG", "AGY_MOD", "GP_BAD"] {
        store.create_group(g, "", "").unwrap();
    }
    store
        .create_account("agy-pl", "AGY_NO_PROV", "agy", 2, r#"{"refresh_token":"1//a"}"#)
        .unwrap();
    store
        .create_account("agy-leg", "AGY_LEG", "agy", 2, r#"{"refresh_token":"1//a","google_plan_enabled":false}"#)
        .unwrap();
    store
        .create_account(
            "agy-mod",
            "AGY_MOD",
            "agy",
            2,
            &serde_json::json!({
                "refresh_token": "1//a",
                "google_plan_refresh_token": "1//gp-old",
                "google_plan_dpop_key": valid_dk,
                "proxy": "http://h:8080"
            })
            .to_string(),
        )
        .unwrap();
    store
        .create_account(
            "gp-solo-m13",
            "GP_BAD",
            "google-plan",
            1,
            &serde_json::json!({
                "refresh_token": "1//gp-rt",
                "dpop_key": valid_dk,
                "proxy": "http://h:8080"
            })
            .to_string(),
        )
        .unwrap();

    // P2-M12a: provider-less probe response fails closed with 502
    let r_pl = app
        .clone()
        .oneshot(req("PATCH", "/accounts/agy-pl", Some(r#"{"agy_disabled":true}"#)))
        .await
        .unwrap();
    assert_eq!(r_pl.status(), StatusCode::BAD_GATEWAY);

    // P2-M12b: enabling google_plan_enabled=true on legacy AGY group fails closed with 400
    let r_en = app
        .clone()
        .oneshot(req("PATCH", "/accounts/agy-leg", Some(r#"{"google_plan_enabled":true}"#)))
        .await
        .unwrap();
    assert_eq!(r_en.status(), StatusCode::BAD_REQUEST);

    // P2-M1: extra metadata-only PATCH (google_plan_priority / google_plan_client_profile) MUST NOT poke /reset-google-plan
    let r_meta = app
        .clone()
        .oneshot(req(
            "PATCH",
            "/accounts/agy-mod",
            Some(r#"{"extra_merge":true,"extra":{"google_plan_priority":"agy_first","google_plan_client_profile":"opencode"}}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r_meta.status(), StatusCode::OK);
    assert_eq!(
        gp_reset_hits.load(Ordering::SeqCst),
        0,
        "P2-M1: 修改纯元数据 google_plan_priority/client_profile 不得触发 /reset-google-plan"
    );
    // Credential PATCH via extra DOES poke /reset-google-plan
    let r_cred = app
        .clone()
        .oneshot(req(
            "PATCH",
            "/accounts/agy-mod",
            Some(r#"{"extra_merge":true,"extra":{"google_plan_refresh_token":"1//gp-rotated"}}"#),
        ))
        .await
        .unwrap();
    assert_eq!(r_cred.status(), StatusCode::OK);
    assert_eq!(gp_reset_hits.load(Ordering::SeqCst), 1);

    // P2-M13a: create_account rejects "***" sentinel in embedded google_plan_dpop_key / standalone refresh_token
    let bad_emb_create = serde_json::json!({
        "account_id": "agy-masked-create",
        "group": "AGY_MOD",
        "provider": "agy",
        "extra": {
            "google_plan_refresh_token": "1//gp",
            "google_plan_dpop_key": "***1234"
        }
    })
    .to_string();
    assert_eq!(
        app.clone()
            .oneshot(req("POST", "/accounts", Some(&bad_emb_create)))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let bad_gp_rt_masked = serde_json::json!({
        "account_id": "gp-masked-rt",
        "group": "GP_BAD",
        "provider": "google-plan",
        "extra": {
            "refresh_token": "***1234",
            "dpop_key": valid_dk
        }
    })
    .to_string();
    assert_eq!(
        app.clone()
            .oneshot(req("POST", "/accounts", Some(&bad_gp_rt_masked)))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    // P2-M13b: standalone google-plan merge PATCH rejects dpop_key:null & refresh_token:null without allow_credential_drop
    for bad_null in [
        r#"{"extra_merge":true,"extra":{"dpop_key":null}}"#,
        r#"{"extra_merge":true,"extra":{"refresh_token":null}}"#,
        r#"{"extra_merge":true,"extra":{"dpop_key":""}}"#,
    ] {
        let r = app
            .clone()
            .oneshot(req("PATCH", "/accounts/gp-solo-m13", Some(bad_null)))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "P2-M13 must reject {bad_null}");
    }

    // P2-M14: finish_oauth_account rejects malformed non-empty dpop_key in all 3 google-plan branches
    // (a) AGY embedded bind
    let st_emb = json_body(
        app.clone()
            .oneshot(req(
                "POST",
                "/accounts/oauth/start",
                Some(r#"{"account_id":"agy-mod","reauth":true,"provider":"google-plan"}"#),
            ))
            .await
            .unwrap(),
    )
    .await["state"]
        .as_str()
        .unwrap()
        .to_string();
    let (s_emb, _) = complete(&app, &st_emb, &format!("c1#{st_emb}")).await;
    assert_eq!(s_emb, StatusCode::INTERNAL_SERVER_ERROR);

    // (b) Standalone reauth
    let st_re = json_body(
        app.clone()
            .oneshot(req(
                "POST",
                "/accounts/oauth/start",
                Some(r#"{"account_id":"gp-solo-m13","reauth":true}"#),
            ))
            .await
            .unwrap(),
    )
    .await["state"]
        .as_str()
        .unwrap()
        .to_string();
    let (s_re, _) = complete(&app, &st_re, &format!("c2#{st_re}")).await;
    assert_eq!(s_re, StatusCode::INTERNAL_SERVER_ERROR);
    let solo_after: serde_json::Value =
        serde_json::from_str(&store.get_account("gp-solo-m13").unwrap().unwrap().extra).unwrap();
    assert_eq!(solo_after["dpop_key"], valid_dk, "非法 dpop_key 绝不能覆盖原有效密钥");

    // (c) Standalone fresh onboard
    let st_new = json_body(
        app.clone()
            .oneshot(req(
                "POST",
                "/accounts/oauth/start",
                Some(r#"{"account_id":"gp-new-bad-dk","group":"GP_BAD","egress":"direct","allow_direct":true}"#),
            ))
            .await
            .unwrap(),
    )
    .await["state"]
        .as_str()
        .unwrap()
        .to_string();
    let (s_new, _) = complete(&app, &st_new, &format!("c3#{st_new}")).await;
    assert_eq!(s_new, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(store.get_account("gp-new-bad-dk").unwrap().is_none());
}

/// Round-2 审计加固回归：3P OAuth 回调/state 边界（空/控制字符 state、大写 scheme 缺 state、重复 query 键、单锁消费不丢会话）
/// 与 `parse_google_plan_import` 脏输入拦截（批量 > 500、掩码 RT/AT、控制字符、非字符串字段、非法显式 ID、越界并发、冲突代理）。
#[tokio::test]
async fn google_plan_oauth_and_import_reject_dirty_inputs() {
    let (valid_dk, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();

    // --- 1. OAuth complete 脏输入校验 ---
    let w = spawn_fake_worker(
        "GP_DIRTY",
        "google-plan",
        200,
        serde_json::json!({
            "refresh_token": "1//rt-dirty-ok",
            "access_token": "ya29.dirty-ok",
            "dpop_key": valid_dk,
            "email": "dirty-ok@gmail.com",
            "sub": "sub-dirty-ok",
            "client_profile": "gemini-cli"
        }),
    )
    .await;
    let (oauth_app, store) = app_with_workers(vec![w]);
    store.create_group("GP_DIRTY", "", "").unwrap();

    let start_resp = oauth_app
        .clone()
        .oneshot(req(
            "POST",
            "/accounts/oauth/start",
            Some(r#"{"account_id":"gp-dirty-1","group":"GP_DIRTY","egress":"direct","allow_direct":true}"#),
        ))
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::OK);
    let state = json_body(start_resp).await["state"]
        .as_str()
        .unwrap()
        .to_string();

    // 空/空白/控制字符 state 一律 400
    for bad_state in ["", "   ", "st\nline", "st\rret", "st\0nul"] {
        let (st, _) = complete(&oauth_app, bad_state, &format!("c1#{state}")).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "非法 state 必须 400: {bad_state:?}");
    }
    // 重复 code / 重复 state / 控制字符 code / 大写 HTTP:// 缺 state 均 400 且保留 pending 会话
    for bad_cb in [
        format!("http://127.0.0.1:50000/oauth2callback?code=a&code=b&state={state}"),
        format!("http://127.0.0.1:50000/oauth2callback?code=a&state={state}&state={state}"),
        format!("bad\ncode#{state}"),
        "HTTP://127.0.0.1:50000/oauth2callback?code=only-code".to_string(),
        "bare-code-without-state".to_string(),
    ] {
        let (st, _) = complete(&oauth_app, &state, &bad_cb).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "非法回调必须 400: {bad_cb:?}");
    }
    // 上述非法提交未消耗 pending 会话：随后用合法回调可原子完成上号
    let (st_ok, _) = complete(
        &oauth_app,
        &state,
        &format!("HTTP://127.0.0.1:50000/oauth2callback?code=ok-code&state={state}"),
    )
    .await;
    assert_eq!(st_ok, StatusCode::CREATED);
    assert!(super::take_pending(&state).is_none());

    // --- 2. parse_google_plan_import / POST /accounts/import 脏输入校验 ---
    let (imp_app, imp_store) = app();
    imp_store.create_group("AGY_VAL", "", "").unwrap();

    let dirty_payloads: Vec<(&str, serde_json::Value)> = vec![
        (
            "masked refresh_token",
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": "***abcd",
                "dpop_key": valid_dk,
            }),
        ),
        (
            "masked access_token",
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": "1//real-rt",
                "access_token": "***tok",
                "dpop_key": valid_dk,
            }),
        ),
        (
            "control char in refresh_token",
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": "1//real\nrt",
                "dpop_key": valid_dk,
            }),
        ),
        (
            "control char in email",
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": "1//real-rt",
                "dpop_key": valid_dk,
                "email": "a@b.com\r\nbcc:x",
            }),
        ),
        (
            "non-string proxy",
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": "1//real-rt",
                "dpop_key": valid_dk,
                "proxy": 12345,
            }),
        ),
        (
            "non-string google_plan_proxy",
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": "1//real-rt",
                "dpop_key": valid_dk,
                "google_plan_proxy": true,
            }),
        ),
        (
            "non-string account_id",
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": "1//real-rt",
                "dpop_key": valid_dk,
                "account_id": ["agy-1"],
            }),
        ),
        (
            "invalid explicit account_id",
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": "1//real-rt",
                "dpop_key": valid_dk,
                "account_id": "../escape",
            }),
        ),
        (
            "max_concurrency zero",
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": "1//real-rt",
                "dpop_key": valid_dk,
                "max_concurrency": 0,
            }),
        ),
        (
            "max_concurrency too large",
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": "1//real-rt",
                "dpop_key": valid_dk,
                "max_concurrency": 999,
            }),
        ),
        (
            "max_concurrency non-integer",
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": "1//real-rt",
                "dpop_key": valid_dk,
                "max_concurrency": "4",
            }),
        ),
        (
            "conflicting proxy vs google_plan_proxy",
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": "1//real-rt",
                "dpop_key": valid_dk,
                "proxy": "http://127.0.0.1:8080",
                "google_plan_proxy": "http://127.0.0.1:8081",
            }),
        ),
    ];

    for (label, item) in dirty_payloads {
        let body = serde_json::json!({
            "group_name": "AGY_VAL",
            "json": item.to_string(),
        })
        .to_string();
        let resp = imp_app
            .clone()
            .oneshot(req("POST", "/accounts/import", Some(&body)))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "脏输入 `{label}` 必须返回 400"
        );
    }

    // 超出批量上限（501 条）直接 400
    let too_many: Vec<serde_json::Value> = (0..501)
        .map(|i| {
            serde_json::json!({
                "type": "google-plan",
                "refresh_token": format!("1//rt-{i}"),
                "dpop_key": valid_dk,
            })
        })
        .collect();
    let too_many_body = serde_json::json!({
        "group_name": "AGY_VAL",
        "json": serde_json::Value::Array(too_many).to_string(),
    })
    .to_string();
    let resp = imp_app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&too_many_body)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "批量 > 500 必须 400");

    // 合法显式 account_id + max_concurrency=8 + 同值 proxy/google_plan_proxy 放行
    let valid_body = serde_json::json!({
        "group_name": "AGY_VAL",
        "json": serde_json::json!({
            "type": "google-plan",
            "account_id": "agy-val-ok",
            "refresh_token": "1//rt-valid-1",
            "dpop_key": valid_dk,
            "max_concurrency": 8,
            "proxy": "http://127.0.0.1:8080",
            "google_plan_proxy": "http://127.0.0.1:8080",
        })
        .to_string(),
    })
    .to_string();
    let ok_resp = imp_app
        .clone()
        .oneshot(req("POST", "/accounts/import", Some(&valid_body)))
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let saved = imp_store.get_account("agy-val-ok").unwrap().unwrap();
    assert_eq!(saved.max_concurrency, 8);
}

/// 审查 S8 回归:3P 导入与 OAuth 同口径 —— 解析不出任何出口代理时 fail-closed 跳过,显式 `allow_direct`
/// 才放行;重新导入已绑定 3P 出口的号默认不改写 `google_plan_proxy`(换出口 = 换 IP),
/// 显式 `overwrite_google_plan_proxy: true` 才覆盖。
#[tokio::test]
async fn import_google_plan_requires_allow_direct_and_keeps_bound_gp_proxy_unless_overwritten() {
    let (app, store) = app_with_workers(vec![]);
    store.create_group("AGY", "", "").unwrap();
    let (dpop1, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let (dpop2, _) = gw_google_plan::dpop::DpopKey::generate().unwrap();
    let import = |extra_body: serde_json::Value, record: serde_json::Value| {
        let mut body = serde_json::json!({ "group_name": "AGY", "json": record.to_string() });
        for (k, v) in extra_body.as_object().unwrap() {
            body[k] = v.clone();
        }
        req("POST", "/accounts/import", Some(&body.to_string()))
    };
    let record = |email: &str, rt: &str, dpop: &str| {
        serde_json::json!({
            "type": "google-plan", "email": email, "sub": format!("sub-{email}"),
            "refresh_token": rt, "dpop_key": dpop,
        })
    };

    // 1) 新建纯 3P、没有任何出口 → 跳过,不落库。
    let resp = app
        .clone()
        .oneshot(import(serde_json::json!({}), record("direct@gmail.com", "1//gp-d1", &dpop1)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = json_body(resp).await;
    assert_eq!(v["created"], 0, "{v}");
    assert_eq!(v["skipped"], 1, "{v}");
    assert!(v["items"][0]["reason"].as_str().unwrap().contains("allow_direct"), "{v}");
    assert!(store.get_account("agy-direct").unwrap().is_none());

    // 2) 显式 allow_direct → 放行创建。
    let resp = app
        .clone()
        .oneshot(import(
            serde_json::json!({"allow_direct": true}),
            record("direct@gmail.com", "1//gp-d1", &dpop1),
        ))
        .await
        .unwrap();
    assert_eq!(json_body(resp).await["created"], 1);

    // 3) 已绑定专属 3P 出口的号:重新导入带 batch_proxy,默认不改写 google_plan_proxy。
    store
        .create_account(
            "agy-bound",
            "AGY",
            "agy",
            2,
            &serde_json::json!({
                "agy_disabled": true,
                "email": "bound@gmail.com",
                "google_plan_enabled": true,
                "google_plan_email": "bound@gmail.com",
                "google_plan_sub": "sub-bound@gmail.com",
                "google_plan_refresh_token": "1//gp-old",
                "google_plan_dpop_key": dpop1,
                "google_plan_proxy": "http://gp-old:8080",
            })
            .to_string(),
        )
        .unwrap();
    let gp_proxy = |store: &gw_store::SqliteStore| -> serde_json::Value {
        let extra: serde_json::Value =
            serde_json::from_str(&store.get_account("agy-bound").unwrap().unwrap().extra).unwrap();
        extra["google_plan_proxy"].clone()
    };
    let resp = app
        .clone()
        .oneshot(import(
            serde_json::json!({"batch_proxy": "http://gp-new:8080"}),
            record("bound@gmail.com", "1//gp-rotated", &dpop2),
        ))
        .await
        .unwrap();
    let v = json_body(resp).await;
    assert_eq!(v["merged"], 1, "{v}");
    assert_eq!(gp_proxy(&store), "http://gp-old:8080", "默认不改写已绑定的 3P 出口");

    // 4) 显式 overwrite_google_plan_proxy → 覆盖。
    let resp = app
        .clone()
        .oneshot(import(
            serde_json::json!({"batch_proxy": "http://gp-new:8080", "overwrite_google_plan_proxy": true}),
            record("bound@gmail.com", "1//gp-rotated-2", &dpop2),
        ))
        .await
        .unwrap();
    let v = json_body(resp).await;
    assert_eq!(v["merged"], 1, "{v}");
    assert_eq!(gp_proxy(&store), "http://gp-new:8080");
}
