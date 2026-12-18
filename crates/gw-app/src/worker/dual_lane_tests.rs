use super::*;
use gw_core::account::{GlobalThirdPartyPriority, GOOGLE_PLAN_EXTRA_PREFIX};
use gw_core::error::{AccountIssue, RequestDelivery};
use gw_core::provider::QuotaWindow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

fn enabled_tp_policy() -> ThirdPartyPolicy {
    ThirdPartyPolicy {
        enabled: true,
        priority: GlobalThirdPartyPriority::ThirdPartyFirst,
    }
}

struct DualMockProvider {
    family: &'static str,
    calls: parking_lot::Mutex<Vec<(String, String)>>,
    observed_access_tokens: parking_lot::Mutex<Vec<Option<String>>>,
    refresh_calls: AtomicUsize,
    quota_calls: parking_lot::Mutex<Vec<String>>,
    oauth_calls: AtomicUsize,
    /// 按 account_id 注入错误（每调用弹出队首，空则成功返回文本流）。
    scripted_errors: parking_lot::Mutex<HashMap<String, std::collections::VecDeque<UpstreamError>>>,
    /// 按 account_id 注入流内错误（已发完 message_start 后返回 Err，用于测 mid-stream GuardBlocked）。
    scripted_stream_errors:
        parking_lot::Mutex<HashMap<String, std::collections::VecDeque<UpstreamError>>>,
    /// 按 account_id 注入 refresh_auth 错误（用于测单通道首轮 refresh GuardBlocked）。
    scripted_refresh_errors:
        parking_lot::Mutex<HashMap<String, std::collections::VecDeque<UpstreamError>>>,
    /// 可选同步闸门：(entered, release)，让测试在 chat() 在途时确定性触发熔断器取消。
    chat_gate: parking_lot::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// 可选刷新同步闸门：(entered, release)，让测试在 refresh_auth() 在途时并发解绑/移除账号。
    refresh_gate: parking_lot::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// 可选注入的 oauth_exchange 错误（用于测 M7 `not_submitted` 标记）。
    oauth_error: parking_lot::Mutex<Option<UpstreamError>>,
    /// 活跃守护进程模拟（仅测试用）。
    alive_daemons: parking_lot::Mutex<HashSet<String>>,
    local_quota: bool,
    guard_tripped: std::sync::atomic::AtomicBool,
    guard_resets: AtomicUsize,
    models: parking_lot::Mutex<Vec<gw_core::model::ModelInfo>>,
    unsupported_models: parking_lot::Mutex<HashSet<String>>,
}

impl DualMockProvider {
    fn new(family: &'static str) -> Self {
        Self {
            family,
            calls: parking_lot::Mutex::new(Vec::new()),
            observed_access_tokens: parking_lot::Mutex::new(Vec::new()),
            refresh_calls: AtomicUsize::new(0),
            quota_calls: parking_lot::Mutex::new(Vec::new()),
            oauth_calls: AtomicUsize::new(0),
            scripted_errors: parking_lot::Mutex::new(HashMap::new()),
            scripted_stream_errors: parking_lot::Mutex::new(HashMap::new()),
            scripted_refresh_errors: parking_lot::Mutex::new(HashMap::new()),
            chat_gate: parking_lot::Mutex::new(None),
            refresh_gate: parking_lot::Mutex::new(None),
            oauth_error: parking_lot::Mutex::new(None),
            alive_daemons: parking_lot::Mutex::new(HashSet::new()),
            local_quota: family == "google-plan",
            guard_tripped: std::sync::atomic::AtomicBool::new(false),
            guard_resets: AtomicUsize::new(0),
            models: parking_lot::Mutex::new(Vec::new()),
            unsupported_models: parking_lot::Mutex::new(HashSet::new()),
        }
    }

    fn push_error(&self, account_id: &str, err: UpstreamError) {
        self.scripted_errors
            .lock()
            .entry(account_id.to_string())
            .or_default()
            .push_back(err);
    }

    fn push_refresh_error(&self, account_id: &str, err: UpstreamError) {
        self.scripted_refresh_errors
            .lock()
            .entry(account_id.to_string())
            .or_default()
            .push_back(err);
    }

    fn take_calls(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.calls.lock())
    }
}

#[async_trait::async_trait]
impl Provider for DualMockProvider {
    fn family(&self) -> &'static str {
        self.family
    }

    fn account_schema(&self) -> &'static [gw_core::account::FieldSpec] {
        &[]
    }

    fn openai_wire(&self) -> bool {
        self.family == "agy"
    }

    fn refresh_exempt(&self, _account: &Account) -> bool {
        false
    }

    fn quota_is_local(&self) -> bool {
        self.local_quota
    }

    fn feature_config_health(&self) -> Option<serde_json::Value> {
        if self.family == "google-plan" {
            let tripped = self.guard_tripped.load(Ordering::SeqCst);
            Some(serde_json::json!({
                "tripped": tripped,
                "code": if tripped { "inference_dpop_required" } else { "" },
                "field": if tripped { "www-authenticate" } else { "" },
                "pinned_client": "opencode/2.5.1",
            }))
        } else {
            None
        }
    }

    fn reset_protocol_guard(&self) {
        self.guard_tripped.store(false, Ordering::SeqCst);
        self.guard_resets.fetch_add(1, Ordering::SeqCst);
    }

    fn account_routable(&self, account: &Account) -> bool {
        if self.family == "agy" {
            !gw_core::account::is_agy_channel_disabled(account)
        } else {
            true
        }
    }

    fn account_supports_model(&self, account: &Account, model: &str) -> bool {
        if self.unsupported_models.lock().contains(model) {
            return false;
        }
        if self.family == "google-plan" {
            gw_google_plan::models::is_model_supported(model)
                && gw_core::account::model_allowlist_allows(account, model)
        } else {
            gw_core::account::model_allowlist_allows(account, model)
        }
    }


    async fn list_models(&self) -> Result<Vec<gw_core::model::ModelInfo>, UpstreamError> {
        Ok(self.models.lock().clone())
    }

    async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
        let gate = self.refresh_gate.lock().clone();
        if let Some((entered, release)) = gate {
            entered.notify_one();
            release.notified().await;
        }
        let n = self.refresh_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(err) = self
            .scripted_refresh_errors
            .lock()
            .get_mut(&account.account_id)
            .and_then(|q| q.pop_front())
        {
            return Err(err);
        }
        let mut next = account.clone();
        next.extra.insert(
            "access_token".into(),
            serde_json::json!(format!("{}-at-{n}", self.family)),
        );
        next.extra.insert(
            "refresh_token".into(),
            serde_json::json!(format!("{}-rt-{n}", self.family)),
        );
        next.extra.insert(
            "expires_at".into(),
            serde_json::json!("2099-01-01T00:00:00Z"),
        );
        Ok(next)
    }

    async fn account_quota(&self, account: &Account) -> Result<Option<AccountQuota>, UpstreamError> {
        self.quota_calls.lock().push(account.account_id.clone());
        if self.family == "google-plan" {
            let mut q = AccountQuota::from_windows(
                vec![QuotaWindow {
                    label: "7d 授权寿命".into(),
                    percent_used: 25.0,
                    reset_at: Some(now_unix() + 5 * 86_400),
                    window_secs: Some(7 * 86_400),
                    model_prefixes: vec![],
                    exclude_prefixes: vec![],
                    observed_at: None,
                }],
                None,
            );
            q.plan_tier = Some("Ultra 3P".into());
            return Ok(Some(q));
        }
        Ok(None)
    }

    async fn oauth_exchange(
        &self,
        _proxy: Option<&str>,
        code: &str,
        _verifier: &str,
        _state: &str,
    ) -> Result<serde_json::Value, UpstreamError> {
        self.oauth_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(err) = self.oauth_error.lock().take() {
            return Err(err);
        }
        if self.family == "google-plan" {
            Ok(serde_json::json!({
                "provider": "google-plan",
                "code_echo": code,
                "refresh_token": "1//gp-exchanged",
                "dpop_key": "dpop-exchanged",
            }))
        } else {
            Err(UpstreamError::bad_request("agy does not support oauth_exchange"))
        }
    }

    async fn chat(
        &self,
        req: ChatRequest,
        ctx: &CallCtx,
    ) -> Result<gw_core::provider::ChatStream, UpstreamError> {
        self.calls
            .lock()
            .push((ctx.account.account_id.clone(), req.model.clone()));
        self.observed_access_tokens
            .lock()
            .push(ctx.account.extra_str("access_token").map(str::to_string));
        let gate = self.chat_gate.lock().clone();
        if let Some((entered, release)) = gate {
            entered.notify_one();
            release.notified().await;
        }
        if let Some(err) = self
            .scripted_errors
            .lock()
            .get_mut(&ctx.account.account_id)
            .and_then(|q| q.pop_front())
        {
            return Err(err);
        }
        if let Some(err) = self
            .scripted_stream_errors
            .lock()
            .get_mut(&ctx.account.account_id)
            .and_then(|q| q.pop_front())
        {
            return Ok(Box::pin(futures::stream::iter(vec![
                Ok(StreamItem::Sse(SseEvent::new(
                    "message_start",
                    serde_json::json!({"type":"message_start","message":{"id":"m1","type":"message","role":"assistant","model":req.model,"content":[],"usage":{"input_tokens":10,"output_tokens":0}}}),
                ))),
                Err(err),
            ])));
        }
        let label = format!("{}:{}", self.family, ctx.account.account_id);
        Ok(Box::pin(futures::stream::iter(vec![
            Ok(StreamItem::Sse(SseEvent::new(
                "message_start",
                serde_json::json!({"type":"message_start","message":{"id":"m1","type":"message","role":"assistant","model":req.model,"content":[],"usage":{"input_tokens":10,"output_tokens":0}}}),
            ))),
            Ok(StreamItem::Sse(SseEvent::new(
                "content_block_start",
                serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            ))),
            Ok(StreamItem::Sse(SseEvent::new(
                "content_block_delta",
                serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":label}}),
            ))),
            Ok(StreamItem::Sse(SseEvent::new(
                "content_block_stop",
                serde_json::json!({"type":"content_block_stop","index":0}),
            ))),
            Ok(StreamItem::Sse(SseEvent::new(
                "message_delta",
                serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
            ))),
            Ok(StreamItem::Sse(SseEvent::new(
                "message_stop",
                serde_json::json!({"type":"message_stop"}),
            ))),
            Ok(StreamItem::Usage(ChatUsage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            })),
        ])))
    }
}

fn make_agy_account(id: &str, extra: &[(&str, serde_json::Value)]) -> Account {
    let mut map = BTreeMap::new();
    map.insert("refresh_token".into(), serde_json::json!("1//agy-rt"));
    map.insert("access_token".into(), serde_json::json!("agy-at"));
    map.insert("expires_at".into(), serde_json::json!("2099-01-01T00:00:00Z"));
    for (k, v) in extra {
        if v.is_null() {
            map.remove(*k);
        } else {
            map.insert((*k).to_string(), v.clone());
        }
    }
    Account {
        account_id: id.to_string(),
        provider: "agy".to_string(),
        max_concurrency: 2,
        disabled: false,
        created_at: 0,
        extra: map,
    }
}

fn bind_3p(extra: &mut Vec<(&'static str, serde_json::Value)>) {
    extra.push(("google_plan_refresh_token", serde_json::json!("1//gp-rt")));
    extra.push(("google_plan_dpop_key", serde_json::json!("dpop-test-key")));
    extra.push(("google_plan_access_token", serde_json::json!("gp-at")));
    extra.push(("google_plan_expires_at", serde_json::json!("2099-01-01T00:00:00Z")));
    extra.push(("google_plan_auth_issued_at", serde_json::json!("2026-12-10T00:00:00Z")));
}

struct DualRig {
    st: Arc<WorkerState>,
    agy: Arc<DualMockProvider>,
    tp: Arc<DualMockProvider>,
    store: Arc<SqliteStore>,
}

fn fast_gp_test_config() -> gw_core::config::GooglePlanSchedulerConfig {
    gw_core::config::GooglePlanSchedulerConfig {
        affinity_hold_ms: 0,
        start_spacing_min_ms: 0,
        start_spacing_max_ms: 0,
        warmup_enabled: false,
        tenant_subset_size: 0,
        replay_backoff_min_ms: 0,
        replay_backoff_max_ms: 0,
        agy_lazy_quota_probe: false,
        ..Default::default()
    }
}

fn build_dual_rig(
    accounts: Vec<Account>,
    policy: ThirdPartyPolicy,
    sched_cfg: gw_core::config::SchedulerConfig,
) -> DualRig {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    for acc in &accounts {
        store
            .create_account(
                &acc.account_id,
                "AGY",
                "agy",
                acc.max_concurrency as i64,
                &serde_json::to_string(&acc.extra).unwrap(),
            )
            .unwrap();
    }
    let agy_provider = Arc::new(DualMockProvider::new("agy"));
    let tp_provider = Arc::new(DualMockProvider::new("google-plan"));

    let parent_arcs: Vec<Arc<Account>> = accounts.into_iter().map(Arc::new).collect();
    let tp_arcs: Vec<Arc<Account>> = parent_arcs
        .iter()
        .filter_map(|a| gw_core::account::project_google_plan_account(a.as_ref()))
        .map(Arc::new)
        .collect();

    let shared_views = Arc::new(parking_lot::RwLock::new(HashMap::new()));
    let shared_pending = PendingWrites::new();
    let shared_limits = Arc::new(scheduler::SharedLaneLimits::default());
    let usage_sink: Option<Arc<dyn UsageSink>> = Some(store.clone() as Arc<dyn UsageSink>);

    let tp_breaker = Arc::new(
        pool_breaker::Runtime::new_scoped(
            store.clone(),
            Arc::new(std::sync::Mutex::new(pool_breaker::Breaker::default())),
            pool_breaker::Scope::GooglePlan,
        )
        .unwrap(),
    );

    let shared_tp_policy = Arc::new(parking_lot::RwLock::new(policy));
    let tp_state = Arc::new(WorkerState {
        breaker: Some(tp_breaker),
        instance: 7,
        egress_desc: "test".into(),
        group: "AGY".into(),
        provider: tp_provider.clone(),
        third_party: ThirdPartySlot::none(),
        extra_write_prefix: Some(GOOGLE_PLAN_EXTRA_PREFIX),
        third_party_policy: shared_tp_policy.clone(),
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        scheduler: AccountScheduler::new(tp_arcs, &sched_cfg)
            .with_shared_limits(shared_limits.clone())
            .with_google_plan_config(&fast_gp_test_config()),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink: usage_sink.clone(),
        pending_writes: shared_pending.clone(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: Some(store.clone()),
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: shared_views.clone(),
        _client: reqwest::Client::new(),
    });

    let st = Arc::new(WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "test".into(),
        group: "AGY".into(),
        provider: agy_provider.clone(),
        third_party: ThirdPartySlot::ready(tp_state),
        extra_write_prefix: None,
        third_party_policy: shared_tp_policy,
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        scheduler: AccountScheduler::new(parent_arcs, &sched_cfg)
            .with_shared_limits(shared_limits)
            .with_google_plan_config(&fast_gp_test_config()),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink,
        pending_writes: shared_pending,
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: Some(store.clone()),
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: shared_views,
        _client: reqwest::Client::new(),
    });

    DualRig {
        st,
        agy: agy_provider,
        tp: tp_provider,
        store,
    }
}

async fn send_chat(st: &Arc<WorkerState>, model: &str, wire: Wire) -> (StatusCode, String) {
    let body = serde_json::json!({
        "model": model,
        "max_tokens": 32,
        "stream": false,
        "messages": [{"role": "user", "content": "hello"}],
    });
    send_chat_body(st, body, wire).await
}

async fn send_chat_body(
    st: &Arc<WorkerState>,
    body: serde_json::Value,
    wire: Wire,
) -> (StatusCode, String) {
    let resp = handle_chat(st.clone(), HeaderMap::new(), body, wire).await;
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

#[tokio::test]
async fn third_party_refresh_persists_only_prefixed_keys_without_clobbering_agy() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-1", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();
    let tp_acc = tp_st.scheduler.account("acc-1").unwrap();

    // 1) 3P 通道强制刷新：必须仅改写 google_plan_* 键，绝不覆盖 AGY 的 access_token/refresh_token
    let refreshed_tp = tp_st.force_refresh(tp_acc).await.unwrap();
    assert_eq!(refreshed_tp.extra_str("access_token"), Some("google-plan-at-1"));
    assert_eq!(refreshed_tp.extra_str("refresh_token"), Some("google-plan-rt-1"));
    assert!(!tp_st.scheduler.is_extra_dirty("acc-1"));

    let row = rig.store.get_account("acc-1").unwrap().unwrap();
    let db_extra: BTreeMap<String, serde_json::Value> = serde_json::from_str(&row.extra).unwrap();
    assert_eq!(db_extra.get("access_token"), Some(&serde_json::json!("agy-at")), "AGY AT 不得被覆盖");
    assert_eq!(db_extra.get("refresh_token"), Some(&serde_json::json!("1//agy-rt")), "AGY RT 不得被覆盖");
    assert_eq!(
        db_extra.get("google_plan_access_token"),
        Some(&serde_json::json!("google-plan-at-1"))
    );
    assert_eq!(
        db_extra.get("google_plan_refresh_token"),
        Some(&serde_json::json!("google-plan-rt-1"))
    );

    // 2) 随后宿主 AGY 通道在不先 sync 的情况下刷新自身凭据：不得因 3P 已推进 google_plan_access_token 而触发假冲突
    let agy_acc = rig.st.scheduler.account("acc-1").unwrap();
    let refreshed_agy = rig.st.force_refresh(agy_acc).await.unwrap();
    assert_eq!(refreshed_agy.extra_str("access_token"), Some("agy-at-1"));

    let row2 = rig.store.get_account("acc-1").unwrap().unwrap();
    let db_extra2: BTreeMap<String, serde_json::Value> = serde_json::from_str(&row2.extra).unwrap();
    assert_eq!(db_extra2.get("access_token"), Some(&serde_json::json!("agy-at-1")));
    assert_eq!(db_extra2.get("refresh_token"), Some(&serde_json::json!("agy-rt-1")));
    assert_eq!(
        db_extra2.get("google_plan_access_token"),
        Some(&serde_json::json!("google-plan-at-1")),
        "AGY 刷新不得覆盖 3P 凭据"
    );
}

#[tokio::test]
async fn dual_lane_respects_wire_model_global_toggle_and_priority() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-1", &extra)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );

    // 1) Anthropic + gemini-4-neon + ThirdPartyFirst -> 走 3P
    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("google-plan:acc-1"), "body={body}");
    assert_eq!(rig.tp.take_calls().len(), 1);
    assert!(rig.agy.take_calls().is_empty());

    // 2) OpenAI Chat wire 即使模型是 gemini-4-neon 也严格仅走 AGY
    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::OpenAiChat { include_usage: false }).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("agy:acc-1"), "body={body}");
    assert_eq!(rig.agy.take_calls().len(), 1);
    assert!(rig.tp.take_calls().is_empty());

    // 3) 非 Gemini 4 模型（如 claude-opus-4-6）即使 Anthropic 也严格仅走 AGY
    let (status, body) = send_chat(&rig.st, "claude-opus-4-6", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("agy:acc-1"), "body={body}");
    assert_eq!(rig.agy.take_calls().len(), 1);
    assert!(rig.tp.take_calls().is_empty());

    // 4) 热切全局策略为 AgyFirst -> gemini-4-neon 改走 AGY
    rig.st.third_party_policy.write().priority = GlobalThirdPartyPriority::AgyFirst;
    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("agy:acc-1"), "body={body}");
    assert_eq!(rig.agy.take_calls().len(), 1);
    assert!(rig.tp.take_calls().is_empty());

    // 5) 热关全局开关 agy_third_party_enabled=false -> 即使 ThirdPartyFirst 也仅走 AGY
    {
        let mut p = rig.st.third_party_policy.write();
        p.priority = GlobalThirdPartyPriority::ThirdPartyFirst;
        p.enabled = false;
    }
    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("agy:acc-1"), "body={body}");
    assert_eq!(rig.agy.take_calls().len(), 1);
    assert!(rig.tp.take_calls().is_empty());
}

#[tokio::test]
async fn dual_lane_per_account_priority_override_and_bidirectional_fallback() {
    let mut e_override = vec![("google_plan_priority", serde_json::json!("agy_first"))];
    bind_3p(&mut e_override);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-ovr", &e_override)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );

    // 全局 ThirdPartyFirst，但 acc-ovr 单号覆盖为 agy_first -> Pass 1(3P, Matches) 跳过，Pass 2(AGY, Differs) 命中 AGY
    let (status, body) = send_chat(&rig.st, "gemini-4-hydrogen", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("agy:acc-ovr"), "body={body}");
    assert_eq!(rig.agy.take_calls().len(), 1);
    assert!(rig.tp.take_calls().is_empty());

    // AGY 故障（QuotaExhausted）-> 自动回退到 acc-ovr 自己的 3P 通道（Pass 4）
    rig.agy.push_error(
        "acc-ovr",
        UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "agy quota full")
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    let (status, body) = send_chat(&rig.st, "gemini-4-hydrogen", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("google-plan:acc-ovr"), "body={body}");
    assert_eq!(rig.agy.take_calls().len(), 1);
    assert_eq!(rig.tp.take_calls().len(), 1);

    // 客户端 4xx BadRequest 绝不跨通道回退
    let mut e_plain = vec![];
    bind_3p(&mut e_plain);
    let rig2 = build_dual_rig(
        vec![make_agy_account("acc-2", &e_plain)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );
    rig2.tp.push_error(
        "acc-2",
        UpstreamError::bad_request("invalid tool schema")
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    let (status, _) = send_chat(&rig2.st, "gemini-4-carbon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(rig2.tp.take_calls().len(), 1);
    assert!(rig2.agy.take_calls().is_empty(), "400 BadRequest 绝不得回退到 AGY");
}


#[tokio::test]
async fn dual_lane_prompt_fallback_does_not_burn_queue_wait_when_opposite_lane_healthy() {
    tokio::time::pause();
    let mut extra = vec![("queue_enabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    let cfg = gw_core::config::SchedulerConfig {
        queue_wait_ms: 60_000,
        rate_limit_cooldown_secs: 30,
        ..Default::default()
    };
    let rig = build_dual_rig(
        vec![make_agy_account("acc-1", &extra)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        cfg,
    );
    // 把 3P 通道的 acc-1 放进 30s 限流冷却（但 AGY 通道健康立即可用）
    rig.st
        .third_party_state()
        .unwrap()
        .scheduler
        .report_failure("acc-1", UpstreamErrorKind::RateLimited);

    let start = tokio::time::Instant::now();
    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    let elapsed = start.elapsed();

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("agy:acc-1"), "应立刻回退到健康 AGY，body={body}");
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "有健康兜底通道时绝不白等 30s 冷却队列，实际耗时 {elapsed:?}"
    );
}

#[tokio::test]
async fn agy_disabled_account_never_spawns_agy_sweep_or_health_refresh_and_retires_daemon() {
    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-3p-only", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    // 模拟该号之前有一个存活的 AGY daemon
    rig.agy.alive_daemons.lock().insert("acc-3p-only".into());

    // warm_subscription_titles 跳过 agy_disabled 号
    rig.st.warm_subscription_titles();
    assert!(rig.st.quota_inflight.lock().is_empty());

    // sweep_stale_quotas 跳过 agy_disabled 号，绝不触发 AGY 配额刷新
    rig.st.sweep_stale_quotas().await;
    assert!(rig.agy.quota_calls.lock().is_empty());

    // /health 绝不触发 AGY 配额刷新，但准确返回嵌入式 3P 7d 配额与能力
    let resp = health(State(rig.st.clone())).await.into_response();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let j: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(j["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "google_plan_embedded"));
    assert_eq!(j["pool_breaker"]["scope"], "default");
    assert_eq!(j["google_plan_pool_breaker"]["scope"], "google_plan");
    let gp = &j["accounts_status"][0]["google_plan"];
    assert_eq!(gp["bound"], true);
    assert_eq!(gp["enabled"], true);
    assert_eq!(gp["priority"], "inherit");
    assert_eq!(gp["agy_disabled"], true);
    assert_eq!(gp["disabled"], false);
    assert_eq!(gp["quota"]["plan_tier"], "Ultra 3P");
    assert!(rig.agy.quota_calls.lock().is_empty());
    assert_eq!(rig.tp.quota_calls.lock().len(), 1);
}

#[tokio::test]
async fn control_endpoints_oauth_exchange_settings_sync_and_isolated_reset_google_plan() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-1", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );

    // 1) /settings-sync 含独立 google_plan_pool_breaker
    let resp = settings_sync(State(rig.st.clone())).await.into_response();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let ss: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(ss["pool_breaker"]["scope"], "default");
    assert_eq!(ss["google_plan_pool_breaker"]["scope"], "google_plan");

    // 2) /oauth/exchange 在 AGY worker 上自动委派给嵌入式 3P provider
    let resp = oauth_exchange(
        State(rig.st.clone()),
        Json(OAuthExchangeBody {
            proxy: None,
            code: "code-123".into(),
            verifier: "ver-123".into(),
            state: "{}".into(),
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let ex: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(ex["provider"], "google-plan");
    assert_eq!(ex["code_echo"], "code-123");
    assert_eq!(rig.tp.oauth_calls.load(Ordering::SeqCst), 1);
    assert_eq!(rig.agy.oauth_calls.load(Ordering::SeqCst), 0);

    // 3) /accounts/{id}/reset-google-plan 仅重置 3P 运行态，绝不解除 AGY 的封禁/禁用
    rig.st
        .scheduler
        .report_failure("acc-1", UpstreamErrorKind::TokenInvalid);
    let tp_st = rig.st.third_party_state().unwrap();
    tp_st
        .scheduler
        .report_failure("acc-1", UpstreamErrorKind::TokenInvalid);
    tp_st
        .quota_cache
        .lock()
        .insert("acc-1".into(), (None, std::time::Instant::now()));
    tp_st
        .rejection_refresh_at
        .lock()
        .insert("acc-1".into(), std::time::Instant::now());
    assert!(rig.st.scheduler.is_disabled("acc-1"));
    assert!(tp_st.scheduler.is_disabled("acc-1"));

    let resp = reset_google_plan_account(
        State(rig.st.clone()),
        axum::extract::Path("acc-1".into()),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(!tp_st.scheduler.is_disabled("acc-1"), "3P 应已重置");
    assert!(!tp_st.quota_cache.lock().contains_key("acc-1"));
    assert!(!tp_st.rejection_refresh_at.lock().contains_key("acc-1"));
    assert!(
        rig.st.scheduler.is_disabled("acc-1"),
        "AGY 禁用状态绝不得被 reset-google-plan 碰动"
    );
}

#[tokio::test]
async fn sync_accounts_from_db_updates_embedded_3p_and_evicts_stale_caches() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-1", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();
    tp_st
        .quota_cache
        .lock()
        .insert("acc-1".into(), (None, std::time::Instant::now()));
    tp_st
        .rejection_refresh_at
        .lock()
        .insert("acc-1".into(), std::time::Instant::now());

    // 模拟管理员在 DB 中给 acc-1 7 天续签新 3P RT
    let mut updated_extra = rig.st.scheduler.account("acc-1").unwrap().extra.clone();
    updated_extra.insert(
        "google_plan_refresh_token".into(),
        serde_json::json!("1//gp-rt-renewed"),
    );
    rig.store
        .update_account(
            "acc-1",
            &gw_core::store::AccountPatch {
                extra: Some(serde_json::to_string(&updated_extra).unwrap()),
                ..Default::default()
            },
        )
        .unwrap();

    rig.st.sync_accounts_from_db().await;
    assert_eq!(
        tp_st
            .scheduler
            .account("acc-1")
            .unwrap()
            .extra_str("refresh_token"),
        Some("1//gp-rt-renewed")
    );
    assert!(
        !tp_st.quota_cache.lock().contains_key("acc-1"),
        "3P 凭据变化必须驱逐 tp.quota_cache"
    );
    assert!(
        !tp_st.rejection_refresh_at.lock().contains_key("acc-1"),
        "3P 凭据变化必须驱逐 tp.rejection_refresh_at"
    );

    // 模拟管理员解绑 3P
    assert!(rig.store.unbind_google_plan("acc-1").unwrap());
    rig.st.sync_accounts_from_db().await;
    assert!(
        tp_st.scheduler.account("acc-1").is_none(),
        "解绑后 3P 调度池应移除该账号"
    );
    assert!(
        rig.st.scheduler.account("acc-1").is_some(),
        "解绑 3P 不影响宿主 AGY 账号"
    );
}

#[tokio::test]
async fn dual_lane_protocol_guard_falls_back_to_agy_and_resets_via_control_endpoint() {
    let mut e1 = vec![];
    bind_3p(&mut e1);
    let mut e2 = vec![];
    bind_3p(&mut e2);
    let rig = build_dual_rig(
        vec![
            make_agy_account("acc-1", &e1),
            make_agy_account("acc-2", &e2),
        ],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );

    // 1) 首次触发 3P 通道协议守卫（NotSubmitted）：应记录 guard_blocked、单次即短路不遍历全部 3P 号，并立即回落 AGY
    for id in ["acc-1", "acc-2"] {
        rig.tp.push_error(
            id,
            UpstreamError::new(
                UpstreamErrorKind::GuardBlocked,
                "guard_blocked: scope=google_plan code=inference_dpop_required field=www-authenticate seq=1",
            )
            .with_status(503)
            .with_delivery(RequestDelivery::NotSubmitted),
        );
    }

    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("agy:"), "3P 协议守卫拦截后应立即回落 AGY，body={body}");
    assert_eq!(
        rig.tp.take_calls().len(),
        1,
        "google-plan 通道级 GuardBlocked 应单次短路，不得再空转其余 3P 账号"
    );
    assert_eq!(rig.agy.take_calls().len(), 1);

    // 2) 守卫锁存后，后续请求应在 active_passes 阶段直接跳过 3P（0 次调用），不重复触发告警
    rig.tp.guard_tripped.store(true, Ordering::SeqCst);
    let (status2, body2) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status2, StatusCode::OK);
    assert!(body2.contains("agy:"), "守卫已锁存时应直接走 AGY，body={body2}");
    assert_eq!(
        rig.tp.take_calls().len(),
        0,
        "守卫锁存后不得再进入 3P 通道获取租约或重入"
    );
    assert_eq!(rig.agy.take_calls().len(), 1);

    let tp_st = rig.st.third_party_state().unwrap();
    let snaps = tp_st.scheduler.status_snapshot();
    assert!(
        snaps.iter().any(|s| s.guard_blocked.is_some()),
        "record_guard_blocked 必须把拦截记录写入 3P 调度器运行态"
    );

    // /health 与 /settings-sync 必须暴露 google_plan_guard.tripped == true
    let h_resp = health(State(rig.st.clone())).await.into_response();
    let h_bytes = axum::body::to_bytes(h_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let h_json: serde_json::Value = serde_json::from_slice(&h_bytes).unwrap();
    assert_eq!(h_json["google_plan_guard"]["tripped"], true);
    assert_eq!(
        h_json["google_plan_guard"]["code"],
        "inference_dpop_required"
    );

    let s_resp = settings_sync(State(rig.st.clone())).await.into_response();
    let s_bytes = axum::body::to_bytes(s_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let s_json: serde_json::Value = serde_json::from_slice(&s_bytes).unwrap();
    assert_eq!(s_json["google_plan_guard"]["tripped"], true);

    // 独立 google-plan worker（tp_st 无 third_party 字段）的 /settings-sync 也必须暴露 google_plan_guard
    let sp_resp = settings_sync(State(tp_st.clone())).await.into_response();
    let sp_bytes = axum::body::to_bytes(sp_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let sp_json: serde_json::Value = serde_json::from_slice(&sp_bytes).unwrap();
    assert_eq!(sp_json["google_plan_guard"]["tripped"], true);

    // POST /guard/google-plan/reset 解除嵌入式 3P 的协议守卫锁存
    let r_resp = reset_google_plan_guard(State(rig.st.clone()), axum::body::Bytes::new())
        .await
        .into_response();
    assert_eq!(r_resp.status(), StatusCode::OK);
    assert_eq!(rig.tp.guard_resets.load(Ordering::SeqCst), 1);
    assert!(!rig.tp.guard_tripped.load(Ordering::SeqCst));

    let s_resp2 = settings_sync(State(rig.st.clone())).await.into_response();
    let s_bytes2 = axum::body::to_bytes(s_resp2.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let s_json2: serde_json::Value = serde_json::from_slice(&s_bytes2).unwrap();
    assert_eq!(s_json2["google_plan_guard"]["tripped"], false);
}

#[tokio::test]
async fn health_hides_google_plan_embedded_when_control_routes_disabled_and_exposes_standalone_guard() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-1", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    rig.tp.guard_tripped.store(true, Ordering::SeqCst);

    // 1) control_routes_enabled == true -> capabilities 包含 google_plan_embedded
    let h_on = health(State(rig.st.clone())).await.into_response();
    let h_on_bytes = axum::body::to_bytes(h_on.into_body(), 1024 * 1024).await.unwrap();
    let h_on_json: serde_json::Value = serde_json::from_slice(&h_on_bytes).unwrap();
    let caps_on = h_on_json["capabilities"].as_array().unwrap();
    assert!(caps_on.iter().any(|c| c == "google_plan_embedded"));

    // 2) control_routes_enabled == false -> 不得对外宣告 google_plan_embedded
    let tp_st = rig.st.third_party_state().unwrap();
    let st_off = Arc::new(WorkerState {
        breaker: rig.st.breaker.clone(),
        instance: rig.st.instance,
        egress_desc: rig.st.egress_desc.clone(),
        group: rig.st.group.clone(),
        provider: rig.st.provider.clone(),
        third_party: ThirdPartySlot::ready(tp_st.clone()),
        extra_write_prefix: None,
        third_party_policy: Arc::new(parking_lot::RwLock::new(*rig.st.third_party_policy.read())),
        control_routes_enabled: false,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: rig.st.max_body_bytes,
        scheduler: AccountScheduler::new(vec![], &Default::default()),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink: None,
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: None,
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        _client: reqwest::Client::new(),
    });
    let h_off = health(State(st_off)).await.into_response();
    let h_off_bytes = axum::body::to_bytes(h_off.into_body(), 1024 * 1024).await.unwrap();
    let h_off_json: serde_json::Value = serde_json::from_slice(&h_off_bytes).unwrap();
    let caps_off = h_off_json["capabilities"].as_array().unwrap();
    assert!(
        !caps_off.iter().any(|c| c == "google_plan_embedded"),
        "控制面路由关闭时绝不可宣告 google_plan_embedded"
    );

    // 3) 独立 google-plan worker（tp_st.third_party == None）的 /health 也必须暴露 google_plan_guard
    let h_tp = health(State(tp_st)).await.into_response();
    let h_tp_bytes = axum::body::to_bytes(h_tp.into_body(), 1024 * 1024).await.unwrap();
    let h_tp_json: serde_json::Value = serde_json::from_slice(&h_tp_bytes).unwrap();
    assert_eq!(h_tp_json["google_plan_guard"]["tripped"], true);
}

#[tokio::test]
async fn agy_disabled_channel_rejected_by_control_and_test_chat_endpoints() {
    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-off", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );

    let r1 = refresh_account(State(rig.st.clone()), axum::extract::Path("acc-off".into())).await;
    assert_eq!(r1.status(), StatusCode::BAD_REQUEST);

    let r2 = quota_account(State(rig.st.clone()), axum::extract::Path("acc-off".into())).await;
    assert_eq!(r2.status(), StatusCode::BAD_REQUEST);

    let r3 = probe_account(
        State(rig.st.clone()),
        axum::extract::Path("acc-off".into()),
        axum::extract::Query(HashMap::new()),
    )
    .await;
    assert_eq!(r3.status(), StatusCode::BAD_REQUEST);

    let tc_body: account_ops::TestChatBody =
        serde_json::from_value(serde_json::json!({"model": "gemini-4-neon", "prompt": "hi"}))
            .unwrap();
    let r4 = account_ops::test_chat_account(
        State(rig.st.clone()),
        axum::extract::Path("acc-off".into()),
        Json(tc_body),
    )
    .await;
    assert_eq!(r4.status(), StatusCode::BAD_REQUEST);

    assert_eq!(rig.agy.refresh_calls.load(Ordering::SeqCst), 0);
    assert!(rig.agy.quota_calls.lock().is_empty());
    assert!(rig.agy.take_calls().is_empty());
}

#[tokio::test]
async fn sync_accounts_3p_refresh_does_not_wipe_agy_quota_cache() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-1", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    rig.st
        .quota_cache
        .lock()
        .insert("acc-1".into(), (None, std::time::Instant::now()));
    rig.st
        .rejection_refresh_at
        .lock()
        .insert("acc-1".into(), std::time::Instant::now());

    // 仅更新 DB 中的 google_plan_access_token（不改 AGY 主凭据）
    let mut updated_extra = rig.st.scheduler.account("acc-1").unwrap().extra.clone();
    updated_extra.insert(
        "google_plan_access_token".into(),
        serde_json::json!("gp-at-updated"),
    );
    rig.store
        .update_account(
            "acc-1",
            &gw_core::store::AccountPatch {
                extra: Some(serde_json::to_string(&updated_extra).unwrap()),
                ..Default::default()
            },
        )
        .unwrap();

    rig.st.sync_accounts_from_db().await;
    assert!(
        rig.st.quota_cache.lock().contains_key("acc-1"),
        "3P 凭据变化不得清空宿主 AGY 的 quota_cache"
    );
    assert!(
        rig.st.rejection_refresh_at.lock().contains_key("acc-1"),
        "3P 凭据变化不得清空宿主 AGY 的 rejection_refresh_at"
    );
}

#[tokio::test]
async fn dual_lane_breaker_cancellation_does_not_replay_in_flight_request_on_opposite_lane() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-1", &extra)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig.tp.chat_gate.lock() = Some((entered.clone(), release.clone()));

    let st_clone = rig.st.clone();
    let chat_task = tokio::spawn(async move {
        send_chat(&st_clone, "gemini-4-neon", Wire::Anthropic).await
    });

    // 等 3P 上游请求真正进入在途状态
    entered.notified().await;

    // 此时触发 3P 熔断器，取消在途 pass
    let tp_breaker = rig.st.third_party_state().unwrap().breaker.clone().unwrap();
    tp_breaker.note_issue("acc-1", AccountIssue::Suspended, None);
    assert!(tp_breaker.blocking_message().is_some());

    let (status, _body) = chat_task.await.unwrap();
    release.notify_one();

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(rig.tp.take_calls().len(), 1, "3P 已发出一笔在途请求");
    assert!(
        rig.agy.take_calls().is_empty(),
        "在途请求被熔断器取消后绝不可回落重放到 AGY 通道"
    );
}

#[tokio::test]
async fn dual_lane_guard_blocked_on_401_retry_and_skip_acquire_wait_respects_tripped_guard() {
    let mut e1 = vec![];
    bind_3p(&mut e1);
    let mut e2 = vec![];
    bind_3p(&mut e2);
    let rig = build_dual_rig(
        vec![
            make_agy_account("acc-1", &e1),
            make_agy_account("acc-2", &e2),
        ],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );

    // 1) 401 -> 同号刷新 -> 重试遇到 GuardBlocked：必须记账、单号即跳出 3P（不遍历 acc-2），回落 AGY
    rig.tp.push_error(
        "acc-1",
        UpstreamError::new(UpstreamErrorKind::TokenInvalid, "401 expired")
            .with_status(401)
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    rig.tp.push_error(
        "acc-1",
        UpstreamError::new(
            UpstreamErrorKind::GuardBlocked,
            "guard_blocked: scope=google_plan code=inference_dpop_required field=www-authenticate seq=2",
        )
        .with_status(503)
        .with_delivery(RequestDelivery::NotSubmitted),
    );
    rig.tp.push_error(
        "acc-2",
        UpstreamError::new(
            UpstreamErrorKind::GuardBlocked,
            "guard_blocked: scope=google_plan code=inference_dpop_required field=www-authenticate seq=2",
        )
        .with_status(503)
        .with_delivery(RequestDelivery::NotSubmitted),
    );

    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("agy:"), "401 重试遇到 3P GuardBlocked 应回落 AGY，body={body}");
    let tp_calls = rig.tp.take_calls();
    assert_eq!(
        tp_calls.len(),
        2,
        "应仅在 acc-1 发生 401+重试两次调用，绝不可继续风暴试探 acc-2，实际={tp_calls:?}"
    );
    assert!(tp_calls.iter().all(|(id, _)| id == "acc-1"));
    let tp_st = rig.st.third_party_state().unwrap();
    assert!(
        tp_st
            .scheduler
            .status_snapshot()
            .iter()
            .any(|s| s.guard_blocked.is_some()),
        "401 重试路径遇到 GuardBlocked 必须调用 record_guard_blocked"
    );

    // 2) 当 3P ProtocolGuard 已锁存时，lane_has_immediately_healthy_candidates 必须返回 false
    //    确保 AgyFirst 不会因误以为 3P 立即可用而跳过等待繁忙 AGY 号。
    assert!(super::chat::lane_has_immediately_healthy_candidates(
        &tp_st,
        super::chat::PriorityFilter::Matches(GlobalThirdPartyPriority::AgyFirst),
        GlobalThirdPartyPriority::AgyFirst,
        None,
        None,
        "gemini-4-neon",
    ));
    rig.tp.guard_tripped.store(true, Ordering::SeqCst);
    assert!(
        !super::chat::lane_has_immediately_healthy_candidates(
            &tp_st,
            super::chat::PriorityFilter::Matches(GlobalThirdPartyPriority::AgyFirst),
            GlobalThirdPartyPriority::AgyFirst,
            None,
            None,
            "gemini-4-neon",
        ),
        "3P ProtocolGuard 已触发时不得判定为有立即可用候选"
    );

    // 3) 非流式 mid-stream 遇到 GuardBlocked 也必须触发 record_guard_blocked
    rig.tp.guard_tripped.store(false, Ordering::SeqCst);
    let rig2 = build_dual_rig(
        vec![make_agy_account("acc-stream", &e1)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );
    rig2.tp
        .scripted_stream_errors
        .lock()
        .entry("acc-stream".into())
        .or_default()
        .push_back(
            UpstreamError::new(
                UpstreamErrorKind::GuardBlocked,
                "guard_blocked: scope=google_plan code=unknown_sse_event_type field=mystery seq=3",
            )
            .with_status(503)
            .with_delivery(RequestDelivery::Submitted),
        );
    let (s2, _) = send_chat(&rig2.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s2, StatusCode::SERVICE_UNAVAILABLE);
    let tp_st2 = rig2.st.third_party_state().unwrap();
    assert!(
        tp_st2
            .scheduler
            .status_snapshot()
            .iter()
            .any(|s| s.guard_blocked.is_some()),
        "流内 GuardBlocked 必须立即记录 guard_blocked"
    );
}

#[tokio::test]
async fn dual_lane_returns_400_no_model_support_when_routable_accounts_reject_model() {
    // 1) 组内账号启用且可路由，但 model_allowlist 仅放行 claude，不支持 gemini-4-neon -> 400 NoModelSupport
    let mut e1 = vec![(
        gw_core::account::MODEL_ALLOWLIST_KEY,
        serde_json::json!(["claude-sonnet-4-6"]),
    )];
    bind_3p(&mut e1);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-allowlist", &e1)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );
    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "活跃可路由账号不支持模型时应返回 400 NoModelSupport 而非 503 AllDisabled, body={body}"
    );
    assert!(body.contains(scheduler::AcquireError::NoModelSupport.client_message()));

    // 2) 当账号两条通道均不可路由（agy_disabled=true 且 google_plan_enabled=false）-> 仍返回 503 AllDisabled
    let mut e2 = vec![
        ("agy_disabled", serde_json::json!(true)),
        ("google_plan_enabled", serde_json::json!(false)),
    ];
    bind_3p(&mut e2);
    let rig2 = build_dual_rig(
        vec![make_agy_account("acc-all-off", &e2)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );
    let (status2, body2) = send_chat(&rig2.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(
        status2,
        StatusCode::SERVICE_UNAVAILABLE,
        "两条通道均停用时应返回 503 AllDisabled, body={body2}"
    );
    assert!(body2.contains(scheduler::AcquireError::AllDisabled.client_message()));
}

#[tokio::test]
async fn models_local_gates_agy_disabled_and_unions_embedded_3p_models_and_marks() {
    use axum::extract::{Path, State};
    use gw_core::model::ModelInfo;

    let mut e_off = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut e_off);
    let mut e_pro = vec![];
    bind_3p(&mut e_pro);

    let rig = build_dual_rig(
        vec![
            make_agy_account("acc-3p-only", &e_off),
            make_agy_account("acc-agy-pro", &e_pro),
        ],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );
    *rig.agy.models.lock() = vec![
        ModelInfo::new("claude-sonnet-4-6"),
        ModelInfo::new("gemini-4-neon"),
    ];
    *rig.tp.models.lock() = vec![
        ModelInfo::new("gemini-4-neon"),
        ModelInfo::new("gemini-4-hydrogen"),
    ];
    // 模拟 AGY Pro 不支持 gemini-4-hydrogen
    rig.agy
        .unsupported_models
        .lock()
        .insert("gemini-4-hydrogen".into());
    // 模拟 AGY 侧给 gemini-4-neon 打了不可用标记，但 3P 仍健康
    rig.st
        .scheduler
        .mark_model_unavailable("acc-agy-pro", "gemini-4-neon");

    // 1) agy_disabled=true 账号：只展示 3P Gemini 4 模型，Claude 不可用
    let resp1 = control::models_local(State(rig.st.clone()), Path("acc-3p-only".into())).await;
    assert_eq!(resp1.status(), StatusCode::OK);
    let b1: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp1.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let find_model = |v: &serde_json::Value, id: &str| {
        v["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .cloned()
            .unwrap()
    };
    assert_eq!(find_model(&b1, "claude-sonnet-4-6")["supported"], false);
    assert_eq!(find_model(&b1, "claude-sonnet-4-6")["available"], false);
    assert_eq!(find_model(&b1, "gemini-4-neon")["supported"], true);
    assert_eq!(find_model(&b1, "gemini-4-neon")["available"], true);
    assert_eq!(find_model(&b1, "gemini-4-hydrogen")["supported"], true);
    assert_eq!(find_model(&b1, "gemini-4-hydrogen")["available"], true);

    // 2) AGY Pro + 3P 账号：并集包含 gemini-4-hydrogen 且可用；AGY 标记的 gemini-4-neon 因 3P 可用仍显示 available=true
    let resp2 = control::models_local(State(rig.st.clone()), Path("acc-agy-pro".into())).await;
    assert_eq!(resp2.status(), StatusCode::OK);
    let b2: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp2.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(find_model(&b2, "claude-sonnet-4-6")["available"], true);
    assert_eq!(find_model(&b2, "gemini-4-hydrogen")["supported"], true);
    assert_eq!(find_model(&b2, "gemini-4-hydrogen")["available"], true);
    assert_eq!(find_model(&b2, "gemini-4-neon")["available"], true);
    assert!(find_model(&b2, "gemini-4-neon")["mark_remaining_secs"].is_null());
}

#[tokio::test]
async fn sync_now_immediately_retires_live_agy_daemon_when_agy_disabled_toggled() {
    use axum::extract::State;

    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-live", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    rig.agy.alive_daemons.lock().insert("acc-live".into());
    assert!(rig.agy.alive_daemons.lock().contains("acc-live"));

    let g_before = rig.st.scheduler.credential_gen("acc-live").unwrap();
    assert!(rig.st.scheduler.is_lease_still_valid("acc-live", g_before));

    // 在 DB 中将 agy_disabled 置为 true，随后触发 /sync
    let patch = gw_core::store::AccountPatch {
        extra: Some(r#"{"agy_disabled":true}"#.into()),
        ..Default::default()
    };
    rig.store
        .update_account_from_admin("acc-live", &patch, gw_store::AccountExtraEdit::Merge)
        .unwrap();

    let resp = control::sync_now(State(rig.st.clone())).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let g_after = rig.st.scheduler.credential_gen("acc-live").unwrap();
    assert_ne!(g_after, g_before, "/sync 切换 agy_disabled 后必须推进凭据世代");
    assert!(
        !rig.st.scheduler.is_lease_still_valid("acc-live", g_before),
        "/sync 切换 agy_disabled 后旧 AGY 租约必须失效"
    );
    let updated = rig.st.scheduler.account("acc-live").unwrap();
    assert!(
        !rig.agy.account_routable(updated.as_ref()),
        "切换 agy_disabled 后 AGY 通道必须不可路由"
    );
    let tp_st = rig.st.third_party_state().unwrap();
    let tp_acc = tp_st.scheduler.account("acc-live").unwrap();
    assert!(
        tp_st.provider.account_routable(tp_acc.as_ref()),
        "切换 agy_disabled 后嵌入式 3P 通道必须保持可路由"
    );
}

#[tokio::test]
async fn probe_and_test_chat_recheck_agy_disabled_after_quota_sem() {
    use axum::extract::{Path, Query, State};

    let rig = build_dual_rig(
        vec![make_agy_account("acc-toctou", &[])],
        enabled_tp_policy(),
        Default::default(),
    );

    // 占满所有 quota_sem 许可，制造排队等待窗口
    let permits = rig
        .st
        .quota_sem
        .clone()
        .acquire_many_owned(4)
        .await
        .unwrap();

    let st_probe = rig.st.clone();
    let probe_task = tokio::spawn(async move {
        control::probe_account(
            State(st_probe),
            Path("acc-toctou".into()),
            Query(HashMap::from([(
                "model".into(),
                "claude-sonnet-4-6".into(),
            )])),
        )
        .await
    });

    let st_test = rig.st.clone();
    let body: account_ops::TestChatBody = serde_json::from_value(serde_json::json!({
        "model": "claude-sonnet-4-6",
        "prompt": "hello"
    }))
    .unwrap();
    let test_task = tokio::spawn(async move {
        account_ops::test_chat_account(
            State(st_test),
            Path("acc-toctou".into()),
            Json(body),
        )
        .await
    });

    // 等两个请求都越过 pre-check 阻塞在 quota_sem 上
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    // 排队期间管理员将 agy_disabled 置为 true（即使尚未 /sync，DB 复查也能拦截）
    let patch = gw_core::store::AccountPatch {
        extra: Some(r#"{"agy_disabled":true}"#.into()),
        ..Default::default()
    };
    rig.store
        .update_account_from_admin("acc-toctou", &patch, gw_store::AccountExtraEdit::Merge)
        .unwrap();

    drop(permits);

    let probe_resp = probe_task.await.unwrap();
    let test_resp = test_task.await.unwrap();
    assert_eq!(probe_resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(test_resp.status(), StatusCode::BAD_REQUEST);
    assert!(
        rig.agy.take_calls().is_empty(),
        "拿锁后复查 agy_disabled 必须拦截，不得发出任何 AGY 上游调用"
    );
}

#[tokio::test]
async fn dual_lane_records_distinct_lane_in_request_logs_and_usage_records() {
    use gw_core::store::RequestLogFilter;

    let mut extra = vec![];
    bind_3p(&mut extra);
    let policy = ThirdPartyPolicy {
        enabled: true,
        priority: GlobalThirdPartyPriority::ThirdPartyFirst,
    };
    let rig = build_dual_rig(
        vec![make_agy_account("acc-lane", &extra)],
        policy,
        Default::default(),
    );

    // 1) 3P 支持的模型走嵌入式 google-plan 通道
    let (status_gp, body_gp) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status_gp, StatusCode::OK, "3P 请求应成功: {body_gp}");
    assert!(body_gp.contains("google-plan:acc-lane"), "应由 google-plan 通道处理: {body_gp}");

    // 2) 3P 不支持的模型走宿主 agy 通道
    let (status_agy, body_agy) = send_chat(&rig.st, "claude-opus-4-6", Wire::Anthropic).await;
    assert_eq!(status_agy, StatusCode::OK, "AGY 请求应成功: {body_agy}");
    assert!(body_agy.contains("agy:acc-lane"), "应由 agy 通道处理: {body_agy}");

    // 等待异步请求日志与用量落库完成
    assert!(
        rig.st.pending_writes.wait_idle(std::time::Duration::from_secs(5)).await,
        "异步日志与用量落库应在超时前排空"
    );

    // 校验 request_logs 中两条记录的 lane 准确区分且可按 lane 筛选
    let gp_logs = rig
        .store
        .list_request_logs(
            &RequestLogFilter {
                lane: Some("google-plan".into()),
                ..Default::default()
            },
            50,
        )
        .unwrap();
    assert_eq!(gp_logs.len(), 1);
    assert_eq!(gp_logs[0].lane, "google-plan");
    assert_eq!(gp_logs[0].account_id, "acc-lane");
    assert_eq!(gp_logs[0].model, "gemini-4-neon");

    let agy_logs = rig
        .store
        .list_request_logs(
            &RequestLogFilter {
                lane: Some("agy".into()),
                ..Default::default()
            },
            50,
        )
        .unwrap();
    assert_eq!(agy_logs.len(), 1);
    assert_eq!(agy_logs[0].lane, "agy");
    assert_eq!(agy_logs[0].account_id, "acc-lane");
    assert_eq!(agy_logs[0].model, "claude-opus-4-6");

    // 校验 usage_records：全局按号聚合包含两路，配额窗口折算排除 google-plan 通道
    let all_usage = rig
        .store
        .usage_by_model_for_account_with_lane(
            "acc-lane",
            0,
            i64::MAX,
            0,
            gw_store::LaneFilter::All,
        )
        .unwrap();
    assert_eq!(all_usage.len(), 2, "总用量应包含两路模型: {all_usage:?}");

    let window_usage = rig
        .store
        .usage_by_model_for_account_with_lane(
            "acc-lane",
            0,
            i64::MAX,
            0,
            gw_store::LaneFilter::Exclude("google-plan"),
        )
        .unwrap();
    assert_eq!(window_usage.len(), 1, "配额窗口折算必须排除 google-plan 行: {window_usage:?}");
    assert_eq!(window_usage[0].1.model, "claude-opus-4-6");
}

#[tokio::test]
async fn concurrent_unbind_during_3p_refresh_returns_not_submitted_error() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-h3", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();
    let tp_acc = tp_st.scheduler.account("acc-h3").unwrap();

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig.tp.refresh_gate.lock() = Some((entered.clone(), release.clone()));

    let tp_st_task = tp_st.clone();
    let refresh_task = tokio::spawn(async move { tp_st_task.force_refresh(tp_acc).await });
    entered.notified().await;

    // Unbind / remove account from 3P scheduler while refresh_auth is in flight
    tp_st.scheduler.sync_accounts(vec![]);
    release.notify_one();

    let err = refresh_task
        .await
        .unwrap()
        .expect_err("刷新期间账号被解绑移除时绝不能回落返回旧 refreshed 凭据");
    assert_eq!(err.kind, UpstreamErrorKind::Other);
    assert_eq!(err.delivery, RequestDelivery::NotSubmitted);
    assert!(err.message.contains("已被移除或解绑") || err.message.contains("被移除或解绑"));
}

#[tokio::test]
async fn stale_credential_gen_token_invalid_does_not_disable_renewed_account() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-h4", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();

    // Acquire lease -> snapshot old credential_gen
    let lease = tp_st
        .scheduler
        .acquire(None)
        .await
        .expect("should lease acc-h4");
    let old_cred_gen = lease.credential_gen;
    let old_suspend_gen = lease.suspend_gen;
    drop(lease);

    // Simulate admin renewing 3P RT via DB sync -> credentials_changed bumps credential_gen
    let mut renewed = (*tp_st.scheduler.account("acc-h4").unwrap()).clone();
    renewed
        .extra
        .insert("refresh_token".into(), serde_json::json!("1//gp-renewed"));
    let sync_out = tp_st.scheduler.sync_accounts(vec![Arc::new(renewed)]);
    assert_eq!(sync_out.credentials_changed, vec!["acc-h4".to_string()]);
    let new_cred_gen = tp_st.scheduler.credential_gen("acc-h4").unwrap();
    assert_ne!(new_cred_gen, old_cred_gen);

    // Stale TokenInvalid from old RT MUST be ignored
    let stale_err = UpstreamError::new(UpstreamErrorKind::TokenInvalid, "invalid_grant old rt");
    tp_st.scheduler.report_upstream_failure_for_cred_gen(
        "acc-h4",
        &stale_err,
        old_suspend_gen,
        old_cred_gen,
    );
    let snap = tp_st
        .scheduler
        .status_snapshot()
        .into_iter()
        .find(|s| s.account_id == "acc-h4")
        .unwrap();
    assert!(!snap.disabled, "旧凭据世代的 TokenInvalid 不得禁用刚续签的新凭据");

    // Current credential_gen TokenInvalid STILL disables as expected
    tp_st.scheduler.report_upstream_failure_for_cred_gen(
        "acc-h4",
        &stale_err,
        old_suspend_gen,
        new_cred_gen,
    );
    let snap2 = tp_st
        .scheduler
        .status_snapshot()
        .into_iter()
        .find(|s| s.account_id == "acc-h4")
        .unwrap();
    assert!(snap2.disabled);
    assert_eq!(snap2.reason, "invalid_refresh_token");

    // reset_account also advances credential_gen
    assert!(tp_st.scheduler.reset_account("acc-h4"));
    assert_ne!(tp_st.scheduler.credential_gen("acc-h4").unwrap(), new_cred_gen);
}

#[test]
fn has_fresh_token_parses_legacy_unix_integer_expires_at() {
    let provider = DualMockProvider::new("google-plan");
    let mut acc = Account {
        account_id: "gp-m1".into(),
        provider: "google-plan".into(),
        max_concurrency: 2,
        disabled: false,
        created_at: 0,
        extra: BTreeMap::new(),
    };
    acc.extra
        .insert("access_token".into(), serde_json::json!("ya29.test"));

    // Expired legacy Unix integer -> MUST return false (not fall into None => true)
    acc.extra
        .insert("expires_at".into(), serde_json::json!(1_000_000_000i64));
    assert!(!has_fresh_token(&provider, &acc));

    // Future legacy Unix integer -> returns true
    acc.extra
        .insert("expires_at".into(), serde_json::json!(now_unix() + 3600));
    assert!(has_fresh_token(&provider, &acc));

    // Numeric string also parsed
    acc.extra.insert(
        "expires_at".into(),
        serde_json::json!((now_unix() - 10).to_string()),
    );
    assert!(!has_fresh_token(&provider, &acc));
}

#[tokio::test]
async fn web_search_request_bypasses_3p_and_stays_on_agy_lane() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-ws", &extra)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );

    let ws_body = serde_json::json!({
        "model": "gemini-4-neon",
        "messages": [{"role": "user", "content": "search rust news"}],
        "tools": [{"type": "web_search_20250305", "name": "web_search"}],
        "stream": false
    });
    assert!(
        !is_third_party_eligible(&rig.st, Wire::Anthropic, "gemini-4-neon", &ws_body, None),
        "含服务端 web_search 工具的请求不得进入 3P 通道"
    );

    let resp = handle_chat(rig.st.clone(), HeaderMap::new(), ws_body, Wire::Anthropic).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("agy:acc-ws"), "web_search 请求必须留在 AGY 通道: {text}");
    assert!(rig.tp.take_calls().is_empty(), "3P 不得收到含 web_search 的请求");
    assert_eq!(rig.agy.take_calls().len(), 1);
}

#[tokio::test]
async fn oauth_exchange_error_exposes_not_submitted_delivery_flag() {
    let rig = build_dual_rig(vec![], enabled_tp_policy(), Default::default());

    // 1) Pre-submit guard block -> not_submitted == true
    *rig.tp.oauth_error.lock() = Some(
        UpstreamError::new(
            UpstreamErrorKind::GuardBlocked,
            "guard_blocked: scope=google_plan code=pre_submit",
        )
        .with_delivery(RequestDelivery::NotSubmitted),
    );
    let resp1 = oauth_exchange(
        State(rig.st.clone()),
        Json(OAuthExchangeBody {
            proxy: None,
            code: "c1".into(),
            verifier: "v1".into(),
            state: "{}".into(),
        }),
    )
    .await;
    assert_eq!(resp1.status(), StatusCode::SERVICE_UNAVAILABLE);
    let j1: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp1.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(j1["error"]["not_submitted"], true);

    // 2) Post-submit guard block (code already consumed) -> not_submitted == false
    *rig.tp.oauth_error.lock() = Some(
        UpstreamError::new(
            UpstreamErrorKind::GuardBlocked,
            "guard_blocked: scope=google_plan code=post_submit",
        )
        .with_delivery(RequestDelivery::Submitted),
    );
    let resp2 = oauth_exchange(
        State(rig.st.clone()),
        Json(OAuthExchangeBody {
            proxy: None,
            code: "c2".into(),
            verifier: "v2".into(),
            state: "{}".into(),
        }),
    )
    .await;
    assert_eq!(resp2.status(), StatusCode::SERVICE_UNAVAILABLE);
    let j2: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp2.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(j2["error"]["not_submitted"], false);
}

#[tokio::test]
async fn health_exposes_effective_routable_and_blocked_reason_and_settings_sync_exposes_control() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-m10", &extra)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );

    // settings-sync exposes provider, capabilities, and google_plan_control == true
    let ss_resp = settings_sync(State(rig.st.clone())).await.into_response();
    let ss: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(ss_resp.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ss["provider"], "agy");
    assert_eq!(ss["google_plan_control"], true);
    assert!(
        ss["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "google_plan_embedded"),
        "settings-sync 必须宣告 google_plan_embedded"
    );

    let read_gp = |st: Arc<WorkerState>| async move {
        let resp = health(State(st)).await.into_response();
        let j: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        j["accounts_status"][0]["google_plan"].clone()
    };

    // 1) Healthy -> effective_routable == true, blocked_reason == null
    let gp_ok = read_gp(rig.st.clone()).await;
    assert_eq!(gp_ok["effective_routable"], true);
    assert!(gp_ok["blocked_reason"].is_null());

    // 2) Protocol guard tripped -> effective_routable == false, blocked_reason == "protocol_guard"
    rig.tp.guard_tripped.store(true, Ordering::SeqCst);
    let gp_guard = read_gp(rig.st.clone()).await;
    assert_eq!(gp_guard["effective_routable"], false);
    assert_eq!(gp_guard["blocked_reason"], "protocol_guard");

    // 3) Pool breaker tripped outranks protocol_guard -> "pool_breaker"
    let tp_st = rig.st.third_party_state().unwrap();
    tp_st
        .breaker
        .as_ref()
        .unwrap()
        .note_issue("acc-m10", AccountIssue::Suspended, None);
    let gp_breaker = read_gp(rig.st.clone()).await;
    assert_eq!(gp_breaker["effective_routable"], false);
    assert_eq!(gp_breaker["blocked_reason"], "pool_breaker");

    // 4) Global disabled outranks both -> "global_disabled"
    rig.st.third_party_policy.write().enabled = false;
    let gp_disabled = read_gp(rig.st.clone()).await;
    assert_eq!(gp_disabled["effective_routable"], false);
    assert_eq!(gp_disabled["blocked_reason"], "global_disabled");
}

#[tokio::test]
async fn models_local_gates_3p_availability_on_breaker_and_protocol_guard() {
    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-l01", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    rig.tp
        .models
        .lock()
        .push(gw_core::model::ModelInfo::new("gemini-4-neon"));

    let read_neon_available = |st: Arc<WorkerState>| async move {
        let resp = control::models_local(State(st), axum::extract::Path("acc-l01".into())).await;
        let j: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        j["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "gemini-4-neon")
            .unwrap()["available"]
            .as_bool()
            .unwrap()
    };

    assert!(read_neon_available(rig.st.clone()).await);

    // 协议守卫锁存 -> available 必须为 false
    rig.tp.guard_tripped.store(true, Ordering::SeqCst);
    assert!(!read_neon_available(rig.st.clone()).await);
    rig.tp.guard_tripped.store(false, Ordering::SeqCst);
    assert!(read_neon_available(rig.st.clone()).await);

    // 3P 熔断器触发 -> available 必须为 false
    rig.st
        .third_party_state()
        .unwrap()
        .breaker
        .as_ref()
        .unwrap()
        .note_issue("acc-l01", AccountIssue::Suspended, None);
    assert!(!read_neon_available(rig.st.clone()).await);
}

#[tokio::test]
async fn concurrent_credential_rotation_during_3p_refresh_aborts_stale_lease_without_empty_at_call() {
    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-rot", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );

    // 首轮 3P chat 返回 401 TokenInvalid，触发同号刷新；在 refresh_auth 期间阻塞并并发轮换 DB 凭据（清空 AT）。
    rig.tp.push_error(
        "acc-rot",
        UpstreamError::new(UpstreamErrorKind::TokenInvalid, "401 expired")
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig.tp.refresh_gate.lock() = Some((entered.clone(), release.clone()));

    let st_req = rig.st.clone();
    let req_task = tokio::spawn(async move { send_chat(&st_req, "gemini-4-neon", Wire::Anthropic).await });

    // 等 refresh_auth 进入闸门
    entered.notified().await;
    // 清掉 gate，避免后续新租约重新刷新时再阻塞
    *rig.tp.refresh_gate.lock() = None;

    // 模拟管理员在刷新期间并发导入轮换了 3P RT/DPoP 并清空了 google_plan_access_token
    let mut incoming = serde_json::Map::new();
    incoming.insert("google_plan_refresh_token".into(), serde_json::json!("1//gp-rt-rotated"));
    incoming.insert("google_plan_dpop_key".into(), serde_json::json!("dpop-rotated"));
    incoming.insert("google_plan_sub".into(), serde_json::json!("sub-rot"));
    let merge_res = rig
        .store
        .merge_google_plan_import_if_rev("acc-rot", "AGY", None, &incoming, None, false, false)
        .unwrap();
    assert_eq!(
        merge_res,
        gw_store::GooglePlanImportMergeOutcome::Merged {
            credentials_rotated: true
        }
    );

    // 放行旧刷新：应检测 DB 凭据冲突、清 rejection_refresh_at、中止旧租约重试（绝不拿空 AT 调 chat），
    // 且不禁用新凭据；紧接着的下一次请求应使用轮换后的新 RT 刷新并成功。
    release.notify_one();
    let (status1, _) = req_task.await.unwrap();
    assert_eq!(status1, StatusCode::BAD_GATEWAY, "单号池轮换竞态应中止旧租约重试");
    let observed1 = rig.tp.observed_access_tokens.lock().clone();
    assert_eq!(observed1.len(), 1, "中止旧租约后绝不能拿空 AT 再调用 guarded_chat: {observed1:?}");
    assert!(
        observed1.iter().all(|tok| tok.as_deref().is_some_and(|s| !s.is_empty())),
        "绝不能用空 access_token 调用 guarded_chat: {observed1:?}"
    );
    let tp_st = rig.st.third_party_state().unwrap();
    assert!(
        !tp_st.scheduler.is_disabled("acc-rot"),
        "凭据轮换竞态绝不能把新凭据误杀成 InvalidRefreshToken"
    );
    assert!(
        tp_st.rejection_refresh_at.lock().get("acc-rot").is_none(),
        "凭据冲突后必须清除 rejection_refresh_at 冷却"
    );

    // 紧接着发起第二次请求：使用已同步到内存的新 RT 刷新出新 AT 并成功
    let (status2, body2) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status2, StatusCode::OK, "轮换后下一次请求应成功: {body2}");
    let observed2 = rig.tp.observed_access_tokens.lock().clone();
    assert_eq!(observed2.len(), 2);
    assert!(
        observed2.iter().all(|tok| tok.as_deref().is_some_and(|s| !s.is_empty())),
        "第二次请求应持有新刷新出的非空 access_token: {observed2:?}"
    );
}

#[tokio::test]
async fn concurrent_unbind_during_3p_refresh_removes_stale_scheduler_entry() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    // 删掉预设 AT，让 ensure_credentialed 立刻触发 refresh_auth
    extra.retain(|(k, _)| *k != "google_plan_access_token" && *k != "google_plan_expires_at");
    let rig = build_dual_rig(
        vec![make_agy_account("acc-unbind-race", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig.tp.refresh_gate.lock() = Some((entered.clone(), release.clone()));

    let tp_st = rig.st.third_party_state().unwrap();
    let acc = tp_st.scheduler.account("acc-unbind-race").unwrap();
    let refresh_task = tokio::spawn({
        let tp_st = tp_st.clone();
        async move { tp_st.ensure_credentialed_with_gen(acc, 0).await }
    });

    entered.notified().await;
    *rig.tp.refresh_gate.lock() = None;

    // 并发在 DB 中解绑 3P（清空 google_plan_refresh_token / google_plan_dpop_key）
    assert!(rig.store.unbind_google_plan("acc-unbind-race").unwrap());
    release.notify_one();

    let err = refresh_task.await.unwrap().unwrap_err();
    assert_eq!(err.kind, UpstreamErrorKind::Other);
    assert_eq!(err.delivery, RequestDelivery::NotSubmitted);
    assert!(
        tp_st.scheduler.account("acc-unbind-race").is_none(),
        "并发解绑后 persist_pending_extra_with_prefix 必须立刻从 3P 调度池移除陈旧条目"
    );
}

#[tokio::test]
async fn dual_lane_filters_tripped_protocol_guard_without_entering_third_party() {
    // Case 1: 3P 守卫锁存 + AGY 可用 -> 跳过 3P，零调用直接走 AGY
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-guard-1", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    rig.tp.guard_tripped.store(true, Ordering::SeqCst);
    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK, "应直接回落 AGY: {body}");
    assert!(rig.tp.take_calls().is_empty(), "3P 守卫已锁存时绝不得进入 3P chat");
    assert_eq!(rig.tp.refresh_calls.load(Ordering::SeqCst), 0);
    assert_eq!(rig.agy.take_calls().len(), 1);

    // Case 2: 3P 守卫锁存 + AGY 通道禁用 -> 直接返回 503，不碰 3P
    let mut pure_3p = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut pure_3p);
    let rig2 = build_dual_rig(
        vec![make_agy_account("acc-guard-2", &pure_3p)],
        enabled_tp_policy(),
        Default::default(),
    );
    rig2.tp.guard_tripped.store(true, Ordering::SeqCst);
    let (status2, _) = send_chat(&rig2.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status2, StatusCode::SERVICE_UNAVAILABLE);
    assert!(rig2.tp.take_calls().is_empty());
    assert_eq!(rig2.tp.refresh_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn oauth_exchange_guard_blocked_triggers_lane_guard_notification() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-og", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    *rig.tp.oauth_error.lock() = Some(
        UpstreamError::new(
            UpstreamErrorKind::GuardBlocked,
            "guard_blocked: scope=lane code=oauth_client_drift field=client_id",
        )
        .with_status(503)
        .with_delivery(RequestDelivery::NotSubmitted),
    );
    let resp = control::oauth_exchange(
        State(rig.st.clone()),
        Json(control::OAuthExchangeBody {
            proxy: None,
            code: "c".into(),
            verifier: "v".into(),
            state: "s".into(),
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    // 同一 code/field 再由账号触发时应被 google-plan 通道级去重拦截（should_notify == false）
    let tp_st = rig.st.third_party_state().unwrap();
    let ev = tp_st.scheduler.mark_guard_blocked(
        "acc-og",
        "guard_blocked: scope=lane code=oauth_client_drift field=client_id",
    );
    assert!(
        !ev.should_notify,
        "oauth_exchange 触发的守卫通知应与 google-plan 通道共享去重冷却"
    );
}

#[tokio::test]
async fn dual_lane_breaker_blocked_total_only_increments_on_503_and_final_acquire_logs_prior_err() {
    use gw_core::store::RequestLogFilter;

    // 1) 3P 熔断但 AGY 正常回落成功 -> blocked_total 必须保持 0
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-bt", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_breaker = rig.st.third_party_state().unwrap().breaker.clone().unwrap();
    tp_breaker.note_issue("acc-bt", AccountIssue::Suspended, None);
    let before = tp_breaker.snapshot()["blocked_total"].as_u64().unwrap();
    let (s_ok, _) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s_ok, StatusCode::OK);
    assert_eq!(
        tp_breaker.snapshot()["blocked_total"].as_u64().unwrap(),
        before,
        "3P 熔断但成功回落 AGY 时不得误增 blocked_total"
    );

    // 无 AGY 兜底（纯 3P 账号）且 3P 熔断返回 503 -> 3P 熔断器 blocked_total 递增 1
    let mut pure_3p = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut pure_3p);
    let rig_pure = build_dual_rig(
        vec![make_agy_account("acc-bt-pure", &pure_3p)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_breaker_pure = rig_pure.st.third_party_state().unwrap().breaker.clone().unwrap();
    tp_breaker_pure.note_issue("acc-bt-pure", AccountIssue::Suspended, None);
    let before_pure = tp_breaker_pure.snapshot()["blocked_total"].as_u64().unwrap();
    let (s_503, _) = send_chat(&rig_pure.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s_503, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        tp_breaker_pure.snapshot()["blocked_total"].as_u64().unwrap(),
        before_pure + 1,
        "最终返回 503 熔断拒绝时应递增 blocked_total"
    );

    // 2) 首 pass 上游失败，终 pass acquire_with_hints 失败 -> 必须把首 pass 的 last_upstream_err 写入 request_logs
    let mut extra2 = vec![];
    bind_3p(&mut extra2);
    let rig2 = build_dual_rig(
        vec![make_agy_account("acc-log", &extra2)],
        enabled_tp_policy(),
        Default::default(),
    );
    // 3P 报错回落；AGY 处于运行时冷却，终 pass acquire 失败
    rig2.tp.push_error(
        "acc-log",
        UpstreamError::new(UpstreamErrorKind::ServerError, "tp 502 boom")
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    rig2.st
        .scheduler
        .report_failure("acc-log", UpstreamErrorKind::RateLimited);
    let (s_fail, _) = send_chat(&rig2.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s_fail, StatusCode::BAD_GATEWAY);
    // 等待异步 request_log 落库
    assert!(rig2.st.pending_writes.wait_idle(std::time::Duration::from_secs(2)).await);
    let logs = rig2
        .store
        .list_request_logs(
            &RequestLogFilter {
                lane: Some("google-plan".into()),
                ..Default::default()
            },
            10,
        )
        .unwrap();
    assert_eq!(logs.len(), 1, "终 pass 选号失败时应把前序上游错误写入 request_logs");
    assert_eq!(logs[0].error_kind.as_deref(), Some("ServerError"));
}

#[tokio::test]
async fn models_and_quota_account_reject_agy_disabled_and_recheck_after_sem() {
    let mut disabled_extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut disabled_extra);
    let rig = build_dual_rig(
        vec![
            make_agy_account("acc-active", &[]),
            make_agy_account("acc-3p-only", &disabled_extra),
        ],
        enabled_tp_policy(),
        Default::default(),
    );

    // 1) models_account 预检直接拒绝 agy_disabled
    let m_pre = control::models_account(
        State(rig.st.clone()),
        axum::extract::Path("acc-3p-only".into()),
    )
    .await;
    assert_eq!(m_pre.status(), StatusCode::BAD_REQUEST);

    // 2) 拿满 quota_sem，等锁期间在 DB 中禁用 acc-active 的 AGY 通道 -> 拿锁后复查必须 400 拦截
    let avail = rig.st.quota_sem.available_permits() as u32;
    let permits = rig
        .st
        .quota_sem
        .clone()
        .acquire_many_owned(avail)
        .await
        .unwrap();
    let st_q = rig.st.clone();
    let q_task = tokio::spawn(async move {
        control::quota_account(State(st_q), axum::extract::Path("acc-active".into())).await
    });
    let st_m = rig.st.clone();
    let m_task = tokio::spawn(async move {
        control::models_account(State(st_m), axum::extract::Path("acc-active".into())).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    rig.store
        .merge_account_extra("acc-active", r#"{"agy_disabled":true}"#)
        .unwrap();
    drop(permits);
    assert_eq!(q_task.await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(m_task.await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert!(rig.agy.quota_calls.lock().is_empty());
}

#[tokio::test]
async fn flush_dirty_extras_and_sync_clears_runtime_disables_and_quota_cache_on_db_rotation() {
    let mut extra_qw = vec![];
    bind_3p(&mut extra_qw);
    let mut extra_irt = vec![];
    bind_3p(&mut extra_irt);

    let rig = build_dual_rig(
        vec![
            make_agy_account("acc-dirty-qw", &extra_qw),
            make_agy_account("acc-dirty-irt", &extra_irt),
        ],
        enabled_tp_policy(),
        Default::default(),
    );

    // 给 3P 调度器挂上真实 quota-window SQLite KV 持久化，复现精确竞态：
    // 1) 账号有运行时 QuotaWindow / InvalidRefreshToken、model_unavailable、guard_blocked、quota_cache、rejection_refresh_at
    // 2) 账号有脏 pending_extra（模拟早前刷新未落库）
    // 3) 管理员在 SQLite 中轮换了 3P 根身份凭据
    // 4) flush_dirty_extras_with_prefix + sync_accounts_since 必须彻底清掉所有运行时禁用、持久化记录与缓存
    let tp_st = rig.st.third_party_state().unwrap();
    let tp_accounts = tp_st.scheduler.accounts_snapshot();
    let qw_path = std::env::temp_dir().join(format!(
        "gw-dual-lane-qw-{}-{}.json",
        std::process::id(),
        now_unix()
    ));
    let _ = std::fs::remove_file(&qw_path);
    let tp_sched_with_file = AccountScheduler::new(tp_accounts, &Default::default())
        .with_quota_window_state(qw_path.clone());

    let err_qw = UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "qw")
        .with_quota_resets_at(now_unix() + 86_400);
    tp_sched_with_file.report_upstream_failure("acc-dirty-qw", &err_qw, 0);
    tp_sched_with_file.mark_model_unavailable("acc-dirty-qw", "gemini-4-neon");
    tp_sched_with_file.mark_guard_blocked(
        "acc-dirty-qw",
        "guard_blocked: scope=lane code=test field=hdr",
    );
    tp_sched_with_file.report_failure("acc-dirty-irt", UpstreamErrorKind::TokenInvalid);
    assert!(tp_sched_with_file.is_disabled("acc-dirty-qw"));
    assert!(tp_sched_with_file.is_disabled("acc-dirty-irt"));
    // M4:运行时内落盘走 blocking 池(异步),断言文件前先同步等写完。
    tp_sched_with_file.flush_quota_window_now_for_test();
    assert!(qw_path.exists());

    for id in ["acc-dirty-qw", "acc-dirty-irt"] {
        let base = tp_sched_with_file.account(id).unwrap();
        assert!(!tp_sched_with_file.queue_extra_for_credentials(
            &base,
            BTreeMap::from([("access_token".into(), serde_json::json!("gp-at-dirty"))]),
        ));
        assert!(tp_sched_with_file.is_extra_dirty(id));
    }

    // 管理员在 SQLite 中轮换两号的 3P 根身份凭据
    for id in ["acc-dirty-qw", "acc-dirty-irt"] {
        let mut incoming = serde_json::Map::new();
        incoming.insert(
            "google_plan_refresh_token".into(),
            serde_json::json!(format!("1//gp-rt-rotated-{id}")),
        );
        incoming.insert(
            "google_plan_dpop_key".into(),
            serde_json::json!(format!("dpop-rotated-{id}")),
        );
        let res = rig
            .store
            .merge_google_plan_import_if_rev(id, "AGY", None, &incoming, None, false, false)
            .unwrap();
        assert_eq!(
            res,
            gw_store::GooglePlanImportMergeOutcome::Merged {
                credentials_rotated: true
            }
        );
    }

    // 精确复现 sync_accounts_from_db 顺序：先 flush_dirty_extras_with_prefix，再 sync_accounts_since
    let tp_locks: RefreshLocks = parking_lot::Mutex::new(HashMap::new());
    let conflicts = flush_dirty_extras_with_prefix(
        &tp_sched_with_file,
        &rig.store,
        &tp_locks,
        "test flush",
        Some(GOOGLE_PLAN_EXTRA_PREFIX),
    )
    .await;
    assert_eq!(conflicts.len(), 2, "两号均应检测到凭据 CAS 冲突: {conflicts:?}");

    let revisions = tp_sched_with_file.extra_revisions();
    let db_parents: Vec<Arc<Account>> = rig
        .store
        .load_owned_accounts("AGY")
        .unwrap()
        .into_iter()
        .map(Arc::new)
        .collect();
    let projected = project_valid_google_plan_accounts(&db_parents, tp_st.provider.as_ref());
    tp_sched_with_file.sync_accounts_since(projected, &revisions);

    assert!(!tp_sched_with_file.is_disabled("acc-dirty-qw"), "QuotaWindow 必须被清除");
    assert!(!tp_sched_with_file.is_disabled("acc-dirty-irt"), "InvalidRefreshToken 必须被清除");
    assert!(!tp_sched_with_file.is_model_unavailable("acc-dirty-qw", "gemini-4-neon"));
    assert!(
        tp_sched_with_file
            .status_snapshot()
            .iter()
            .find(|s| s.account_id == "acc-dirty-qw")
            .unwrap()
            .guard_blocked
            .is_none()
    );
    tp_sched_with_file.flush_quota_window_now_for_test();
    let persisted: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&qw_path).unwrap()).unwrap();
    let _ = std::fs::remove_file(&qw_path);
    assert!(
        persisted.get("acc-dirty-qw").is_none(),
        "持久化配额窗口记录必须被清除"
    );

    // 同步验证 sync_accounts_from_db 与 do_refresh_and_persist_with_gen 在 CAS 冲突时同步清 quota_cache
    for id in ["acc-dirty-qw", "acc-dirty-irt"] {
        tp_st
            .quota_cache
            .lock()
            .insert(id.into(), (None, std::time::Instant::now()));
        tp_st
            .rejection_refresh_at
            .lock()
            .insert(id.into(), std::time::Instant::now());
        let base = tp_st.scheduler.account(id).unwrap();
        tp_st.scheduler.queue_extra_for_credentials(
            &base,
            BTreeMap::from([("access_token".into(), serde_json::json!("gp-at-stale"))]),
        );
    }
    rig.st.sync_accounts_from_db().await;
    for id in ["acc-dirty-qw", "acc-dirty-irt"] {
        assert!(
            tp_st.quota_cache.lock().get(id).is_none(),
            "flush CAS 冲突后必须同步清理 quota_cache: {id}"
        );
        assert!(
            tp_st.rejection_refresh_at.lock().get(id).is_none(),
            "flush CAS 冲突后必须同步清理 rejection_refresh_at: {id}"
        );
    }

    // 验证 do_refresh_and_persist_with_gen 的 CAS 冲突也清 quota_cache
    let id = "acc-dirty-qw";
    tp_st
        .quota_cache
        .lock()
        .insert(id.into(), (None, std::time::Instant::now()));
    tp_st
        .rejection_refresh_at
        .lock()
        .insert(id.into(), std::time::Instant::now());
    let cur_rev: Option<String> = serde_json::from_str::<serde_json::Value>(
        &rig.store.get_account(id).unwrap().unwrap().extra,
    )
    .ok()
    .and_then(|v| v.get("google_plan_rev").and_then(|r| r.as_str()).map(str::to_string));
    let mut incoming2 = serde_json::Map::new();
    incoming2.insert("google_plan_refresh_token".into(), serde_json::json!("1//gp-rt-rot-2"));
    incoming2.insert("google_plan_dpop_key".into(), serde_json::json!("dpop-rot-2"));
    assert_eq!(
        rig.store
            .merge_google_plan_import_if_rev(id, "AGY", cur_rev.as_deref(), &incoming2, None, false, false)
            .unwrap(),
        gw_store::GooglePlanImportMergeOutcome::Merged {
            credentials_rotated: true
        }
    );
    let acc_old = tp_st.scheduler.account(id).unwrap();
    let err = tp_st.force_refresh_with_gen(acc_old).await.unwrap_err();
    assert!(err.collateral_failure);
    assert!(
        tp_st.quota_cache.lock().get(id).is_none(),
        "do_refresh_and_persist_with_gen CAS 冲突必须清理 quota_cache"
    );
    assert!(
        tp_st.rejection_refresh_at.lock().get(id).is_none(),
        "do_refresh_and_persist_with_gen CAS 冲突必须清理 rejection_refresh_at"
    );
}

#[tokio::test]
async fn dual_lane_unrelated_tripped_breaker_never_shadows_guard_model_group_or_disabled() {
    // 1) GuardBlocked 正常返回，不被无 AGY 候选的静态通道遮蔽
    let mut pure_3p = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut pure_3p);
    let rig_guard = build_dual_rig(
        vec![make_agy_account("acc-pure-3p", &pure_3p)],
        enabled_tp_policy(),
        Default::default(),
    );
    rig_guard.tp.guard_tripped.store(true, Ordering::SeqCst);

    let (status, body) = send_chat(&rig_guard.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        !body.contains("熔断") && body.contains(UpstreamErrorKind::GuardBlocked.client_message()),
        "3P 守卫拦截不得被无静态候选的 AGY 通道遮蔽: {body}"
    );

    // 2) NoModelSupport（400）不被无关的 3P 熔断遮蔽
    rig_guard.tp.guard_tripped.store(false, Ordering::SeqCst);
    rig_guard
        .tp
        .unsupported_models
        .lock()
        .insert("gemini-4-neon".into());
    let tp_b = rig_guard.st.third_party_state().unwrap().breaker.clone().unwrap();
    tp_b.note_issue("acc-pure-3p", AccountIssue::Suspended, None);
    let (status_nm, body_nm) = send_chat(&rig_guard.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status_nm, StatusCode::BAD_REQUEST, "应返回 400 NoModelSupport: {body_nm}");
    assert!(
        body_nm.contains(scheduler::AcquireError::NoModelSupport.client_message()),
        "应返回 NoModelSupport 文案: {body_nm}"
    );
    assert_eq!(tp_b.snapshot()["blocked_total"], 0);

    // 3) GroupEmpty 不被无关的 3P 熔断遮蔽
    rig_guard
        .st
        .group_views
        .write()
        .insert("EMPTY_GRP".into(), scheduler::GroupView::new("EMPTY_GRP", HashMap::new()));
    let mut headers = HeaderMap::new();
    headers.insert(crate::GROUP_HEADER, "EMPTY_GRP".parse().unwrap());
    let body_req = serde_json::json!({
        "model": "gemini-4-neon",
        "max_tokens": 32,
        "stream": false,
        "messages": [{"role": "user", "content": "hello"}],
    });
    let resp_ge = handle_chat(rig_guard.st.clone(), headers, body_req, Wire::Anthropic).await;
    assert_eq!(resp_ge.status(), StatusCode::SERVICE_UNAVAILABLE);
    let ge_bytes = axum::body::to_bytes(resp_ge.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let ge_text = String::from_utf8_lossy(&ge_bytes);
    assert!(
        !ge_text.contains("熔断")
            && ge_text.contains(scheduler::AcquireError::GroupEmpty.client_message()),
        "空分组不得被无关熔断遮蔽: {ge_text}"
    );
    assert_eq!(tp_b.snapshot()["blocked_total"], 0);

    // 4) AllDisabled 不被无关的 3P 熔断遮蔽
    let mut dis_acc = make_agy_account("acc-dis", &pure_3p);
    dis_acc.disabled = true;
    let rig_dis = build_dual_rig(
        vec![dis_acc],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_b2 = rig_dis.st.third_party_state().unwrap().breaker.clone().unwrap();
    tp_b2.note_issue("acc-dis", AccountIssue::Suspended, None);
    let (status_ad, body_ad) = send_chat(&rig_dis.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status_ad, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        !body_ad.contains("熔断")
            && body_ad.contains(scheduler::AcquireError::AllDisabled.client_message()),
        "全账号停用不得被无关熔断遮蔽: {body_ad}"
    );
    assert_eq!(tp_b2.snapshot()["blocked_total"], 0);
}

#[tokio::test]
async fn dual_lane_run_lane_pass_with_breaker_uses_run_peek_without_double_counting() {
    // 双通道 run_lane_pass_with_breaker 使用 run_peek：3P 已熔断时直接进入该 pass，
    // 若可回落 AGY 成功则 blocked_total 保持 0；若无兜底返回 503 则 blocked_total 精确 +1（绝不双计）。
    let mut extra_rp = vec![];
    bind_3p(&mut extra_rp);
    let rig_rp = build_dual_rig(
        vec![make_agy_account("acc-rp", &extra_rp)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig_rp.st.third_party_state().unwrap();
    let tp_b = tp_st.breaker.as_ref().unwrap();
    tp_b.note_issue("acc-rp", AccountIssue::Suspended, None);
    let now = std::time::Instant::now();
    let mut req_slot = Some(ChatRequest::from_anthropic_body(serde_json::json!({
        "model": "gemini-4-neon",
        "stream": false,
        "messages": [{"role": "user", "content": "hi"}],
    })));
    // 有兜底通道（has_fallback = true）-> Fallthrough 且 blocked_total 保持 0
    let out_fb = chat::run_lane_pass_with_breaker(
        &tp_st,
        &mut req_slot,
        Wire::Anthropic,
        None,
        None,
        "k",
        now,
        None,
        chat::PriorityFilter::Matches(GlobalThirdPartyPriority::ThirdPartyFirst),
        GlobalThirdPartyPriority::ThirdPartyFirst,
        true,
        false,
        now,
        now + std::time::Duration::from_secs(10),
    )
    .await;
    assert!(matches!(out_fb, chat::LaneOutcome::Fallthrough { last_breaker_msg: Some(_), .. }));
    assert_eq!(
        tp_b.snapshot()["blocked_total"],
        0,
        "run_peek 可回落时不递增 blocked_total"
    );

    // 无兜底通道（has_fallback = false）-> 返回 503 且 blocked_total 精确 +1（绝不因 run + note_blocked 双计为 2）
    let out_no_fb = chat::run_lane_pass_with_breaker(
        &tp_st,
        &mut req_slot,
        Wire::Anthropic,
        None,
        None,
        "k",
        now,
        None,
        chat::PriorityFilter::Matches(GlobalThirdPartyPriority::ThirdPartyFirst),
        GlobalThirdPartyPriority::ThirdPartyFirst,
        false,
        false,
        now,
        now + std::time::Duration::from_secs(10),
    )
    .await;
    match out_no_fb {
        chat::LaneOutcome::Responded(resp) => assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE),
        _ => panic!("无兜底时应返回 503"),
    }
    assert_eq!(
        tp_b.snapshot()["blocked_total"],
        1,
        "run_peek 最终 503 拒绝时 blocked_total 必须精确递增 1（不能双计）"
    );
}

#[tokio::test]
async fn single_lane_initial_refresh_guard_blocked_records_skips_and_short_circuits_google_plan() {
    // 1) 独立 google-plan 单通道：2 个无 AT 账号，首个 refresh_auth 返回 GuardBlocked
    //    -> 必须记录 guard_blocked 并因 lane_wide_guard 立即短路（只刷 1 次，不打第 2 个号）
    let gp_provider = Arc::new(DualMockProvider::new("google-plan"));
    gp_provider.push_refresh_error(
        "gp-1",
        UpstreamError::new(
            UpstreamErrorKind::GuardBlocked,
            "guard_blocked: scope=lane code=refresh_dpop_drift field=token",
        )
        .with_status(503)
        .with_delivery(RequestDelivery::NotSubmitted),
    );
    gp_provider.push_refresh_error(
        "gp-2",
        UpstreamError::new(
            UpstreamErrorKind::GuardBlocked,
            "guard_blocked: scope=lane code=refresh_dpop_drift field=token",
        )
        .with_status(503)
        .with_delivery(RequestDelivery::NotSubmitted),
    );
    let make_gp = |id: &str| {
        Arc::new(Account {
            account_id: id.into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([
                ("refresh_token".into(), serde_json::json!("1//gp-rt")),
                ("dpop_key".into(), serde_json::json!("dpop-k")),
            ]),
        })
    };
    let gp_st = Arc::new(WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "test".into(),
        group: "GP".into(),
        provider: gp_provider.clone(),
        third_party: ThirdPartySlot::none(),
        extra_write_prefix: None,
        third_party_policy: Arc::new(parking_lot::RwLock::new(enabled_tp_policy())),
        control_routes_enabled: false,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        scheduler: AccountScheduler::new(
            vec![make_gp("gp-1"), make_gp("gp-2")],
            &Default::default(),
        ),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink: None,
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: None,
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        _client: reqwest::Client::new(),
    });
    let (s_gp, _) = send_chat(&gp_st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s_gp, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        gp_provider.refresh_calls.load(Ordering::SeqCst),
        1,
        "google-plan 单通道初始刷新 GuardBlocked 必须立即短路，不得继续探测第 2 个号"
    );
    assert!(
        gp_st
            .scheduler
            .status_snapshot()
            .iter()
            .any(|s| s.guard_blocked.is_some()),
        "必须调用 record_guard_blocked 写入运行态快照"
    );

    // 2) 非 google-plan 单通道（如 agy）：a-1 初始刷新 GuardBlocked -> 记录 guard_blocked、加入 guard_skipped 并换号到 a-2 成功
    let agy_provider = Arc::new(DualMockProvider::new("agy"));
    agy_provider.push_refresh_error(
        "agy-1",
        UpstreamError::new(
            UpstreamErrorKind::GuardBlocked,
            "guard_blocked: scope=account code=wire_guard field=auth",
        )
        .with_status(503)
        .with_delivery(RequestDelivery::NotSubmitted),
    );
    let make_agy_no_at = |id: &str, prio: i64| {
        Arc::new(Account {
            account_id: id.into(),
            provider: "agy".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([
                ("refresh_token".into(), serde_json::json!("1//agy-rt")),
                ("priority".into(), serde_json::json!(prio)),
            ]),
        })
    };
    let agy_st = Arc::new(WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "test".into(),
        group: "AGY".into(),
        provider: agy_provider.clone(),
        third_party: ThirdPartySlot::none(),
        extra_write_prefix: None,
        third_party_policy: Arc::new(parking_lot::RwLock::new(enabled_tp_policy())),
        control_routes_enabled: false,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        scheduler: AccountScheduler::new(
            vec![make_agy_no_at("agy-1", 0), make_agy_no_at("agy-2", 10)],
            &Default::default(),
        ),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink: None,
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: None,
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        _client: reqwest::Client::new(),
    });
    let (s_agy, body_agy) = send_chat(&agy_st, "claude-opus-4-6", Wire::Anthropic).await;
    assert_eq!(s_agy, StatusCode::OK, "应跳过 guard_skipped 的 agy-1 并换号到 agy-2 成功: {body_agy}");
    assert!(body_agy.contains("agy:agy-2"), "body={body_agy}");
    assert_eq!(agy_provider.refresh_calls.load(Ordering::SeqCst), 2);
    assert!(
        agy_st
            .scheduler
            .status_snapshot()
            .iter()
            .find(|s| s.account_id == "agy-1")
            .unwrap()
            .guard_blocked
            .is_some(),
        "agy-1 应记录 guard_blocked"
    );
}

#[tokio::test]
async fn concurrent_delete_during_refresh_removes_entry_and_aborts_stale_lease() {
    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    // 删掉预设 AT，让 chat 路径在 ensure_credentialed_with_gen 中触发 refresh_auth
    extra.retain(|(k, _)| *k != "google_plan_access_token" && *k != "google_plan_expires_at");
    let rig = build_dual_rig(
        vec![make_agy_account("acc-del-race", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );

    let tp_st = rig.st.third_party_state().unwrap();
    tp_st
        .quota_cache
        .lock()
        .insert("acc-del-race".into(), (None, std::time::Instant::now()));
    tp_st
        .rejection_refresh_at
        .lock()
        .insert("acc-del-race".into(), std::time::Instant::now());

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig.tp.refresh_gate.lock() = Some((entered.clone(), release.clone()));

    let st_req = rig.st.clone();
    let chat_task =
        tokio::spawn(async move { send_chat(&st_req, "gemini-4-neon", Wire::Anthropic).await });

    entered.notified().await;
    *rig.tp.refresh_gate.lock() = None;

    // 并发从 SQLite 彻底删除该账号
    rig.store.delete_account("acc-del-race").unwrap();
    release.notify_one();

    let (status, _) = chat_task.await.unwrap();
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(
        rig.tp.take_calls().is_empty(),
        "账号并发删除后必须中止旧租约，绝不得向已删除账号发 chat 请求"
    );
    assert!(
        tp_st.scheduler.account("acc-del-race").is_none(),
        "Ok(None) 后必须立即从 scheduler 移除已删除账号"
    );
    assert!(tp_st.quota_cache.lock().get("acc-del-race").is_none());
    assert!(tp_st.rejection_refresh_at.lock().get("acc-del-race").is_none());
}

#[tokio::test]
async fn h1_late_401_after_root_rotation_clears_at_aborts_without_empty_at_chat_or_disabling_new_cred() {
    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-h1", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();

    // Request A 持旧 AT 进入在途 chat，稍后收到迟到的 401 TokenInvalid
    rig.tp.push_error(
        "acc-h1",
        UpstreamError::new(UpstreamErrorKind::TokenInvalid, "late 401 on old AT")
            .with_status(401)
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig.tp.chat_gate.lock() = Some((entered.clone(), release.clone()));

    let st_a = rig.st.clone();
    let task_a = tokio::spawn(async move { send_chat(&st_a, "gemini-4-neon", Wire::Anthropic).await });

    // 等 Request A 带着旧 AT 进入 chat
    entered.notified().await;
    *rig.tp.chat_gate.lock() = None;

    // 管理员在途期间轮换 RT + DPoP（清空 google_plan_access_token / expires_at），并触发 worker sync
    let mut incoming = serde_json::Map::new();
    incoming.insert("google_plan_refresh_token".into(), serde_json::json!("1//gp-rt-rotated"));
    incoming.insert("google_plan_dpop_key".into(), serde_json::json!("dpop-rotated"));
    assert_eq!(
        rig.store
            .merge_google_plan_import_if_rev("acc-h1", "AGY", None, &incoming, None, false, false)
            .unwrap(),
        gw_store::GooglePlanImportMergeOutcome::Merged {
            credentials_rotated: true,
        }
    );
    rig.st.sync_accounts_from_db().await;
    let synced_tp = tp_st.scheduler.account("acc-h1").unwrap();
    assert_eq!(synced_tp.extra_str("refresh_token"), Some("1//gp-rt-rotated"));
    assert!(
        synced_tp.extra_str("access_token").is_none(),
        "轮换后尚未刷新的新凭据应清空旧 AT"
    );

    // 放行 Request A 的迟到 401
    release.notify_one();
    let (status_a, _) = task_a.await.unwrap();
    assert_eq!(status_a, StatusCode::BAD_GATEWAY);

    // 断言：绝未拿空 AT 调 chat、未以旧租约刷上游、未禁用刚轮换的新凭据
    assert_eq!(
        rig.tp.take_calls().len(),
        1,
        "Request A 收到迟到 401 后绝不得再拿空 AT 发起第二次 chat"
    );
    assert_eq!(
        *rig.tp.observed_access_tokens.lock(),
        vec![Some("gp-at".to_string())],
        "绝不得观察到 None 或空 access_token 传入 chat"
    );
    assert_eq!(
        rig.tp.refresh_calls.load(Ordering::SeqCst),
        0,
        "根身份已轮换时旧租约应直接中止，不走 refresh_after_rejection 刷新"
    );
    assert!(
        !tp_st.scheduler.is_disabled("acc-h1"),
        "新轮换的凭据绝不得被旧租约的迟到 401 禁用"
    );

    // 后续新请求应正常用新凭据刷新并成功
    let (status_b, body_b) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status_b, StatusCode::OK, "新凭据后续请求应成功: {body_b}");
    assert!(body_b.contains("google-plan:acc-h1"));
    assert_eq!(rig.tp.refresh_calls.load(Ordering::SeqCst), 1);

    // 同根身份但 fresh 缺 AT 时，refresh_after_rejection_with_gen 不得直接返回空 AT，必须走刷新
    let acc_before = tp_st.scheduler.account("acc-h1").unwrap();
    let row = rig.store.get_account("acc-h1").unwrap().unwrap();
    let mut db_extra: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(&row.extra).unwrap();
    db_extra.remove("google_plan_access_token");
    db_extra.remove("google_plan_expires_at");
    rig.store
        .update_account(
            "acc-h1",
            &gw_core::store::AccountPatch {
                extra: Some(serde_json::to_string(&db_extra).unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
    rig.st.sync_accounts_from_db().await;
    let (refreshed_acc, _) = tp_st
        .refresh_after_rejection_with_gen(acc_before.clone(), acc_before.extra_str("access_token"))
        .await
        .unwrap();
    assert!(
        refreshed_acc
            .extra_str("access_token")
            .map(str::trim)
            .is_some_and(|s| !s.is_empty()),
        "同根身份但 fresh 空 AT 时必须刷新出非空 AT"
    );
    assert_eq!(rig.tp.refresh_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn h2a_disabling_google_plan_enabled_during_refresh_aborts_before_chat() {
    // 场景 1：单通 3P（agy_disabled=true），refresh_auth 期间管理员关闭 google_plan_enabled
    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    extra.retain(|(k, _)| *k != "google_plan_access_token" && *k != "google_plan_expires_at");
    let rig = build_dual_rig(
        vec![make_agy_account("acc-h2a", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig.tp.refresh_gate.lock() = Some((entered.clone(), release.clone()));

    let st_req = rig.st.clone();
    let task = tokio::spawn(async move { send_chat(&st_req, "gemini-4-neon", Wire::Anthropic).await });

    entered.notified().await;
    *rig.tp.refresh_gate.lock() = None;

    // 刷新在途期间管理员关闭该号的 google_plan_enabled 并同步
    rig.store
        .merge_account_extra("acc-h2a", r#"{"google_plan_enabled":false}"#)
        .unwrap();
    rig.st.sync_accounts_from_db().await;

    release.notify_one();
    let (status, _) = task.await.unwrap();
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(
        rig.tp.take_calls().is_empty(),
        "刷新期间关闭 google_plan_enabled 后必须中止旧租约，绝不得向 3P 发 chat"
    );

    // 场景 2：双通道开启时，3P 刷新期间全局开关 third_party_policy.enabled 置为 false -> 中止 3P 并干净回落 AGY
    let mut extra2 = vec![];
    bind_3p(&mut extra2);
    extra2.retain(|(k, _)| *k != "google_plan_access_token" && *k != "google_plan_expires_at");
    let rig2 = build_dual_rig(
        vec![make_agy_account("acc-h2a-pol", &extra2)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );

    let entered2 = Arc::new(tokio::sync::Notify::new());
    let release2 = Arc::new(tokio::sync::Notify::new());
    *rig2.tp.refresh_gate.lock() = Some((entered2.clone(), release2.clone()));

    let st_req2 = rig2.st.clone();
    let task2 = tokio::spawn(async move { send_chat(&st_req2, "gemini-4-neon", Wire::Anthropic).await });

    entered2.notified().await;
    *rig2.tp.refresh_gate.lock() = None;
    rig2.st.third_party_policy.write().enabled = false;
    release2.notify_one();

    let (status2, body2) = task2.await.unwrap();
    assert_eq!(status2, StatusCode::OK, "应干净回落 AGY 成功: {body2}");
    assert!(body2.contains("agy:acc-h2a-pol"), "body={body2}");
    assert!(
        rig2.tp.take_calls().is_empty(),
        "全局 3P 开关在刷新期间关闭后绝不得向 3P 发 chat"
    );
    assert_eq!(rig2.agy.take_calls().len(), 1);
}

#[tokio::test]
async fn h2b_changing_google_plan_proxy_during_overload_backoff_aborts_stale_retry() {
    let mut extra = vec![
        ("agy_disabled", serde_json::json!(true)),
        ("google_plan_proxy", serde_json::json!("http://proxy-a:8080")),
    ];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-h2b", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();

    // 首次 chat 返回 Overloaded(NotSubmitted) 触发同号过载退避（>=250ms）
    rig.tp.push_error(
        "acc-h2b",
        UpstreamError::new(UpstreamErrorKind::Overloaded, "model overloaded")
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig.tp.chat_gate.lock() = Some((entered.clone(), release.clone()));

    let st_req = rig.st.clone();
    let task = tokio::spawn(async move { send_chat(&st_req, "gemini-4-neon", Wire::Anthropic).await });

    entered.notified().await;
    *rig.tp.chat_gate.lock() = None;
    release.notify_one();

    // 让 chat_with_overload_backoff 进入首次 >=250ms 睡眠窗口，期间管理员修改 google_plan_proxy 并 sync
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    rig.store
        .merge_account_extra("acc-h2b", r#"{"google_plan_proxy":"http://proxy-b:8080"}"#)
        .unwrap();
    rig.st.sync_accounts_from_db().await;
    assert_eq!(
        tp_st.scheduler.account("acc-h2b").unwrap().extra_str("proxy"),
        Some("http://proxy-b:8080")
    );

    let (status, _) = task.await.unwrap();
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        rig.tp.take_calls().len(),
        1,
        "过载退避期间更换 google_plan_proxy 必须推进 credential_gen 并中止旧代理重试"
    );
    assert!(
        !tp_st.scheduler.is_disabled("acc-h2b"),
        "退避中止属 collateral_failure，不得惩罚该账号"
    );
}

#[tokio::test]
async fn m7_models_local_checks_account_and_tp_scheduler_disabled_preserving_supported() {
    use axum::extract::{Path, State};
    use gw_core::model::ModelInfo;

    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-m7", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    *rig.agy.models.lock() = vec![ModelInfo::new("gemini-4-neon")];
    *rig.tp.models.lock() = vec![
        ModelInfo::new("gemini-4-neon"),
        ModelInfo::new("gemini-4-hydrogen"),
    ];
    let tp_st = rig.st.third_party_state().unwrap();

    let fetch_model = |st: Arc<WorkerState>, model_id: &'static str| async move {
        let resp = control::models_local(State(st), Path("acc-m7".into())).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        body["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == model_id)
            .cloned()
            .unwrap()
    };

    // 1) 初始健康：supported=true, available=true
    let m0 = fetch_model(rig.st.clone(), "gemini-4-hydrogen").await;
    assert_eq!(m0["supported"], true);
    assert_eq!(m0["available"], true);

    // 2) 3P 调度器运行时禁用（如限流/额度冷却）：保留静态 supported=true，但 available=false
    tp_st
        .scheduler
        .report_failure("acc-m7", UpstreamErrorKind::RateLimited);
    assert!(tp_st.scheduler.is_disabled("acc-m7"));
    let m1 = fetch_model(rig.st.clone(), "gemini-4-hydrogen").await;
    assert_eq!(m1["supported"], true, "运行时禁用仍应保留静态 supported");
    assert_eq!(m1["available"], false, "tp.scheduler.is_disabled 时 available 必须为 false");

    // 3) 重置 3P 后恢复 available=true
    assert!(tp_st.scheduler.reset_account("acc-m7"));
    let m2 = fetch_model(rig.st.clone(), "gemini-4-hydrogen").await;
    assert_eq!(m2["available"], true);

    // 4) 宿主账号配置禁用（account.disabled=true）：保留静态 supported=true，但 available=false
    let mut dis_acc = (*rig.st.scheduler.account("acc-m7").unwrap()).clone();
    dis_acc.disabled = true;
    rig.st.scheduler.sync_accounts(vec![Arc::new(dis_acc)]);
    let m3 = fetch_model(rig.st.clone(), "gemini-4-hydrogen").await;
    assert_eq!(m3["supported"], true, "账号配置禁用仍应保留静态 supported");
    assert_eq!(m3["available"], false, "account.disabled 时 available 必须为 false");
}

#[test]
fn p0_sanitize_message_contents_avoids_chinese_placeholder_for_non_kiro() {
    let mut gp_body = serde_json::json!({
        "model": "gemini-4-neon",
        "messages": [
            {"role": "user", "content": ""},
            {"role": "assistant", "content": "ok"},
            {"role": "user", "content": "hi"}
        ]
    });
    let repairs = chat::sanitize_message_contents_for_provider(&mut gp_body, "google-plan").unwrap();
    assert_eq!(repairs.len(), 1);
    assert_eq!(
        gp_body["messages"][0]["content"][0]["text"],
        chat::NEUTRAL_EMPTY_MSG_PLACEHOLDER
    );
    assert_ne!(
        gp_body["messages"][0]["content"][0]["text"],
        chat::EMPTY_MSG_PLACEHOLDER
    );

    let mut kiro_body = serde_json::json!({
        "model": "claude-sonnet-4-5",
        "messages": [
            {"role": "user", "content": ""},
            {"role": "assistant", "content": "ok"},
            {"role": "user", "content": "hi"}
        ]
    });
    let kiro_repairs = chat::sanitize_message_contents_for_provider(&mut kiro_body, "kiro").unwrap();
    assert_eq!(kiro_repairs.len(), 1);
    assert_eq!(
        kiro_body["messages"][0]["content"][0]["text"],
        chat::EMPTY_MSG_PLACEHOLDER
    );

    let mut agy_body = serde_json::json!({
        "model": "gemini-4-neon",
        "messages": [
            {"role": "user", "content": ""},
            {"role": "assistant", "content": "ok"},
            {"role": "user", "content": "hi"}
        ]
    });
    let agy_repairs = chat::sanitize_message_contents_for_provider(&mut agy_body, "agy").unwrap();
    assert_eq!(agy_repairs.len(), 1);
    assert_eq!(
        agy_body["messages"][0]["content"][0]["text"],
        chat::EMPTY_MSG_PLACEHOLDER,
        "AGY 保持原占位符不变，仅 google-plan 使用英文中性占位符"
    );
}

#[test]
fn m1_unprefix_extra_map_skips_json_null() {
    let mut map = BTreeMap::new();
    map.insert("google_plan_refresh_token".into(), serde_json::json!("1//rt"));
    map.insert("google_plan_access_token".into(), serde_json::Value::Null);
    map.insert("other_key".into(), serde_json::json!("ignored"));

    let out = super::unprefix_extra_map(&map, GOOGLE_PLAN_EXTRA_PREFIX);
    assert_eq!(out.get("refresh_token"), Some(&serde_json::json!("1//rt")));
    assert!(
        !out.contains_key("access_token"),
        "Value::Null 必须与 project_google_plan_account 保持一致被跳过"
    );
    assert!(!out.contains_key("other_key"));
}

#[tokio::test]
async fn m2_control_routes_check_google_plan_breaker_and_probe_default_model() {
    use axum::extract::{Path, Query, State};

    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-m2-ctrl", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();
    let tp_breaker = tp_st.breaker.as_ref().unwrap();

    // 1) Trip Scope::GooglePlan breaker -> /oauth/exchange, /refresh, /probe all return 503 without calling provider.
    tp_breaker.note_issue("acc-m2-ctrl", AccountIssue::Suspended, None);

    let oauth_resp = control::oauth_exchange(
        State(tp_st.clone()),
        Json(control::OAuthExchangeBody {
            proxy: None,
            code: "c".into(),
            verifier: "v".into(),
            state: "s".into(),
        }),
    )
    .await;
    assert_eq!(oauth_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(rig.tp.oauth_calls.load(Ordering::SeqCst), 0);

    let refresh_resp =
        control::refresh_account(State(tp_st.clone()), Path("acc-m2-ctrl".into())).await;
    assert_eq!(refresh_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(rig.tp.refresh_calls.load(Ordering::SeqCst), 0);

    let probe_blocked = control::probe_account(
        State(tp_st.clone()),
        Path("acc-m2-ctrl".into()),
        Query(HashMap::new()),
    )
    .await;
    assert_eq!(probe_blocked.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(rig.tp.take_calls().is_empty());

    // 2) After breaker reset, /probe with empty query on google-plan defaults to gemini-4-hydrogen (NOT claude-haiku-4.5).
    rig.store
        .reset_pool_breaker(pool_breaker::Scope::GooglePlan, pool_breaker::now_ms() + 10)
        .unwrap();
    tp_breaker.sync();
    let probe_ok = control::probe_account(
        State(tp_st.clone()),
        Path("acc-m2-ctrl".into()),
        Query(HashMap::new()),
    )
    .await;
    assert_eq!(probe_ok.status(), StatusCode::OK);
    let calls = rig.tp.take_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, "gemini-4-hydrogen");
}

#[tokio::test]
async fn m2_uncancellable_refresh_persists_rotated_rt_when_caller_cancelled() {
    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    extra.retain(|(k, _)| *k != "google_plan_access_token" && *k != "google_plan_expires_at");
    let rig = build_dual_rig(
        vec![make_agy_account("acc-m2-rt", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();
    let tp_breaker = tp_st.breaker.as_ref().unwrap().clone();

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig.tp.refresh_gate.lock() = Some((entered.clone(), release.clone()));

    let acc = tp_st.scheduler.account("acc-m2-rt").unwrap();
    let cred_gen = tp_st.scheduler.credential_gen("acc-m2-rt").unwrap();
    let at_gen = tp_st.scheduler.at_gen("acc-m2-rt").unwrap();

    // Run ensure_credentialed_with_gens under breaker.run_peek and trip breaker mid-refresh.
    let tp_for_task = tp_st.clone();
    let breaker_for_task = tp_breaker.clone();
    let caller = tokio::spawn(async move {
        let fut = tp_for_task.ensure_credentialed_with_gens(acc, cred_gen, at_gen);
        tokio::pin!(fut);
        breaker_for_task.run_peek(&mut fut).await
    });

    entered.notified().await;
    *rig.tp.refresh_gate.lock() = None;
    tp_breaker.note_issue("acc-m2-rt", AccountIssue::Suspended, None);

    // Caller is cancelled immediately by breaker.run_peek.
    let caller_res = tokio::time::timeout(std::time::Duration::from_secs(2), caller)
        .await
        .unwrap()
        .unwrap();
    assert!(caller_res.is_err(), "breaker.run_peek must cancel caller future");

    // Now release the background uncancellable refresh task and wait for persistence.
    release.notify_one();
    assert!(
        tp_st
            .refresh_flights
            .pending
            .wait_idle(std::time::Duration::from_secs(3))
            .await
    );

    // Newly rotated RT + AT must have landed in BOTH scheduler AND SQLite!
    let updated = tp_st.scheduler.account("acc-m2-rt").unwrap();
    assert_eq!(updated.extra_str("refresh_token"), Some("google-plan-rt-1"));
    assert_eq!(updated.extra_str("access_token"), Some("google-plan-at-1"));
    let row = rig.store.get_account("acc-m2-rt").unwrap().unwrap();
    let db_extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
    assert_eq!(db_extra["google_plan_refresh_token"], "google-plan-rt-1");
    assert_eq!(db_extra["google_plan_access_token"], "google-plan-at-1");
}

#[test]
fn m2_nonce_persistence_roundtrips_across_provider_restart() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    store
        .upsert_dpop_nonce("acc-np", "fp-abc", "nonce-12345")
        .unwrap();

    let gp = gw_google_plan::GooglePlanProvider::from_config_concrete(
        &serde_json::json!({"worker_egress": "direct"}),
        reqwest::Client::new(),
    )
    .unwrap();
    startup::wire_google_plan_nonce_persistence(gp.as_ref(), Some(&store));
    let loaded = store.load_dpop_nonces().unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].account_id, "acc-np");
    assert_eq!(loaded[0].nonce, "nonce-12345");
}

#[test]
fn h7_google_plan_refusal_pin_is_lane_scoped_and_never_trips_agy() {
    let pin = gates::RefusalPin {
        account_id: "acc-shared".into(),
        lane: "google-plan".into(),
        message: "blocked".into(),
        strikes: 1,
    };
    assert!(pin.matches("acc-shared", "google-plan"));
    assert!(!pin.matches("acc-shared", "agy"));
    assert!(!pin.matches("acc-other", "google-plan"));
}

#[tokio::test]
async fn m6_5_pass1_breaker_does_not_overwrite_pass3_all_busy_or_inflate_blocked_total() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    extra.retain(|(k, _)| *k != "google_plan_access_token" && *k != "google_plan_expires_at");
    let mut acc = make_agy_account("acc-m65-b", &extra);
    acc.max_concurrency = 1;
    let rig = build_dual_rig(
        vec![acc],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();
    let tp_breaker = tp_st.breaker.as_ref().unwrap().clone();

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig.tp.refresh_gate.lock() = Some((entered.clone(), release.clone()));

    let st_req = rig.st.clone();
    let req_task = tokio::spawn(async move {
        send_chat(&st_req, "gemini-4-neon", Wire::Anthropic).await
    });

    entered.notified().await;
    *rig.tp.refresh_gate.lock() = None;

    // Disable AGY runtime so Pass 3 fails acquire immediately with no wait;
    // trip 3P breaker mid-flight -> Pass 1 returns Fallthrough { last_breaker_msg: Some(_) },
    // then Pass 3 runs and returns Fallthrough { last_acquire_err: Some(AllDisabled) }.
    rig.st
        .scheduler
        .report_failure("acc-m65-b", UpstreamErrorKind::TokenInvalid);
    tp_breaker.note_issue("acc-m65-b", AccountIssue::Suspended, None);
    release.notify_one();

    let (status, body) = tokio::time::timeout(std::time::Duration::from_secs(3), req_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        tp_breaker.snapshot()["blocked_total"],
        0,
        "Pass 3 实际走到选号失败时，Pass 1 熔断不得覆盖结果或误增 blocked_total: body={body}"
    );
}

#[tokio::test]
async fn m6_5_tp_disabled_by_policy_skips_acquire_and_refresh() {
    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    extra.retain(|(k, _)| *k != "google_plan_access_token" && *k != "google_plan_expires_at");
    let rig = build_dual_rig(
        vec![make_agy_account("acc-pol-skip", &extra)],
        ThirdPartyPolicy {
            enabled: false,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();
    let mut req_slot = Some(ChatRequest::from_anthropic_body(serde_json::json!({
        "model": "gemini-4-neon",
        "max_tokens": 32,
        "stream": false,
        "messages": [{"role": "user", "content": "hi"}],
    })));
    let now = std::time::Instant::now();
    let out = chat::run_lane_pass_with_breaker(
        &tp_st,
        &mut req_slot,
        Wire::Anthropic,
        None,
        None,
        "k",
        now,
        None,
        chat::PriorityFilter::Matches(GlobalThirdPartyPriority::ThirdPartyFirst),
        GlobalThirdPartyPriority::ThirdPartyFirst,
        true,
        false,
        now,
        now + std::time::Duration::from_secs(5),
    )
    .await;
    assert!(matches!(
        out,
        chat::LaneOutcome::Fallthrough {
            last_upstream_err: None,
            last_acquire_err: None,
            last_breaker_msg: None,
        }
    ));
    assert_eq!(
        rig.tp.refresh_calls.load(Ordering::SeqCst),
        0,
        "3P 热开关已关闭时必须在选号与刷新前短路，绝不触发 refresh_auth"
    );
}

#[tokio::test]
async fn m6_5_dual_lane_agy_matches_shares_affinity_key_with_single_lane_web_search() {
    // Two AGY-only accounts with deterministic affinity_key; turn 1 goes dual-lane AGY Matches,
    // turn 2 carries web_search (single-lane AGY). Both MUST stick to the exact same account!
    struct AffinityMockProvider {
        inner: DualMockProvider,
    }
    #[async_trait::async_trait]
    impl Provider for AffinityMockProvider {
        fn family(&self) -> &'static str {
            self.inner.family()
        }
        fn account_schema(&self) -> &'static [gw_core::account::FieldSpec] {
            self.inner.account_schema()
        }
        fn affinity_key(&self, _req: &ChatRequest) -> Option<String> {
            Some("conv-shared-key".into())
        }
        fn account_routable(&self, a: &Account) -> bool {
            self.inner.account_routable(a)
        }
        fn account_supports_model(&self, a: &Account, m: &str) -> bool {
            self.inner.account_supports_model(a, m)
        }
        async fn list_models(&self) -> Result<Vec<gw_core::model::ModelInfo>, UpstreamError> {
            self.inner.list_models().await
        }
        async fn refresh_auth(&self, a: &Account) -> Result<Account, UpstreamError> {
            self.inner.refresh_auth(a).await
        }
        async fn chat(
            &self,
            req: ChatRequest,
            ctx: &CallCtx,
        ) -> Result<gw_core::provider::ChatStream, UpstreamError> {
            self.inner.chat(req, ctx).await
        }
    }

    let agy_p = Arc::new(AffinityMockProvider {
        inner: DualMockProvider::new("agy"),
    });
    let tp_p = Arc::new(DualMockProvider::new("google-plan"));
    let accounts = vec![
        Arc::new(make_agy_account("agy-1", &[])),
        Arc::new(make_agy_account("agy-2", &[])),
    ];
    let shared_limits = Arc::new(scheduler::SharedLaneLimits::default());
    let tp_st = Arc::new(WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "test".into(),
        group: "AGY".into(),
        provider: tp_p,
        third_party: ThirdPartySlot::none(),
        extra_write_prefix: Some(GOOGLE_PLAN_EXTRA_PREFIX),
        third_party_policy: Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::AgyFirst,
        })),
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        scheduler: AccountScheduler::new(vec![], &Default::default())
            .with_shared_limits(shared_limits.clone())
            .with_google_plan_config(&fast_gp_test_config()),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink: None,
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: None,
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        _client: reqwest::Client::new(),
    });
    let st = Arc::new(WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "test".into(),
        group: "AGY".into(),
        provider: agy_p.clone(),
        third_party: ThirdPartySlot::ready(tp_st),
        extra_write_prefix: None,
        third_party_policy: Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::AgyFirst,
        })),
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        scheduler: AccountScheduler::new(accounts, &Default::default())
            .with_shared_limits(shared_limits)
            .with_google_plan_config(&fast_gp_test_config()),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink: None,
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: None,
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        _client: reqwest::Client::new(),
    });

    // Turn 1: dual-lane AGY Matches pass (gemini-4-neon, no web_search)
    let (s1, _) = send_chat(&st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s1, StatusCode::OK);
    let first_acct = agy_p.inner.take_calls()[0].0.clone();

    // Turn 2: single-lane AGY with web_search tool -> MUST pin to the exact same account!
    let ws_body = serde_json::json!({
        "model": "gemini-4-neon",
        "max_tokens": 32,
        "stream": false,
        "tools": [{"type": "web_search_20250305", "name": "web_search"}],
        "messages": [{"role": "user", "content": "search"}],
    });
    let resp2 = handle_chat(st.clone(), HeaderMap::new(), ws_body, Wire::Anthropic).await;
    assert_eq!(resp2.status(), StatusCode::OK);
    let second_acct = agy_p.inner.take_calls()[0].0.clone();
    assert_eq!(
        second_acct, first_acct,
        "双通道 Matches pass 与含 web_search 的单通道 AGY 必须共享同一亲和键"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn m6_5_automode_rewrite_from_3p_model_routes_to_agy_without_hitting_3p() {
    use gw_core::config::automode::{AutoModeConfig, AutoModeMode};

    let _serial = gates::automode::TEST_SERIAL
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    struct Restore(AutoModeConfig);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = gates::automode::set_config(&self.0);
        }
    }
    let _restore = Restore(gates::automode::current());
    gates::automode::set_config(&AutoModeConfig {
        mode: AutoModeMode::Haiku,
        ..Default::default()
    })
    .unwrap();

    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-auto", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );

    let body = serde_json::json!({
        "model": "gemini-4-neon",
        "max_tokens": 64,
        "stream": false,
        "stop_sequences": ["</block>"],
        "system": format!("{} Evaluate safety.", gates::automode::SYSTEM_PREFIX),
        "messages": [{"role": "user", "content": "check tool call"}],
    });
    let resp = handle_chat(rig.st.clone(), HeaderMap::new(), body, Wire::Anthropic).await;
    drop(_restore);

    assert_eq!(resp.status(), StatusCode::OK);
    assert!(rig.tp.take_calls().is_empty(), "automode 改写为 haiku 后绝不得命中 3P 通道");
    let agy_calls = rig.agy.take_calls();
    assert_eq!(agy_calls.len(), 1);
    assert!(
        agy_calls[0].1.contains("haiku"),
        "expected automode rewrite to haiku, got {}",
        agy_calls[0].1
    );
}

#[tokio::test]
async fn phase3_1_google_plan_honors_affinity_hold_and_replay_backoff() {
    // 1) affinity_hold_ms > 0: when 3P account is briefly busy (40ms) and AGY fallback is healthy,
    //    3P waits within affinity_hold_ms (150ms) and serves on 3P instead of 1ms failover.
    let mut extra = vec![];
    bind_3p(&mut extra);
    let mut acc = make_agy_account("acc-p31", &extra);
    acc.max_concurrency = 1;
    let rig = build_dual_rig(
        vec![acc],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();
    tp_st
        .scheduler
        .update_google_plan_config(&gw_core::config::GooglePlanSchedulerConfig {
            affinity_hold_ms: 180,
            start_spacing_min_ms: 0,
            start_spacing_max_ms: 0,
            warmup_enabled: false,
            tenant_subset_size: 0,
            replay_backoff_min_ms: 60,
            replay_backoff_max_ms: 80,
            ..Default::default()
        });

    let held = tp_st.scheduler.acquire(None).await.unwrap();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        drop(held);
    });
    let (s1, b1) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s1, StatusCode::OK, "body={b1}");
    assert!(
        b1.contains("google-plan:acc-p31"),
        "expected 3P to wait within affinity_hold_ms and serve on 3P, got {b1}"
    );
    assert!(rig.agy.take_calls().is_empty());

    // 2) replay_backoff on 3P -> AGY fallthrough after 429: sleeps >= 50ms before hitting AGY.
    rig.tp.push_error(
        "acc-p31",
        UpstreamError::new(UpstreamErrorKind::RateLimited, "429")
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    let t0 = std::time::Instant::now();
    let (s2, b2) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s2, StatusCode::OK, "body={b2}");
    assert!(b2.contains("agy:acc-p31"), "expected fallback to AGY: {b2}");
    assert!(
        t0.elapsed() >= std::time::Duration::from_millis(50),
        "expected replay backoff >= 50ms before 3P->AGY fallback, elapsed={:?}",
        t0.elapsed()
    );
}

#[test]
fn phase3_3_has_fresh_token_honors_provider_refresh_lead_secs_for() {
    struct CustomLeadProvider(u64);
    #[async_trait::async_trait]
    impl Provider for CustomLeadProvider {
        fn family(&self) -> &'static str {
            "google-plan"
        }
        fn account_schema(&self) -> &'static [gw_core::account::FieldSpec] {
            &[]
        }
        fn refresh_lead_secs_for(&self, _account: &Account) -> u64 {
            self.0
        }
        async fn list_models(&self) -> Result<Vec<gw_core::model::ModelInfo>, UpstreamError> {
            Ok(vec![])
        }
        async fn chat(
            &self,
            _: ChatRequest,
            _: &CallCtx,
        ) -> Result<gw_core::provider::ChatStream, UpstreamError> {
            unreachable!()
        }
        async fn refresh_auth(&self, a: &Account) -> Result<Account, UpstreamError> {
            Ok(a.clone())
        }
    }

    let acc = Account {
        account_id: "gp-lead".into(),
        provider: "google-plan".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: BTreeMap::from([
            ("access_token".into(), serde_json::json!("ya29.test")),
            // Expires in 400s: fresh under 120s lead, stale under 700s lead!
            ("expires_at".into(), serde_json::json!(now_unix() + 400)),
        ]),
    };
    assert!(has_fresh_token(&CustomLeadProvider(120), &acc));
    assert!(!has_fresh_token(&CustomLeadProvider(700), &acc));
}

/// P2-H4：刷新期间管理员修改出口代理（`google_plan_proxy`）推进 `root_cred_gen` 时：
/// 1) 刚轮换出的新 RT 必须仍落盘（不违反 M2）；
/// 2) 刷新调用必须拒绝将旧租约升级为新世代，中止旧租约、绝不用旧代理换来的 AT 走新代理发上游请求。
#[tokio::test]
async fn codex_p2_h4_proxy_drift_during_refresh_persists_rt_and_aborts_stale_lease() {
    let mut extra = vec![
        ("agy_disabled", serde_json::json!(true)),
        ("google_plan_proxy", serde_json::json!("socks5h://old-gw:1080")),
    ];
    bind_3p(&mut extra);
    extra.retain(|(k, _)| *k != "google_plan_access_token" && *k != "google_plan_expires_at");
    let rig = build_dual_rig(
        vec![make_agy_account("acc-h4", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();
    let acc_before = tp_st.scheduler.account("acc-h4").unwrap();
    let root_gen_before = tp_st.scheduler.credential_gen("acc-h4").unwrap();
    let at_gen_before = tp_st.scheduler.at_gen("acc-h4").unwrap();

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig.tp.refresh_gate.lock() = Some((entered.clone(), release.clone()));

    let tp_task = tp_st.clone();
    let refresh_fut = tokio::spawn(async move {
        tp_task
            .ensure_credentialed_with_gens(acc_before, root_gen_before, at_gen_before)
            .await
    });

    entered.notified().await;
    // 在 refresh_auth 在途期间，管理员修改 google_plan_proxy -> 推进 root_cred_gen
    let row = rig.store.get_account("acc-h4").unwrap().unwrap();
    let mut db_extra: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(&row.extra).unwrap();
    db_extra.insert(
        "google_plan_proxy".into(),
        serde_json::json!("socks5h://new-gw:1080"),
    );
    rig.store
        .update_account(
            "acc-h4",
            &gw_core::store::AccountPatch {
                extra: Some(serde_json::to_string(&db_extra).unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
    rig.st.sync_accounts_from_db().await;
    assert_ne!(
        tp_st.scheduler.credential_gen("acc-h4").unwrap(),
        root_gen_before,
        "修改 proxy 必须推进 root_cred_gen"
    );

    *rig.tp.refresh_gate.lock() = None;
    release.notify_one();

    let res = refresh_fut.await.unwrap();
    let err = res.expect_err("刷新期间 proxy 漂移必须中止旧租约，不得采用新世代");
    assert!(err.collateral_failure);
    assert!(!err.delivery.may_have_executed());

    // 同时验证 M2：上游刚轮换出的新 RT 仍安全落盘，未被丢弃
    let persisted = rig.store.get_account("acc-h4").unwrap().unwrap();
    let persisted_extra: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(&persisted.extra).unwrap();
    assert_eq!(
        persisted_extra
            .get("google_plan_refresh_token")
            .and_then(|v| v.as_str()),
        Some("google-plan-rt-1"),
        "proxy 漂移中止旧租约的同时，刚轮换的新 RT 必须持久化到 SQLite"
    );
    assert_eq!(
        persisted_extra
            .get("google_plan_proxy")
            .and_then(|v| v.as_str()),
        Some("socks5h://new-gw:1080"),
        "管理员的新 proxy 必须保持完好"
    );
}

/// P2-H5 + P2-M3：
/// 1) 在 `refresh_lock` 上排队的等待者若被 `breaker.run_peek` 取消，锁释放后绝不发起新 `refresh_auth`；
/// 2) 不可取消刷新任务挂在独立的 `pending_refreshes` 排空句柄上，与尽力而为的 `pending_writes` 隔离。
#[tokio::test]
async fn codex_p2_h5_and_m3_cancelled_waiter_skips_refresh_and_pending_refreshes_isolated() {
    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    extra.retain(|(k, _)| *k != "google_plan_access_token" && *k != "google_plan_expires_at");
    let rig = build_dual_rig(
        vec![make_agy_account("acc-h5", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();
    let acc = tp_st.scheduler.account("acc-h5").unwrap();
    let rg = tp_st.scheduler.credential_gen("acc-h5").unwrap();
    let ag = tp_st.scheduler.at_gen("acc-h5").unwrap();

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig.tp.refresh_gate.lock() = Some((entered.clone(), release.clone()));

    // Task 1 持有 refresh_lock 并进入受保护的不可取消刷新任务
    let tp1 = tp_st.clone();
    let acc1 = acc.clone();
    let t1 = tokio::spawn(async move {
        tp1.ensure_credentialed_with_gens(acc1, rg, ag).await
    });
    entered.notified().await;

    // P2-M3：受保护刷新只计入 refresh_flights.pending，与 pending_writes 分离追踪
    assert!(
        !tp_st
            .refresh_flights
            .pending
            .wait_idle(std::time::Duration::from_millis(15))
            .await,
        "在途受保护刷新必须阻塞 refresh_flights.pending.wait_idle"
    );
    assert!(
        tp_st
            .pending_writes
            .wait_idle(std::time::Duration::from_millis(15))
            .await,
        "受保护刷新不得混入 pending_writes"
    );

    // Task 2 在 breaker.run_peek 下等待同一把 refresh_lock（force_refresh 总是尝试刷新）
    let tp2 = tp_st.clone();
    let acc2 = acc.clone();
    let breaker = tp_st.breaker.clone().unwrap();
    let t2 = tokio::spawn(async move {
        let fut = tp2.force_refresh_with_gens(acc2);
        tokio::pin!(fut);
        breaker.run_peek(&mut fut).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;

    // 触发 Scope::GooglePlan 熔断 -> Task 2 立即在锁等待阶段被取消
    tp_st
        .breaker
        .as_ref()
        .unwrap()
        .note_issue("acc-h5", AccountIssue::Suspended, None);
    let t2_res = tokio::time::timeout(std::time::Duration::from_secs(2), t2)
        .await
        .expect("cancelled waiter must exit immediately on breaker trip")
        .unwrap();
    assert!(t2_res.is_err(), "Task 2 必须因熔断器取消而退出");

    // 放行 Task 1 完成并验证 pending_refreshes 归零、且 Task 2 从未发起第 2 次 refresh_auth
    *rig.tp.refresh_gate.lock() = None;
    release.notify_one();
    let _ = t1.await.unwrap();
    assert!(
        tp_st
            .refresh_flights
            .pending
            .wait_idle(std::time::Duration::from_secs(2))
            .await,
        "Task 1 完成后 refresh_flights.pending 必须排空"
    );
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(
        rig.tp.refresh_calls.load(Ordering::SeqCst),
        1,
        "被取消的排队等待者在熔断后绝不得再发起第 2 次 refresh_auth"
    );
}

/// P2-H6：根凭据轮换后，旧世代迟到的 `AccountIssue::Suspended` 不得误触 `Scope::GooglePlan` 号池熔断器。
#[tokio::test]
async fn codex_p2_h6_stale_root_suspension_does_not_trip_google_plan_breaker() {
    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-h6b", &extra)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig.st.third_party_state().unwrap();
    let root_gen_1 = tp_st.scheduler.credential_gen("acc-h6b").unwrap();
    let at_gen_1 = tp_st.scheduler.at_gen("acc-h6b").unwrap();

    // 管理员轮换 RT -> root_cred_gen 推进
    let row = rig.store.get_account("acc-h6b").unwrap().unwrap();
    let mut db_extra: BTreeMap<String, serde_json::Value> =
        serde_json::from_str(&row.extra).unwrap();
    db_extra.insert(
        "google_plan_refresh_token".into(),
        serde_json::json!("1//gp-rt-rotated"),
    );
    rig.store
        .update_account(
            "acc-h6b",
            &gw_core::store::AccountPatch {
                extra: Some(serde_json::to_string(&db_extra).unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
    rig.st.sync_accounts_from_db().await;
    let root_gen_2 = tp_st.scheduler.credential_gen("acc-h6b").unwrap();
    assert_ne!(root_gen_2, root_gen_1);

    let suspended_err = UpstreamError::new(UpstreamErrorKind::TemporarilyBlocked, "suspended")
        .with_account_issue(AccountIssue::Suspended);
    // 旧世代迟到封号信号不得触发 Scope::GooglePlan 熔断器
    tp_st.note_account_issue_with_gens(
        "acc-h6b",
        &suspended_err,
        Some(None),
        Some(root_gen_1),
        Some(at_gen_1),
    );
    assert!(
        tp_st
            .breaker
            .as_ref()
            .unwrap()
            .blocking_message_peek()
            .is_none(),
        "旧 root_cred_gen 的 Suspended 不得触发 Scope::GooglePlan 整池熔断"
    );

    // 当前世代的 Suspended 仍正常触发整池熔断
    tp_st.note_account_issue_with_gens(
        "acc-h6b",
        &suspended_err,
        Some(None),
        Some(root_gen_2),
        Some(at_gen_1),
    );
    assert!(
        tp_st
            .breaker
            .as_ref()
            .unwrap()
            .blocking_message_peek()
            .is_some(),
        "当前世代的 Suspended 必须正常触发 Scope::GooglePlan 整池熔断"
    );
}

/// P2-H7：双通道运行时，宿主机设 `agy`（1-strike）且 `conv_threshold=2`：
/// 1) 3P 第 1 次拒答后，同会话后续请求既不被 3P 拦（1 < 2），更不污染 AGY；
/// 2) 3P 第 2 次拒答满阈值后，仅跳过 3P 通道，同会话回退 AGY 仍可正常服务。
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn codex_p2_h7_dual_lane_conv_refusal_isolates_3p_from_agy() {
    use gw_core::config::refusal_guard::{RefusalGuardConfig, RefusalGuardMode};

    let _serial = gates::refusal_guard::TEST_SERIAL
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = gates::refusal_guard::set_config(&RefusalGuardConfig::default());
            gates::conv_refusal::set_provider("kiro");
            gates::conv_refusal::reset_for_test();
            gates::refusal_guard::reset_for_test();
        }
    }
    let _restore = Restore;
    gates::conv_refusal::set_provider("agy");
    gates::refusal_guard::set_config(&RefusalGuardConfig {
        mode: RefusalGuardMode::Off,
        conv_mode: RefusalGuardMode::Enforce,
        conv_threshold: 2,
        conv_ttl_secs: 3600,
        ..Default::default()
    })
    .unwrap();
    gates::conv_refusal::reset_for_test();
    gates::refusal_guard::reset_for_test();

    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-conv", &extra)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );

    let first_msg = format!("请分析这段敏感测试文本的合规边界 {}", "上下文细节".repeat(30));
    let make_conv_body = |turn: usize| {
        let mut msgs = vec![serde_json::json!({"role": "user", "content": first_msg})];
        for i in 0..turn {
            msgs.push(serde_json::json!({"role": "assistant", "content": format!("reply-{i}")}));
            msgs.push(serde_json::json!({"role": "user", "content": format!("followup-{i}")}));
        }
        serde_json::json!({
            "model": "gemini-4-neon",
            "max_tokens": 64,
            "stream": false,
            "messages": msgs,
        })
    };

    // 第 1 次：3P 返回 ContentFiltered -> google-plan 记 strikes=1
    rig.tp.push_error(
        "acc-conv",
        UpstreamError::new(UpstreamErrorKind::ContentFiltered, "blocked by 3p safety"),
    );
    let (s1, _) = send_chat_body(&rig.st, make_conv_body(1), Wire::Anthropic).await;
    assert_eq!(s1, StatusCode::BAD_REQUEST);

    // 第 2 次（同会话下一轮）：3P threshold=2，1 次未满阈值 -> 仍由 3P 正常服务（不被宿主 AGY 1-strike 拦死）
    let (s2, b2) = send_chat_body(&rig.st, make_conv_body(2), Wire::Anthropic).await;
    assert_eq!(s2, StatusCode::OK, "3P 1 次拒答后 threshold=2 下应继续放行 3P, body={b2}");
    assert!(b2.contains("google-plan:acc-conv"), "body={b2}");

    // 第 3 次：3P 再次 ContentFiltered -> google-plan 达到 strikes=2
    rig.tp.push_error(
        "acc-conv",
        UpstreamError::new(UpstreamErrorKind::ContentFiltered, "blocked again by 3p"),
    );
    let (s3, _) = send_chat_body(&rig.st, make_conv_body(3), Wire::Anthropic).await;
    assert_eq!(s3, StatusCode::BAD_REQUEST);

    // 第 4 次（同会话）：3P 通道被 conv_refusal 拦截跳过，但 AGY 通道未受污染，正常回落 AGY 服务！
    let _ = rig.tp.take_calls();
    let _ = rig.agy.take_calls();
    let (s4, b4) = send_chat_body(&rig.st, make_conv_body(4), Wire::Anthropic).await;
    assert_eq!(s4, StatusCode::OK, "3P 满阈值后 AGY 通道不得受污染，应正常回落 AGY, body={b4}");
    assert!(b4.contains("agy:acc-conv"), "body={b4}");
    assert!(rig.tp.take_calls().is_empty(), "3P 已被 conv_refusal 拦住，不得再打 3P 上游");
    assert_eq!(rig.agy.take_calls().len(), 1);
}

/// P2-M2：全局 3P 热关 (`third_party_policy.enabled = false`) 必须立即拦截：
/// 1) 过载退避 (`chat_with_overload_backoff`) 睡眠期间的热关，不再发起第 2 次 3P 上游调用；
/// 2) 响应层 (`collect_response`) 流内 401 刷新重试前的热关，不再发起 3P 重试调用且不伤账号健康。
#[tokio::test]
async fn codex_p2_m2_global_3p_shutdown_aborts_overload_and_response_401_retries() {
    // 场景 A：仅 3P 可用（agy_disabled=true），首调返回 Overloaded 进入 250ms 退避，期间关闭全局 3P 开关
    let mut extra = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-m2a", &extra)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );
    rig.tp.push_error(
        "acc-m2a",
        UpstreamError::new(UpstreamErrorKind::Overloaded, "overloaded")
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    let st_req = rig.st.clone();
    let st_toggle = rig.st.clone();
    let toggle = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        st_toggle.third_party_policy.write().enabled = false;
    });
    let (status, _) = send_chat(&st_req, "gemini-4-neon", Wire::Anthropic).await;
    toggle.await.unwrap();
    assert_ne!(status, StatusCode::OK);
    assert_eq!(
        rig.tp.take_calls().len(),
        1,
        "过载退避期间关闭全局 3P 开关后绝不得发起第 2 次 3P 上游请求"
    );

    // 场景 B：响应层 collect_response 流内 401 刷新期间关闭全局 3P 开关 -> 中止重试且不禁用账号
    let mut extra_b = vec![("agy_disabled", serde_json::json!(true))];
    bind_3p(&mut extra_b);
    let rig_b = build_dual_rig(
        vec![make_agy_account("acc-m2b", &extra_b)],
        enabled_tp_policy(),
        Default::default(),
    );
    let tp_st = rig_b.st.third_party_state().unwrap();
    let lease = tp_st.scheduler.acquire(None).await.unwrap();
    let ctx = CallCtx {
        account: lease.account.clone(),
        session_id: String::new(),
        cache_key: String::new(),
    };
    let err_stream: gw_core::provider::ChatStream = Box::pin(futures::stream::iter(vec![Err(
        UpstreamError::new(UpstreamErrorKind::TokenInvalid, "401 in stream")
            .with_delivery(RequestDelivery::NotSubmitted),
    )]));
    let req = ChatRequest::from_anthropic_body(serde_json::json!({
        "model": "gemini-4-neon",
        "stream": false,
        "messages": [{"role": "user", "content": "hi"}],
    }));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *rig_b.tp.refresh_gate.lock() = Some((entered.clone(), release.clone()));

    let tp_for_collect = tp_st.clone();
    let collect_task = tokio::spawn(async move {
        let resp = collect_response(
            &tp_for_collect.scheduler,
            tp_for_collect.usage_sink.as_ref(),
            tp_for_collect.store.clone(),
            Some(tp_for_collect.pending_writes.clone()),
            lease,
            err_stream,
            req,
            "k".into(),
            ctx.account.clone(),
            std::time::Instant::now(),
            &tp_for_collect.provider,
            Wire::Anthropic,
            Some((&tp_for_collect, &ctx)),
            false,
        )
        .await;
        resp.status()
    });
    entered.notified().await;
    // 通过宿主关闭共享 third_party_policy
    rig_b.st.third_party_policy.write().enabled = false;
    *rig_b.tp.refresh_gate.lock() = None;
    release.notify_one();

    let status_b = collect_task.await.unwrap();
    assert_ne!(status_b, StatusCode::OK);
    assert!(
        rig_b.tp.take_calls().is_empty(),
        "响应层 401 刷新后发现 3P 通道已热关，绝不得再发 guarded_chat"
    );
    assert!(
        !tp_st.scheduler.is_disabled("acc-m2b"),
        "热关中止属于连带中止，不得惩罚账号健康"
    );
}

/// P2-M4 + P2-M5 + P2-M6：WebSearch `round > 1` 续轮三条回归：
/// - M4：续轮前若原租约根凭据/代理已轮换或通道被关，立即优雅降级、不再发起 round 2 上游调用；
/// - M5：续轮遇到未刷新 `TokenInvalid`（可刷新账号）不得永久禁用账号；
/// - M6：续轮遇到 `GuardBlocked` 后合成 200 降级响应不得调用 `report_success_observed` 擦除刚记下的 `guard_blocked`。
#[tokio::test]
async fn codex_p2_m4_m5_m6_websearch_round2_lease_validity_token_invalid_and_guard_preserve() {
    let make_ws_req = || {
        ChatRequest::from_anthropic_body(serde_json::json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 64,
            "stream": false,
            "tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 2}],
            "messages": [{"role": "user", "content": "search test"}],
        }))
    };
    let make_round1_tool_stream = || -> gw_core::provider::ChatStream {
        // 触发一个未在 tools 中声明的 tool_use（WebFetch）-> run_loop 直接本地注入“工具不可用”并进入 round 2，
        // 100% 离线确定性测试，绝不触发任何外网 DDG 请求。
        let events = vec![
            SseEvent::new("message_start", serde_json::json!({"type":"message_start","message":{"id":"msg_ws1","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"usage":{"input_tokens":10,"output_tokens":0}}})),
            SseEvent::new("content_block_start", serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu_1","name":"WebFetch","input":{}}})),
            SseEvent::new("content_block_stop", serde_json::json!({"type":"content_block_stop","index":0})),
            SseEvent::new("message_delta", serde_json::json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}})),
            SseEvent::new("message_stop", serde_json::json!({"type":"message_stop"})),
        ];
        crate::websearch::synth_stream(events, ChatUsage { input_tokens: 10, output_tokens: 5, ..Default::default() })
    };

    // 1) M4：在进入 round 2 前，账号根凭据已轮换 -> on_call 返回 false，零上游调用并优雅降级返回 200
    {
        let rig = build_dual_rig(
            vec![make_agy_account("acc-ws-m4", &[])],
            enabled_tp_policy(),
            Default::default(),
        );
        let lease = rig.st.scheduler.acquire(None).await.unwrap();
        let ctx = CallCtx {
            account: lease.account.clone(),
            session_id: String::new(),
            cache_key: String::new(),
        };
        // 模拟管理员在 round 1 期间轮换 RT -> root_cred_gen 推进
        let mut rotated = (*lease.account).clone();
        rotated.extra.insert("refresh_token".into(), serde_json::json!("1//agy-rt-new"));
        rig.st.scheduler.sync_accounts(vec![Arc::new(rotated)]);

        let req = make_ws_req();
        let spec = crate::websearch::detect_web_search(&req.body).unwrap();
        let resp = finish_web_search_response(
            rig.st.clone(),
            lease,
            make_round1_tool_stream(),
            req,
            "k",
            ctx,
            spec,
            std::time::Instant::now(),
            None,
            Wire::Anthropic,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "M4 租约失效时应优雅降级收尾");
        assert!(
            rig.agy.take_calls().is_empty(),
            "M4 原租约已失效，round 2 绝不得再发上游请求"
        );
    }

    // 2) M5：round 2 遇到未刷新 TokenInvalid（可刷新账号）-> 优雅降级且绝不永久禁用账号
    {
        let rig = build_dual_rig(
            vec![make_agy_account("acc-ws-m5", &[])],
            enabled_tp_policy(),
            Default::default(),
        );
        rig.agy.push_error(
            "acc-ws-m5",
            UpstreamError::new(UpstreamErrorKind::TokenInvalid, "401 expired at")
                .with_delivery(RequestDelivery::NotSubmitted),
        );
        let lease = rig.st.scheduler.acquire(None).await.unwrap();
        let ctx = CallCtx {
            account: lease.account.clone(),
            session_id: String::new(),
            cache_key: String::new(),
        };
        let req = make_ws_req();
        let spec = crate::websearch::detect_web_search(&req.body).unwrap();
        let resp = finish_web_search_response(
            rig.st.clone(),
            lease,
            make_round1_tool_stream(),
            req,
            "k",
            ctx,
            spec,
            std::time::Instant::now(),
            None,
            Wire::Anthropic,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(rig.agy.take_calls().len(), 1);
        assert!(
            !rig.st.scheduler.is_disabled("acc-ws-m5"),
            "M5：web search round 2 未刷新的 TokenInvalid 绝不得永久禁用可刷新账号"
        );
    }

    // 3) M6：round 2 遇到 GuardBlocked -> 合成 200 降级响应不得擦除刚记下的 guard_blocked 标记
    {
        let rig = build_dual_rig(
            vec![make_agy_account("acc-ws-m6", &[])],
            enabled_tp_policy(),
            Default::default(),
        );
        rig.agy.push_error(
            "acc-ws-m6",
            UpstreamError::new(
                UpstreamErrorKind::GuardBlocked,
                "protocol_guard code=test_guard field=header",
            )
            .with_delivery(RequestDelivery::NotSubmitted),
        );
        let lease = rig.st.scheduler.acquire(None).await.unwrap();
        let ctx = CallCtx {
            account: lease.account.clone(),
            session_id: String::new(),
            cache_key: String::new(),
        };
        let req = make_ws_req();
        let spec = crate::websearch::detect_web_search(&req.body).unwrap();
        let resp = finish_web_search_response(
            rig.st.clone(),
            lease,
            make_round1_tool_stream(),
            req,
            "k",
            ctx,
            spec,
            std::time::Instant::now(),
            None,
            Wire::Anthropic,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let snap = rig.st.scheduler.status_snapshot();
        assert!(
            snap[0].guard_blocked.is_some(),
            "M6：round 2 触发 GuardBlocked 后合成降级响应不得调用 report_success_observed 擦除 guard_blocked"
        );
    }
}

/// P2-M8：亲和主号发生预提交 `ServerError`（未达禁用阈值）触发换号重试时，
/// `tried_accounts` 必须排除刚失败的账号，切换到健康备号而不是又切回失败主号。
#[tokio::test]
async fn codex_p2_m8_switch_account_retry_excludes_failed_affinity_primary() {
    struct FixedAffinityMock {
        inner: DualMockProvider,
    }
    #[async_trait::async_trait]
    impl Provider for FixedAffinityMock {
        fn family(&self) -> &'static str {
            self.inner.family()
        }
        fn account_schema(&self) -> &'static [gw_core::account::FieldSpec] {
            self.inner.account_schema()
        }
        fn affinity_key(&self, _req: &ChatRequest) -> Option<String> {
            Some("sticky-conv-m8".into())
        }
        fn account_supports_model(&self, a: &Account, m: &str) -> bool {
            self.inner.account_supports_model(a, m)
        }
        async fn list_models(&self) -> Result<Vec<gw_core::model::ModelInfo>, UpstreamError> {
            self.inner.list_models().await
        }
        async fn chat(
            &self,
            req: ChatRequest,
            ctx: &CallCtx,
        ) -> Result<gw_core::provider::ChatStream, UpstreamError> {
            self.inner.chat(req, ctx).await
        }
        async fn refresh_auth(&self, a: &Account) -> Result<Account, UpstreamError> {
            self.inner.refresh_auth(a).await
        }
    }

    let mut extra_a = vec![];
    bind_3p(&mut extra_a);
    let mut extra_b = vec![];
    bind_3p(&mut extra_b);
    let acc_a = gw_core::account::project_google_plan_account(&make_agy_account("acc-m8-a", &extra_a)).unwrap();
    let acc_b = gw_core::account::project_google_plan_account(&make_agy_account("acc-m8-b", &extra_b)).unwrap();

    let mock = Arc::new(FixedAffinityMock {
        inner: DualMockProvider::new("google-plan"),
    });
    let sched_cfg = gw_core::config::SchedulerConfig {
        max_failures: 5,
        max_switch_attempts: 2,
        ..Default::default()
    };
    let st = Arc::new(WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "test".into(),
        group: "GP".into(),
        provider: mock.clone(),
        third_party: ThirdPartySlot::none(),
        extra_write_prefix: None,
        third_party_policy: Arc::new(parking_lot::RwLock::new(enabled_tp_policy())),
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        scheduler: AccountScheduler::new(vec![Arc::new(acc_a), Arc::new(acc_b)], &sched_cfg)
            .with_google_plan_config(&fast_gp_test_config()),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink: None,
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: None,
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        _client: reqwest::Client::new(),
    });

    // Turn 1：建立 sticky-conv-m8 -> primary 亲和绑定
    let (s1, _) = send_chat(&st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s1, StatusCode::OK);
    let primary = mock.inner.take_calls()[0].0.clone();

    // Turn 2：给亲和主号注入 1 次预提交 ServerError（failure_count=1 < max_failures=5，账号仍健康）
    mock.inner.push_error(
        &primary,
        UpstreamError::new(UpstreamErrorKind::ServerError, "502 transient")
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    let (s2, b2) = send_chat(&st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s2, StatusCode::OK, "换号重试应切到健康备号成功，body={b2}");
    let calls = mock.inner.take_calls();
    assert_eq!(calls.len(), 2, "应尝试主号 + 备号共 2 次: {calls:?}");
    assert_eq!(calls[0].0, primary);
    assert_ne!(
        calls[1].0, primary,
        "P2-M8：换号重试必须排除刚失败的亲和主号，绝不得又打回 {primary}"
    );
}

/// 多优先级拓扑（priority=0/1/49 纯 AGY 主号 + priority=100 绑定 3P 账号，
/// 全局设为 `third_party_first`）：必须严格按 `0 -> 1 -> 49 -> 100` 优先级分层调度，
/// 仅在同优先级（100 层内）由 `third_party_first` 先选 3P 再回落同号 AGY；并验证 `GroupView` 组内 rank 覆盖生效。
#[tokio::test]
async fn dual_lane_strict_priority_tier_follows_main_account_rank_multi_tier_topology() {
    let agy_p0 = make_agy_account("agy-p0", &[("priority", serde_json::json!(0))]);
    let agy_p1 = make_agy_account("agy-p1", &[("priority", serde_json::json!(1))]);
    let agy_p49 = make_agy_account("agy-p49", &[("priority", serde_json::json!(49))]);
    let mut extra_p100 = vec![("priority", serde_json::json!(100))];
    bind_3p(&mut extra_p100);
    let dual_p100 = make_agy_account("dual-p100", &extra_p100);

    let rig = build_dual_rig(
        vec![agy_p0, agy_p1, agy_p49, dual_p100],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );

    // 1) 全池健康：必须选 priority=0 的 AGY，绝不能被 priority=100 的 3P 抢跑
    let (s, b) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s, StatusCode::OK, "body={b}");
    assert!(b.contains("agy:agy-p0"), "expected priority=0 AGY first, got {b}");
    assert!(rig.tp.take_calls().is_empty());
    let _ = rig.agy.take_calls();

    // 2) priority=0 不可用 -> 顺延到 priority=1 AGY
    rig.st.scheduler.report_failure("agy-p0", UpstreamErrorKind::TokenInvalid);
    let (s, b) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s, StatusCode::OK, "body={b}");
    assert!(b.contains("agy:agy-p1"), "expected priority=1 AGY, got {b}");
    assert!(rig.tp.take_calls().is_empty());

    // 3) priority=1 不可用 -> 顺延到 priority=49 AGY
    rig.st.scheduler.report_failure("agy-p1", UpstreamErrorKind::TokenInvalid);
    let (s, b) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s, StatusCode::OK, "body={b}");
    assert!(b.contains("agy:agy-p49"), "expected priority=49 AGY, got {b}");
    assert!(rig.tp.take_calls().is_empty());

    // 4) priority=49 也不可用 -> 抵达 priority=100 层，同层内 third_party_first 优先走 3P
    rig.st.scheduler.report_failure("agy-p49", UpstreamErrorKind::TokenInvalid);
    let (s, b) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s, StatusCode::OK, "body={b}");
    assert!(b.contains("google-plan:dual-p100"), "expected priority=100 3P, got {b}");

    // 5) priority=100 3P 遇 429 -> 回落同层 priority=100 AGY
    rig.tp.push_error(
        "dual-p100",
        UpstreamError::new(UpstreamErrorKind::RateLimited, "429")
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    let (s, b) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s, StatusCode::OK, "body={b}");
    assert!(b.contains("agy:dual-p100"), "expected fallback to priority=100 AGY, got {b}");

    // 6) 组内 GroupView 优先级覆盖：把 dual-p100 在组 "vip" 里提到 rank 0、agy-p0 放到 rank 100
    rig.st.scheduler.reset_account("agy-p0");
    rig.st.third_party_state().unwrap().scheduler.reset_account("dual-p100");
    rig.st.group_views.write().insert(
        "vip".into(),
        scheduler::GroupView::new(
            "vip",
            HashMap::from([("dual-p100".into(), 0), ("agy-p0".into(), 100)]),
        ),
    );
    let mut headers = HeaderMap::new();
    headers.insert(crate::GROUP_HEADER, "vip".parse().unwrap());
    let body = serde_json::json!({
        "model": "gemini-4-neon",
        "max_tokens": 32,
        "stream": false,
        "messages": [{"role": "user", "content": "vip group check"}],
    });
    let resp = handle_chat(rig.st.clone(), headers, body, Wire::Anthropic).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let txt = String::from_utf8_lossy(
        &axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap(),
    )
    .to_string();
    assert!(
        txt.contains("google-plan:dual-p100"),
        "GroupView 将 dual-p100 置为 rank 0 时必须优先于 rank 100 的 agy-p0, got {txt}"
    );
}

/// #60-1b：priority=0 双通道账号（同时有 3P 与 AGY）在 3P 失败后，
/// 必须先尝试同层 priority=0 的 AGY，全部用尽后才顺延到 priority=100 的 3P。
#[tokio::test]
async fn dual_lane_same_tier_tries_own_3p_then_own_agy_before_lower_tier_3p() {
    let mut extra_p0 = vec![("priority", serde_json::json!(0))];
    bind_3p(&mut extra_p0);
    let dual_p0 = make_agy_account("dual-p0", &extra_p0);

    let mut extra_p100 = vec![
        ("priority", serde_json::json!(100)),
        ("agy_disabled", serde_json::json!(true)),
    ];
    bind_3p(&mut extra_p100);
    let tp_p100 = make_agy_account("tp-p100", &extra_p100);

    let rig = build_dual_rig(
        vec![dual_p0, tp_p100],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );

    // 1) 正常：选 priority=0 的 3P
    let (s1, b1) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s1, StatusCode::OK);
    assert!(b1.contains("google-plan:dual-p0"), "got {b1}");

    // 2) priority=0 的 3P 失败：先走同层 priority=0 的 AGY，而不是跳去 priority=100 的 3P
    rig.tp.push_error(
        "dual-p0",
        UpstreamError::new(UpstreamErrorKind::ServerError, "502")
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    let (s2, b2) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s2, StatusCode::OK);
    assert!(
        b2.contains("agy:dual-p0"),
        "priority=0 3P 失败后必须先走同层 priority=0 AGY，而非直接跳到 priority=100 3P, got {b2}"
    );

    // 3) priority=0 的 3P 与 AGY 均失败 -> 顺延到 priority=100 的 3P
    rig.tp.push_error(
        "dual-p0",
        UpstreamError::new(UpstreamErrorKind::ServerError, "502")
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    rig.agy.push_error(
        "dual-p0",
        UpstreamError::new(UpstreamErrorKind::ServerError, "502")
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    let (s3, b3) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s3, StatusCode::OK);
    assert!(b3.contains("google-plan:tp-p100"), "got {b3}");
}

/// #60-1c：`affinity_migrate_up=false` 时，已在 priority=100 3P 建立会话亲和的进行中对话，
/// 即使 priority=0 AGY 随后恢复健康，仍保持在原 priority=100 3P 热号上（保缓存）；
/// 新对话则严格命中 priority=0 AGY；开启 `affinity_migrate_up=true` 后才允许上迁。
#[tokio::test]
async fn dual_lane_affinity_migrate_up_false_preserves_ongoing_tier100_session() {
    struct ConvKeyMock {
        inner: DualMockProvider,
    }
    #[async_trait::async_trait]
    impl Provider for ConvKeyMock {
        fn family(&self) -> &'static str {
            self.inner.family()
        }
        fn account_schema(&self) -> &'static [gw_core::account::FieldSpec] {
            self.inner.account_schema()
        }
        fn affinity_key(&self, req: &ChatRequest) -> Option<String> {
            req.body
                .get("messages")
                .and_then(|m| m.as_array())
                .and_then(|arr| arr.first())
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str())
                .map(|s| s.to_string())
        }
        fn account_routable(&self, a: &Account) -> bool {
            self.inner.account_routable(a)
        }
        fn account_supports_model(&self, a: &Account, m: &str) -> bool {
            self.inner.account_supports_model(a, m)
        }
        async fn list_models(&self) -> Result<Vec<gw_core::model::ModelInfo>, UpstreamError> {
            self.inner.list_models().await
        }
        async fn chat(
            &self,
            req: ChatRequest,
            ctx: &CallCtx,
        ) -> Result<gw_core::provider::ChatStream, UpstreamError> {
            self.inner.chat(req, ctx).await
        }
        async fn refresh_auth(&self, a: &Account) -> Result<Account, UpstreamError> {
            self.inner.refresh_auth(a).await
        }
    }

    let agy_p0 = make_agy_account("agy-p0", &[("priority", serde_json::json!(0))]);
    let mut extra_p100 = vec![("priority", serde_json::json!(100))];
    bind_3p(&mut extra_p100);
    let dual_p100 = make_agy_account("dual-p100", &extra_p100);
    let tp_p100 = gw_core::account::project_google_plan_account(&dual_p100).unwrap();

    let agy_mock = Arc::new(ConvKeyMock {
        inner: DualMockProvider::new("agy"),
    });
    let tp_mock = Arc::new(ConvKeyMock {
        inner: DualMockProvider::new("google-plan"),
    });
    let shared_limits = Arc::new(scheduler::SharedLaneLimits::default());
    let shared_policy = Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy {
        enabled: true,
        priority: GlobalThirdPartyPriority::ThirdPartyFirst,
    }));
    let sched_cfg = gw_core::config::SchedulerConfig {
        affinity_migrate_up: false,
        ..Default::default()
    };
    let tp_st = Arc::new(WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "test".into(),
        group: "AGY".into(),
        provider: tp_mock.clone(),
        third_party: ThirdPartySlot::none(),
        extra_write_prefix: Some(GOOGLE_PLAN_EXTRA_PREFIX),
        third_party_policy: shared_policy.clone(),
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        scheduler: AccountScheduler::new(vec![Arc::new(tp_p100)], &sched_cfg)
            .with_shared_limits(shared_limits.clone())
            .with_google_plan_config(&fast_gp_test_config()),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink: None,
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: None,
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        _client: reqwest::Client::new(),
    });
    let st = Arc::new(WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "test".into(),
        group: "AGY".into(),
        provider: agy_mock.clone(),
        third_party: ThirdPartySlot::ready(tp_st.clone()),
        extra_write_prefix: None,
        third_party_policy: shared_policy,
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        scheduler: AccountScheduler::new(vec![Arc::new(agy_p0), Arc::new(dual_p100)], &sched_cfg)
            .with_shared_limits(shared_limits)
            .with_google_plan_config(&fast_gp_test_config()),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink: None,
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: None,
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        _client: reqwest::Client::new(),
    });

    let body_for = |conv: &str| {
        serde_json::json!({
            "model": "gemini-4-neon",
            "max_tokens": 32,
            "stream": false,
            "messages": [{"role": "user", "content": conv}],
        })
    };

    // Turn 1：Tier 0 AGY 暂时不可用 -> 会话 "warm-conv" 落在 Tier 100 3P (dual-p100)
    st.scheduler.report_failure("agy-p0", UpstreamErrorKind::TokenInvalid);
    let (s1, b1) = send_chat_body(&st, body_for("warm-conv"), Wire::Anthropic).await;
    assert_eq!(s1, StatusCode::OK);
    assert!(b1.contains("google-plan:dual-p100"), "got {b1}");

    // Tier 0 AGY 恢复健康
    st.scheduler.reset_account("agy-p0");

    // Turn 2（老会话 warm-conv，affinity_migrate_up=false）：保留原 Tier 100 3P 热号
    let (s2, b2) = send_chat_body(&st, body_for("warm-conv"), Wire::Anthropic).await;
    assert_eq!(s2, StatusCode::OK);
    assert!(
        b2.contains("google-plan:dual-p100"),
        "affinity_migrate_up=false 时老会话不得从 Tier 100 3P 撕走，got {b2}"
    );

    // 新会话 brand-new-conv：严格命中恢复后的 Tier 0 AGY
    let (s_new, b_new) = send_chat_body(&st, body_for("brand-new-conv"), Wire::Anthropic).await;
    assert_eq!(s_new, StatusCode::OK);
    assert!(
        b_new.contains("agy:agy-p0"),
        "新会话必须优先走 Tier 0 AGY，got {b_new}"
    );

    // 开启 affinity_migrate_up=true 后：Turn 3 允许上迁到 Tier 0 AGY
    let up_cfg = gw_core::config::SchedulerConfig {
        affinity_migrate_up: true,
        ..Default::default()
    };
    st.scheduler.update_tuning(&up_cfg);
    tp_st.scheduler.update_tuning(&up_cfg);
    let (s3, b3) = send_chat_body(&st, body_for("warm-conv"), Wire::Anthropic).await;
    assert_eq!(s3, StatusCode::OK);
    assert!(
        b3.contains("agy:agy-p0"),
        "affinity_migrate_up=true 时应上迁至 Tier 0 AGY，got {b3}"
    );
}

/// #60-4：`startup::inject_google_plan_sig_secret` 从 SQLite 持久化加载 `google_plan_sig_secret`，
/// 两个独立的 `GooglePlanProvider` 实例（模拟重启或独立+嵌入式共享 control.db）派生出完全相同的
/// AEAD `sig_key`，且 `Debug` 输出绝不泄露密钥明文。
#[test]
fn startup_inject_google_plan_sig_secret_persists_aead_key_across_restarts() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let mut cfg1 = serde_json::json!({"worker_egress": "direct"});
    let mut cfg2 = serde_json::json!({"worker_egress": "direct"});
    startup::inject_google_plan_sig_secret(&mut cfg1, Some(&store)).unwrap();
    startup::inject_google_plan_sig_secret(&mut cfg2, Some(&store)).unwrap();
    let raw_secret = cfg1
        .get("sig_secret")
        .and_then(|v| v.as_str())
        .expect("sig_secret injected")
        .to_string();
    assert!(!raw_secret.is_empty());
    assert_eq!(cfg1.get("sig_secret"), cfg2.get("sig_secret"));

    let gp1 = gw_google_plan::GooglePlanProvider::from_config_concrete(
        &cfg1,
        reqwest::Client::new(),
    )
    .unwrap();
    let gp2 = gw_google_plan::GooglePlanProvider::from_config_concrete(
        &cfg2,
        reqwest::Client::new(),
    )
    .unwrap();

    let acc = Account {
        account_id: "gp-restart".into(),
        provider: "google-plan".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: BTreeMap::from([("sub".into(), serde_json::json!("sub-abc"))]),
    };
    let k1 = gp1.sig_key_for_account(&acc, "gemini-4-neon").unwrap();
    let k2 = gp2.sig_key_for_account(&acc, "gemini-4-neon").unwrap();
    assert_eq!(k1, k2, "模拟重启后两个独立 provider 必须派生一致的 AEAD sig_key");
    assert!(
        !format!("{gp1:?}").contains(&raw_secret),
        "GooglePlanProvider Debug 不得泄露持久化 sig_secret 明文"
    );
}

/// Delta H1：`affinity_migrate_up=false` 时，热会话提权只能尝试原亲和主号本身（primary-only），
/// 一旦该主号并发满/失败，必须立即回退到恢复后的高优层（Tier 0 AGY），绝不得选到同低优层（Tier 100）的其它无关备号。
#[tokio::test]
async fn delta_h1_warm_promotion_is_primary_only_and_falls_back_to_tier0_not_tier100_peer() {
    struct ConvKeyMock {
        inner: DualMockProvider,
    }
    #[async_trait::async_trait]
    impl Provider for ConvKeyMock {
        fn family(&self) -> &'static str {
            self.inner.family()
        }
        fn account_schema(&self) -> &'static [gw_core::account::FieldSpec] {
            self.inner.account_schema()
        }
        fn affinity_key(&self, req: &ChatRequest) -> Option<String> {
            req.body
                .get("messages")
                .and_then(|m| m.as_array())
                .and_then(|arr| arr.first())
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str())
                .map(|s| s.to_string())
        }
        fn account_routable(&self, a: &Account) -> bool {
            self.inner.account_routable(a)
        }
        fn account_supports_model(&self, a: &Account, m: &str) -> bool {
            self.inner.account_supports_model(a, m)
        }
        async fn list_models(&self) -> Result<Vec<gw_core::model::ModelInfo>, UpstreamError> {
            self.inner.list_models().await
        }
        async fn chat(
            &self,
            req: ChatRequest,
            ctx: &CallCtx,
        ) -> Result<gw_core::provider::ChatStream, UpstreamError> {
            self.inner.chat(req, ctx).await
        }
        async fn refresh_auth(&self, a: &Account) -> Result<Account, UpstreamError> {
            self.inner.refresh_auth(a).await
        }
    }

    let agy_p0 = make_agy_account("agy-p0", &[("priority", serde_json::json!(0))]);
    let mut extra_b = vec![
        ("priority", serde_json::json!(100)),
        ("agy_disabled", serde_json::json!(true)),
    ];
    bind_3p(&mut extra_b);
    let mut tp_b = make_agy_account("tp-p100-b", &extra_b);
    tp_b.max_concurrency = 1;
    let mut extra_c = vec![
        ("priority", serde_json::json!(100)),
        ("agy_disabled", serde_json::json!(true)),
    ];
    bind_3p(&mut extra_c);
    let mut tp_c = make_agy_account("tp-p100-c", &extra_c);
    tp_c.max_concurrency = 1;

    let proj_b = gw_core::account::project_google_plan_account(&tp_b).unwrap();
    let proj_c = gw_core::account::project_google_plan_account(&tp_c).unwrap();

    let agy_mock = Arc::new(ConvKeyMock {
        inner: DualMockProvider::new("agy"),
    });
    let tp_mock = Arc::new(ConvKeyMock {
        inner: DualMockProvider::new("google-plan"),
    });
    let shared_limits = Arc::new(scheduler::SharedLaneLimits::default());
    let shared_policy = Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy {
        enabled: true,
        priority: GlobalThirdPartyPriority::ThirdPartyFirst,
    }));
    let sched_cfg = gw_core::config::SchedulerConfig {
        affinity_migrate_up: false,
        ..Default::default()
    };
    let tp_st = Arc::new(WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "test".into(),
        group: "AGY".into(),
        provider: tp_mock.clone(),
        third_party: ThirdPartySlot::none(),
        extra_write_prefix: Some(GOOGLE_PLAN_EXTRA_PREFIX),
        third_party_policy: shared_policy.clone(),
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        scheduler: AccountScheduler::new(vec![Arc::new(proj_b), Arc::new(proj_c)], &sched_cfg)
            .with_shared_limits(shared_limits.clone())
            .with_google_plan_config(&fast_gp_test_config()),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink: None,
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: None,
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        _client: reqwest::Client::new(),
    });
    let st = Arc::new(WorkerState {
        breaker: None,
        instance: 7,
        egress_desc: "test".into(),
        group: "AGY".into(),
        provider: agy_mock.clone(),
        third_party: ThirdPartySlot::ready(tp_st.clone()),
        extra_write_prefix: None,
        third_party_policy: shared_policy,
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: gw_core::config::DEFAULT_MAX_REQUEST_BODY_BYTES,
        scheduler: AccountScheduler::new(vec![Arc::new(agy_p0), Arc::new(tp_b), Arc::new(tp_c)], &sched_cfg)
            .with_shared_limits(shared_limits)
            .with_google_plan_config(&fast_gp_test_config()),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink: None,
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: None,
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(4)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        _client: reqwest::Client::new(),
    });

    let body = serde_json::json!({
        "model": "gemini-4-neon",
        "max_tokens": 32,
        "stream": false,
        "messages": [{"role": "user", "content": "conv-h1"}],
    });

    // Turn 1：Tier 0 AGY 暂时不可用 -> 会话钉在 Tier 100 某个 3P 账号 primary_b
    st.scheduler.report_failure("agy-p0", UpstreamErrorKind::TokenInvalid);
    let (s1, b1) = send_chat_body(&st, body.clone(), Wire::Anthropic).await;
    assert_eq!(s1, StatusCode::OK);
    let primary_b = if b1.contains("google-plan:tp-p100-b") {
        "tp-p100-b"
    } else if b1.contains("google-plan:tp-p100-c") {
        "tp-p100-c"
    } else {
        panic!("expected tier-100 3P account, got {b1}");
    };

    // Tier 0 AGY 恢复健康，且 primary_b 占满并发
    st.scheduler.reset_account("agy-p0");
    let _hold_primary = tp_st
        .scheduler
        .acquire_with_hints(
            None,
            &scheduler::PickHints::default(),
            |a| a.account_id == primary_b,
            None,
            false,
            Some(std::time::Instant::now()),
        )
        .await
        .unwrap();

    // Turn 2：提权 pass 只尝试 primary_b；primary_b 满并发后必须回退到 Tier 0 AGY，绝不落入同层 Tier 100 另一备号
    let (s2, b2) = send_chat_body(&st, body, Wire::Anthropic).await;
    assert_eq!(s2, StatusCode::OK);
    assert!(
        b2.contains("agy:agy-p0"),
        "主号 {primary_b} 满并发时必须回退至 Tier 0 agy-p0，不得跨选同层 Tier 100 无关备号，got {b2}"
    );
}

/// Delta H2：多优先级层分 pass 后，请求级 `max_switch_attempts` 必须跨层累计生效，
/// 不得每进一层重新清零重试上限，防毒请求沿优先级阶梯逐个打爆全池。
#[tokio::test]
async fn delta_h2_per_tier_passes_enforce_cumulative_max_switch_attempts() {
    let agy_p0 = make_agy_account("agy-p0", &[("priority", serde_json::json!(0))]);
    let agy_p1 = make_agy_account("agy-p1", &[("priority", serde_json::json!(1))]);
    let agy_p49 = make_agy_account("agy-p49", &[("priority", serde_json::json!(49))]);
    let mut extra_p100 = vec![("priority", serde_json::json!(100))];
    bind_3p(&mut extra_p100);
    let dual_p100 = make_agy_account("dual-p100", &extra_p100);

    let rig = build_dual_rig(
        vec![agy_p0, agy_p1, agy_p49, dual_p100],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::AgyFirst,
        },
        gw_core::config::SchedulerConfig {
            max_switch_attempts: 2,
                ..Default::default()
        },
    );

    for id in ["agy-p0", "agy-p1", "agy-p49", "dual-p100"] {
        rig.agy.push_error(
            id,
            UpstreamError::new(UpstreamErrorKind::ServerError, "502")
                .with_delivery(RequestDelivery::NotSubmitted),
        );
    }
    rig.tp.push_error(
        "dual-p100",
        UpstreamError::new(UpstreamErrorKind::ServerError, "502")
            .with_delivery(RequestDelivery::NotSubmitted),
    );

    let (status, _) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let agy_calls: Vec<String> = rig.agy.take_calls().into_iter().map(|(id, _)| id).collect();
    let tp_calls = rig.tp.take_calls();
    assert_eq!(
        agy_calls,
        vec!["agy-p0".to_string(), "agy-p1".to_string()],
        "max_switch_attempts=2 必须跨层累计封顶，绝不得继续打 agy-p49/dual-p100"
    );
    assert!(
        tp_calls.is_empty(),
        "触及累计 max_switch_attempts=2 后不得继续尝试低优层 3P，got {tp_calls:?}"
    );
}

/// Delta H3：当 Tier 0 账号因连续失败被禁用（`TooManyFailures`）且 Tier 100 仍有健康账号时，
/// Tier 0 分层 pass 绝不得通过局部 `supports` 触发全池自愈把坏号复活。
#[tokio::test]
async fn delta_h3_tier0_too_many_failures_does_not_revive_when_tier100_is_healthy() {
    let agy_p0 = make_agy_account("agy-p0", &[("priority", serde_json::json!(0))]);
    let mut extra_p100 = vec![("priority", serde_json::json!(100))];
    bind_3p(&mut extra_p100);
    let dual_p100 = make_agy_account("dual-p100", &extra_p100);

    let rig = build_dual_rig(
        vec![agy_p0, dual_p100],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::AgyFirst,
        },
        gw_core::config::SchedulerConfig {
            max_failures: 1,
                ..Default::default()
        },
    );

    rig.st
        .scheduler
        .report_failure("agy-p0", UpstreamErrorKind::ServerError);
    assert!(
        rig.st.scheduler.is_disabled("agy-p0"),
        "precondition: agy-p0 should be disabled via TooManyFailures"
    );

    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("agy:dual-p100"),
        "应直接落到健康 Tier 100 账号 dual-p100，got {body}"
    );
    assert!(
        rig.st.scheduler.is_disabled("agy-p0"),
        "分层选号不得在其它层健康时自愈复活 Tier 0 的 TooManyFailures 故障号"
    );
    let agy_calls: Vec<String> = rig.agy.take_calls().into_iter().map(|(id, _)| id).collect();
    assert_eq!(agy_calls, vec!["dual-p100".to_string()]);
}

/// Delta M3：非预留只读就绪探测 `lane_has_immediately_healthy_candidates` 必须过滤
/// 并发满、RPM 满与运行时 `is_model_unavailable` 的账号。
#[tokio::test]
async fn delta_m3_immediately_healthy_probe_rejects_saturated_rpm_and_unavailable_accounts() {
    let mut acc = make_agy_account(
        "agy-probe",
        &[("priority", serde_json::json!(0)), ("rpm_limit", serde_json::json!(2))],
    );
    acc.max_concurrency = 1;
    let rig = build_dual_rig(
        vec![acc],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::AgyFirst,
        },
        gw_core::config::SchedulerConfig {
                ..Default::default()
        },
    );
    let filter = chat::PriorityFilter::Matches(GlobalThirdPartyPriority::AgyFirst);

    assert!(chat::lane_has_immediately_healthy_candidates(
        &rig.st,
        filter,
        GlobalThirdPartyPriority::AgyFirst,
        None,
        None,
        "gemini-4-neon",
    ));

    // 1) 占满并发 -> 立刻探测应为 false
    let hold = rig
        .st
        .scheduler
        .acquire_with_hints(
            None,
            &scheduler::PickHints::default(),
            |_| true,
            None,
            false,
            Some(std::time::Instant::now()),
        )
        .await
        .unwrap();
    assert!(!chat::lane_has_immediately_healthy_candidates(
        &rig.st,
        filter,
        GlobalThirdPartyPriority::AgyFirst,
        None,
        None,
        "gemini-4-neon",
    ));
    drop(hold);
    assert!(chat::lane_has_immediately_healthy_candidates(
        &rig.st,
        filter,
        GlobalThirdPartyPriority::AgyFirst,
        None,
        None,
        "gemini-4-neon",
    ));

    // 2) 运行时模型不可用 -> false
    rig.st
        .scheduler
        .mark_model_unavailable("agy-probe", "gemini-4-neon");
    assert!(!chat::lane_has_immediately_healthy_candidates(
        &rig.st,
        filter,
        GlobalThirdPartyPriority::AgyFirst,
        None,
        None,
        "gemini-4-neon",
    ));
    rig.st.scheduler.reset_account("agy-probe");
    assert!(chat::lane_has_immediately_healthy_candidates(
        &rig.st,
        filter,
        GlobalThirdPartyPriority::AgyFirst,
        None,
        None,
        "gemini-4-neon",
    ));

    // 3) 吃满 RPM -> false
    assert!(rig.st.scheduler.note_upstream_call("agy-probe", None));
    assert!(!chat::lane_has_immediately_healthy_candidates(
        &rig.st,
        filter,
        GlobalThirdPartyPriority::AgyFirst,
        None,
        None,
        "gemini-4-neon",
    ));
}

/// Delta M6：Tier 0 3P 触发通道级 `GuardBlocked` 后，必须直接跳过后续所有低优层 3P pass
/// 并立即回退至 AGY，绝不再碰低优层 3P 账号。
#[tokio::test]
async fn delta_m6_tp_guard_blocked_in_tier0_skips_lower_tier_3p_passes() {
    let mut extra_tp0 = vec![
        ("priority", serde_json::json!(0)),
        ("agy_disabled", serde_json::json!(true)),
    ];
    bind_3p(&mut extra_tp0);
    let tp_p0 = make_agy_account("tp-p0", &extra_tp0);

    let mut extra_tp100 = vec![
        ("priority", serde_json::json!(100)),
        ("agy_disabled", serde_json::json!(true)),
    ];
    bind_3p(&mut extra_tp100);
    let tp_p100 = make_agy_account("tp-p100", &extra_tp100);

    let agy_p100 = make_agy_account("agy-p100", &[("priority", serde_json::json!(100))]);

    let rig = build_dual_rig(
        vec![tp_p0, tp_p100, agy_p100],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        gw_core::config::SchedulerConfig {
                ..Default::default()
        },
    );

    rig.tp.push_error(
        "tp-p0",
        UpstreamError::new(
            UpstreamErrorKind::GuardBlocked,
            "guard_blocked: scope=google_plan code=dpop_required",
        )
        .with_delivery(RequestDelivery::NotSubmitted),
    );

    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("agy:agy-p100"), "got {body}");
    let tp_calls: Vec<String> = rig.tp.take_calls().into_iter().map(|(id, _)| id).collect();
    assert_eq!(
        tp_calls,
        vec!["tp-p0".to_string()],
        "3P 触发通道级 GuardBlocked 后必须跳过低优层 tp-p100，got {tp_calls:?}"
    );
}

/// Delta M7：单号 3P 层失败跨层落入下一层时，`replay_backoff` 只应执行一次，
/// 绝不得在 pass 内睡一次、外层 fallthrough 再睡第二次。
#[tokio::test]
async fn delta_m7_single_account_gp_tier_fallthrough_applies_replay_backoff_once() {
    let mut extra_tp0 = vec![
        ("priority", serde_json::json!(0)),
        ("agy_disabled", serde_json::json!(true)),
    ];
    bind_3p(&mut extra_tp0);
    let tp_p0 = make_agy_account("tp-p0", &extra_tp0);

    let mut extra_tp100 = vec![
        ("priority", serde_json::json!(100)),
        ("agy_disabled", serde_json::json!(true)),
    ];
    bind_3p(&mut extra_tp100);
    let tp_p100 = make_agy_account("tp-p100", &extra_tp100);

    let rig = build_dual_rig(
        vec![tp_p0, tp_p100],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        gw_core::config::SchedulerConfig {
                ..Default::default()
        },
    );
    let mut gp_cfg = fast_gp_test_config();
    gp_cfg.replay_backoff_min_ms = 120;
    gp_cfg.replay_backoff_max_ms = 120;
    rig.st
        .third_party_state()
        .unwrap()
        .scheduler
        .update_google_plan_config(&gp_cfg);

    rig.tp.push_error(
        "tp-p0",
        UpstreamError::new(UpstreamErrorKind::ServerError, "502")
            .with_delivery(RequestDelivery::NotSubmitted),
    );

    let t0 = std::time::Instant::now();
    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    let elapsed = t0.elapsed();
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("google-plan:tp-p100"), "got {body}");
    assert!(
        elapsed >= std::time::Duration::from_millis(100)
            && elapsed < std::time::Duration::from_millis(220),
        "单号 3P 跨层切换应且仅应执行一次 ~120ms replay_backoff，实际 elapsed={elapsed:?}"
    );
}

/// Delta M8：高优层因 RPM 满返回 `AllRpmLimited` (429) 后，低优层因运行时
/// `is_model_unavailable` 返回 `NoModelSupport` (400)，最终不得覆盖高优层的容量类 429。
#[tokio::test]
async fn delta_m8_lower_tier_model_unavailable_does_not_overwrite_higher_tier_rpm_limit_with_400() {
    let agy_p0 = make_agy_account(
        "agy-p0",
        &[("priority", serde_json::json!(0)), ("rpm_limit", serde_json::json!(1))],
    );
    let mut extra_p100 = vec![("priority", serde_json::json!(100))];
    bind_3p(&mut extra_p100);
    let dual_p100 = make_agy_account("dual-p100", &extra_p100);

    let rig = build_dual_rig(
        vec![agy_p0, dual_p100],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::AgyFirst,
        },
        gw_core::config::SchedulerConfig {
                ..Default::default()
        },
    );

    assert!(rig.st.scheduler.note_upstream_call("agy-p0", None));
    rig.st
        .scheduler
        .mark_model_unavailable("dual-p100", "gemini-4-neon");
    rig.st
        .third_party_state()
        .unwrap()
        .scheduler
        .mark_model_unavailable("dual-p100", "gemini-4-neon");

    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "高优层 AllRpmLimited(429) 不得被低优层 NoModelSupport(400) 覆盖，got {status} {body}"
    );
}

/// 回归：3P 月度共享额度耗尽且上游无重置时间时，仅将 3P 通道标记为 `quota_exhausted`
/// （绝不伪造 `quota_window` 定时冷却，绝不影响同号 AGY 主通道健康度或配额窗口），
/// 并自动无缝回落到同号 AGY 通道完成请求。
#[tokio::test]
async fn monthly_3p_quota_exhausted_without_reset_time_disables_only_3p_not_agy() {
    let mut extra = vec![];
    bind_3p(&mut extra);
    let rig = build_dual_rig(
        vec![make_agy_account("acc-monthly-3p", &extra)],
        ThirdPartyPolicy {
            enabled: true,
            priority: GlobalThirdPartyPriority::ThirdPartyFirst,
        },
        Default::default(),
    );

    let err = gw_google_plan::error::classify_http_error(
        429,
        &reqwest::header::HeaderMap::new(),
        r#"{"error":{"code":429,"message":"You've reached your monthly Google AI Ultra allowance in third-party apps. Switch to a Gemini API key (https://aistudio.google.com/apikey) or wait for it to reset."}}"#,
        RequestDelivery::NotSubmitted,
    );
    assert_eq!(err.kind, UpstreamErrorKind::QuotaExhausted);
    assert_eq!(err.quota_resets_at, None);
    rig.tp.push_error("acc-monthly-3p", err);

    let (status, body) = send_chat(&rig.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK, "3P 月度耗尽应无缝回落同号 AGY: {body}");
    assert!(body.contains("agy:acc-monthly-3p"), "got {body}");

    let resp = control::health(State(rig.st.clone())).await.into_response();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let health: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let acc = health["accounts_status"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["account_id"] == "acc-monthly-3p")
        .unwrap();

    // AGY 主通道完全不受影响
    assert_eq!(acc["disabled"], false);
    assert_eq!(acc["reason"], "");
    assert_eq!(acc["cooldown_remaining_secs"], 0);
    assert!(!rig.st.scheduler.is_disabled("acc-monthly-3p"));

    // 3P 通道进入 quota_exhausted（不是 quota_window，无虚假冷却倒计时）
    let gp = &acc["google_plan"];
    assert_eq!(gp["disabled"], true);
    assert_eq!(gp["reason"], "quota_exhausted");
    assert_eq!(gp["cooldown_remaining_secs"], 0);
}

/// 回归（PR #3 必修项 #1）：滚动轮换 `refresh_token` 的刷新必须在主路径、403 同号重试
/// 及同号并发在途请求上全部同号成功、绝不中止当前租约或强制换号；同时外部 `sync_accounts`
/// 换根凭据仍会推进 `root_cred_gen` 并中止旧租约。
#[tokio::test]
async fn rolling_rt_refresh_succeeds_same_account_without_switch_in_primary_403_and_concurrent() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let prov = Arc::new(DualMockProvider::new("kiro"));
    let initial_extra = serde_json::json!({
        "refresh_token": "rt-initial",
        "access_token": "at-expired",
        "expires_at": "2020-01-01T00:00:00Z"
    });
    store
        .create_account("kiro-only", "G0", "kiro", 2, &initial_extra.to_string())
        .unwrap();
    let acc = Arc::new(Account {
        account_id: "kiro-only".into(),
        provider: "kiro".into(),
        max_concurrency: 2,
        disabled: false,
        created_at: 0,
        extra: serde_json::from_value(initial_extra).unwrap(),
    });
    let st = Arc::new(WorkerState {
        instance: 91,
        egress_desc: "direct".into(),
        group: "G0".into(),
        provider: prov.clone(),
        breaker: None,
        third_party: ThirdPartySlot::none(),
        extra_write_prefix: None,
        third_party_policy: Arc::new(parking_lot::RwLock::new(enabled_tp_policy())),
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        max_body_bytes: 1024 * 1024,
        scheduler: AccountScheduler::new(vec![acc], &gw_core::config::SchedulerConfig::default()),
        refresh_locks: parking_lot::Mutex::new(HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
        usage_sink: None,
        pending_writes: PendingWrites::new(),
        refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
        store: Some(store.clone()),
        quota_cache: parking_lot::Mutex::new(HashMap::new()),
        quota_inflight: parking_lot::Mutex::new(HashSet::new()),
        quota_sem: Arc::new(tokio::sync::Semaphore::new(QUOTA_MAX_CONCURRENCY)),
        sync_lock: tokio::sync::Mutex::new(()),
        group_views: Arc::new(parking_lot::RwLock::new(HashMap::new())),
        _client: reqwest::Client::new(),
    });

    let root_gen_0 = st.scheduler.credential_gen("kiro-only").unwrap();
    let at_gen_0 = st.scheduler.at_gen("kiro-only").unwrap();

    // 1) 单号组主路径：过期 AT 触发刷新并轮换 RT（rt-initial -> kiro-rt-1）。
    //    若刷新误推进 root_cred_gen，单号组无第二号可换，必然直接返回 502。
    let (status1, body1) = send_chat(&st, "claude-sonnet-4-5", Wire::Anthropic).await;
    assert_eq!(status1, StatusCode::OK, "单号滚动 RT 主路径必须同号成功: {body1}");
    assert!(body1.contains("kiro:kiro-only"), "{body1}");
    assert_eq!(prov.refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(prov.take_calls(), vec![("kiro-only".into(), "claude-sonnet-4-5".into())]);
    assert_eq!(
        st.scheduler.credential_gen("kiro-only").unwrap(),
        root_gen_0,
        "自身刷新轮换 RT 不得推进 root_cred_gen"
    );
    assert_ne!(
        st.scheduler.at_gen("kiro-only").unwrap(),
        at_gen_0,
        "自身刷新轮换 RT 必须推进 at_gen"
    );

    // 2) 同号 403/401 拒绝后 refresh_after_rejection_with_gens 轮换 RT（kiro-rt-1 -> kiro-rt-2），
    //    必须同号重试成功、绝不换号或 502。
    prov.push_error(
        "kiro-only",
        UpstreamError::new(UpstreamErrorKind::TokenInvalid, "401 expired")
            .with_status(401)
            .with_delivery(RequestDelivery::NotSubmitted),
    );
    let (status2, body2) = send_chat(&st, "claude-sonnet-4-5", Wire::Anthropic).await;
    assert_eq!(status2, StatusCode::OK, "401 同号轮换 RT 重试必须成功: {body2}");
    assert!(body2.contains("kiro:kiro-only"), "{body2}");
    assert_eq!(prov.refresh_calls.load(Ordering::SeqCst), 2);
    assert_eq!(prov.take_calls().len(), 2, "同号首调 401 + 同号重试共 2 次");
    assert_eq!(
        st.scheduler.credential_gen("kiro-only").unwrap(),
        root_gen_0,
        "401 轮换 RT 重试仍不得推进 root_cred_gen"
    );

    // 3) 并发在途租约 B 持有旧快照（kiro-rt-2 / kiro-at-2 / root_gen_0），
    //    在租约 A 刚把 RT 轮换到 kiro-rt-3 后，租约 B 走 refresh_after_rejection_with_gens
    //    必须平滑采纳最新令牌并保持同租约有效，绝不误判为根凭据外部变更而中止。
    let stale_in_flight_b = st.scheduler.account("kiro-only").unwrap();
    let (_, rg_after_a, at_after_a) = st
        .force_refresh_with_gens(stale_in_flight_b.clone())
        .await
        .unwrap();
    assert_eq!(rg_after_a, root_gen_0);
    let (adopted_b, rg_b, at_b) = st
        .refresh_after_rejection_with_gens(
            stale_in_flight_b.clone(),
            stale_in_flight_b.extra_str("access_token"),
            root_gen_0,
        )
        .await
        .expect("同号滚动 RT 轮换后的并发在途租约不得被误中止");
    assert_eq!(rg_b, root_gen_0);
    assert_eq!(at_b, at_after_a);
    assert_eq!(adopted_b.extra_str("refresh_token"), Some("kiro-rt-3"));

    // 4) 外部 sync_accounts 更换 RT 仍必须推进 root_cred_gen 并中止旧租约
    let mut external_acc = (*adopted_b).clone();
    external_acc
        .extra
        .insert("refresh_token".into(), serde_json::json!("rt-external-admin"));
    st.scheduler.sync_accounts(vec![Arc::new(external_acc)]);
    let err = st
        .refresh_after_rejection_with_gens(adopted_b, Some("kiro-at-3"), root_gen_0)
        .await
        .expect_err("外部 sync 更换根凭据必须中止旧租约");
    assert!(err.collateral_failure);
}

/// 回归（PR #3 必修项 #2）：3P 默认关闭，且即使全局开启，若本组没有可路由的已绑定 3P 账号，
/// `is_third_party_eligible` 必须返回 false，请求完整走旧 AGY 单通道（含外层熔断器与 conv_refusal）。
#[tokio::test]
async fn third_party_defaults_off_and_unbound_group_stays_on_legacy_single_lane() {
    assert!(
        !ThirdPartyPolicy::default().enabled,
        "ThirdPartyPolicy 默认必须关闭"
    );

    let mut bound_extra = vec![];
    bind_3p(&mut bound_extra);
    let bound_acc = make_agy_account("agy-with-3p", &bound_extra);
    let plain_acc = make_agy_account("agy-plain-only", &[]);

    // 1) 默认关闭：即使有已绑定 3P 号，is_third_party_eligible 仍为 false，不进 3P
    let rig_off = build_dual_rig(
        vec![bound_acc.clone()],
        ThirdPartyPolicy::default(),
        Default::default(),
    );
    let body = serde_json::json!({
        "model": "gemini-4-neon",
        "max_tokens": 32,
        "stream": false,
        "messages": [{"role": "user", "content": "hello"}],
    });
    assert!(
        !is_third_party_eligible(&rig_off.st, Wire::Anthropic, "gemini-4-neon", &body, None),
        "默认关闭时不得具备双通道资格"
    );
    let (s_off, b_off) = send_chat(&rig_off.st, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(s_off, StatusCode::OK, "{b_off}");
    assert!(b_off.contains("agy:agy-with-3p"));
    assert!(rig_off.tp.take_calls().is_empty(), "关闭时绝不触碰 3P");

    // 2) 开启总开关，但组 PLAIN_GRP 只有纯 AGY 号（无任何已绑定 3P 号），
    //    即使同 worker 另一组 BOUND_GRP 有绑定号，PLAIN_GRP 也必须完全走旧单通道（受外层熔断保护）。
    let rig_mixed = build_dual_rig(
        vec![bound_acc, plain_acc],
        enabled_tp_policy(),
        Default::default(),
    );
    rig_mixed.st.group_views.write().insert(
        "BOUND_GRP".into(),
        scheduler::GroupView::new("BOUND_GRP", HashMap::from([("agy-with-3p".into(), 100)])),
    );
    rig_mixed.st.group_views.write().insert(
        "PLAIN_GRP".into(),
        scheduler::GroupView::new("PLAIN_GRP", HashMap::from([("agy-plain-only".into(), 100)])),
    );
    let bound_view = rig_mixed.st.group_views.read().get("BOUND_GRP").cloned();
    let plain_view = rig_mixed.st.group_views.read().get("PLAIN_GRP").cloned();
    assert!(is_third_party_eligible(
        &rig_mixed.st,
        Wire::Anthropic,
        "gemini-4-neon",
        &body,
        bound_view.as_ref()
    ));
    assert!(
        !is_third_party_eligible(
            &rig_mixed.st,
            Wire::Anthropic,
            "gemini-4-neon",
            &body,
            plain_view.as_ref()
        ),
        "本组无已绑定 3P 号时必须走旧单通道路径"
    );

    let mut headers = HeaderMap::new();
    headers.insert(crate::GROUP_HEADER, "PLAIN_GRP".parse().unwrap());
    let resp = handle_chat(rig_mixed.st.clone(), headers, body.clone(), Wire::Anthropic).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("agy:agy-plain-only"), "{text}");
    assert!(rig_mixed.tp.take_calls().is_empty());

    // 3) 整池无任何已绑定 3P 号且开关打开时，同样不进双通道
    let rig_no_3p = build_dual_rig(
        vec![make_agy_account("agy-only", &[])],
        enabled_tp_policy(),
        Default::default(),
    );
    assert!(
        !is_third_party_eligible(&rig_no_3p.st, Wire::Anthropic, "gemini-4-neon", &body, None),
        "无已绑定 3P 号时全局开关打开也不得接管 AGY 主路径"
    );
}

/// 回归（PR #3 必修项 #3）：AGY worker 嵌入式 3P 仅在开关打开且存在绑定号时才构造，
/// 且构造失败（如非法 default_proxy）只降级关闭 3P、绝不阻断 AGY 主通道运行。
#[tokio::test]
async fn agy_embedded_third_party_lazy_and_degrades_gracefully_on_build_failure() {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    let agy_prov = Arc::new(DualMockProvider::new("agy"));
    let plain_acc = Arc::new(make_agy_account("agy-1", &[]));
    let mut bound_extra = vec![];
    bind_3p(&mut bound_extra);
    let bound_acc = Arc::new(make_agy_account("agy-2", &bound_extra));

    let make_agy_with_builder = |policy: ThirdPartyPolicy, base_provider_cfg: serde_json::Value| {
        let policy_arc = Arc::new(parking_lot::RwLock::new(policy));
        let views_arc = Arc::new(parking_lot::RwLock::new(HashMap::new()));
        let pending = PendingWrites::new();
        let builder = Arc::new(startup::EmbeddedThirdPartyBuilder::new_for_test(
            99,
            "AGY".into(),
            base_provider_cfg,
            std::env::temp_dir().join(format!("caio-lazy-tp-{}.db", uuid::Uuid::new_v4())),
            views_arc.clone(),
            policy_arc.clone(),
            pending.clone(),
            Some(store.clone()),
        ));
        Arc::new(WorkerState {
            instance: 99,
            egress_desc: "direct".into(),
            group: "AGY".into(),
            provider: agy_prov.clone(),
            breaker: None,
            third_party: ThirdPartySlot::lazy(builder),
            extra_write_prefix: None,
            third_party_policy: policy_arc,
            control_routes_enabled: true,
            settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
            max_body_bytes: 1024 * 1024,
            scheduler: AccountScheduler::new(
                vec![plain_acc.clone()],
                &gw_core::config::SchedulerConfig::default(),
            ),
            refresh_locks: parking_lot::Mutex::new(HashMap::new()),
            rejection_refresh_at: parking_lot::Mutex::new(HashMap::new()),
            usage_sink: None,
            pending_writes: pending,
            refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
            store: Some(store.clone()),
            quota_cache: parking_lot::Mutex::new(HashMap::new()),
            quota_inflight: parking_lot::Mutex::new(HashSet::new()),
            quota_sem: Arc::new(tokio::sync::Semaphore::new(QUOTA_MAX_CONCURRENCY)),
            sync_lock: tokio::sync::Mutex::new(()),
            group_views: views_arc,
            _client: reqwest::Client::new(),
        })
    };

    // 1) 开关关闭（默认）：即使有绑定号也不构造，也不对外宣告 google_plan_embedded
    let st_off = make_agy_with_builder(ThirdPartyPolicy::default(), serde_json::json!({}));
    assert!(st_off.ensure_embedded_third_party(&[bound_acc.clone()], true).is_none());
    assert!(!st_off.has_embedded_third_party_capability());

    // 2) 开关打开但无绑定号：require_bound=true 不构造，但对外宣告能力以便首次 OAuth 绑定
    let st_no_bound = make_agy_with_builder(enabled_tp_policy(), serde_json::json!({}));
    assert!(st_no_bound.ensure_embedded_third_party(&[plain_acc.clone()], true).is_none());
    assert!(st_no_bound.has_embedded_third_party_capability());

    // 3) 构造失败（非法代理协议）：降级返回 None，AGY 主通道照常返回 200
    let st_bad = make_agy_with_builder(
        enabled_tp_policy(),
        serde_json::json!({"default_proxy": "ftp://invalid-proxy:21"}),
    );
    assert!(
        st_bad.ensure_embedded_third_party(&[bound_acc.clone()], true).is_none(),
        "3P 构造失败必须降级为 None，不得影响 AGY worker"
    );
    let (status, body) = send_chat(&st_bad, "gemini-4-neon", Wire::Anthropic).await;
    assert_eq!(status, StatusCode::OK, "3P 降级后 AGY 主通道必须正常服务: {body}");
    assert!(body.contains("agy:agy-1"), "{body}");

    // 4) 配置正常且有绑定号：按需懒构造成功
    let st_ok = make_agy_with_builder(enabled_tp_policy(), serde_json::json!({}));
    assert!(st_ok.ensure_embedded_third_party(&[bound_acc], true).is_some());
    assert!(st_ok.third_party_state().is_some());
}
