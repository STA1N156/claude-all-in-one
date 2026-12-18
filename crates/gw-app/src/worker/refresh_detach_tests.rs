//! 凭证刷新不随调用方取消、停机会等它落库(2026-12-07 重启/取消丢凭据审查)。
//!
//! 场景:请求触发刷新,上游已签发新 token(含滚动的新 RT),但响应回来前客户端断开、
//! 请求 future 被 drop。旧实现里刷新内联在请求里,一起被 drop → 新 RT 丢失,库里只剩已被
//! 上游作废的旧 RT。现在刷新是按号共享的独立任务(`refresh_flight`),登记进刷新在途计数,
//! 调用方走了也会跑完落库;停机排空经 `refresh_flights.pending.wait_idle` 等它收尾。
//!
//! 用 Notify 显式同步「上游已开始处理」与「放行响应」,不靠 sleep 赌时序。

use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

/// refresh_auth:先报告「已开始」,再等测试放行,然后返回滚动后的新 AT/RT。
struct GatedRollingRefreshProvider {
    refresh_calls: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Provider for GatedRollingRefreshProvider {
    fn family(&self) -> &'static str {
        "kiro"
    }
    fn account_schema(&self) -> &'static [gw_core::account::FieldSpec] {
        &[]
    }
    async fn list_models(&self) -> Result<Vec<gw_core::model::ModelInfo>, UpstreamError> {
        Ok(vec![])
    }
    async fn chat(
        &self,
        _req: ChatRequest,
        _ctx: &CallCtx,
    ) -> Result<gw_core::provider::ChatStream, UpstreamError> {
        Err(UpstreamError::network("本测试不发对话"))
    }
    async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        self.release.notified().await;
        let mut refreshed = account.clone();
        refreshed.extra.insert("access_token".into(), serde_json::json!("at-new"));
        refreshed.extra.insert("refresh_token".into(), serde_json::json!("rt-new"));
        refreshed
            .extra
            .insert("expires_at".into(), serde_json::json!("2099-01-01T00:00:00Z"));
        Ok(refreshed)
    }
}

struct Harness {
    st: Arc<WorkerState>,
    store: Arc<SqliteStore>,
    refresh_calls: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

const OLD_EXTRA: &str =
    r#"{"access_token":"at-old","refresh_token":"rt-old","expires_at":"2020-01-01T00:00:00Z"}"#;

fn expired_account() -> Arc<Account> {
    let extra: BTreeMap<String, serde_json::Value> = serde_json::from_str(OLD_EXTRA).unwrap();
    Arc::new(Account {
        account_id: "acc-r".into(),
        provider: "kiro".into(),
        max_concurrency: 2,
        disabled: false,
        created_at: 0,
        extra,
    })
}

fn harness() -> Harness {
    let store = Arc::new(SqliteStore::open_in_memory().unwrap());
    store.create_account("acc-r", "G0", "kiro", 2, OLD_EXTRA).unwrap();
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let provider: Arc<dyn Provider> = Arc::new(GatedRollingRefreshProvider {
        refresh_calls: refresh_calls.clone(),
        started: started.clone(),
        release: release.clone(),
    });
    let st = Arc::new(WorkerState {
        instance: 0,
        egress_desc: String::new(),
        group: String::new(),
        provider,
        breaker: None,
        third_party: ThirdPartySlot::none(),
        extra_write_prefix: None,
        third_party_policy: Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy::default())),
        control_routes_enabled: true,
        settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
        scheduler: AccountScheduler::new(
            vec![expired_account()],
            &gw_core::config::SchedulerConfig::default(),
        ),
        refresh_locks: parking_lot::Mutex::new(std::collections::HashMap::new()),
        rejection_refresh_at: parking_lot::Mutex::new(std::collections::HashMap::new()),
        usage_sink: None,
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
    Harness { st, store, refresh_calls, started, release }
}

fn stored_extra(store: &SqliteStore) -> serde_json::Value {
    let row = store.get_account("acc-r").unwrap().unwrap();
    serde_json::from_str(&row.extra).unwrap()
}

fn assert_new_credentials_persisted(h: &Harness) {
    let row = stored_extra(&h.store);
    assert_eq!(row["refresh_token"], "rt-new", "新 RT 必须落库");
    assert_eq!(row["access_token"], "at-new");
    let live = h.st.scheduler.account("acc-r").unwrap();
    assert_eq!(live.extra_str("refresh_token"), Some("rt-new"), "内存里也换上新 RT");
    assert!(h.st.scheduler.dirty_accounts().is_empty(), "落库成功应清脏位");
}

#[tokio::test]
async fn 调用方中途取消_刷新照样完成_停机等待能等到它落库() {
    let h = harness();
    let st = h.st.clone();
    let caller = tokio::spawn(async move { st.ensure_credentialed(expired_account()).await });

    // 上游已开始处理(可能已签发),此时客户端断开。
    h.started.notified().await;
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    assert_eq!(stored_extra(&h.store)["refresh_token"], "rt-old", "此刻还没刷完");
    assert!(
        !h.st.refresh_flights.pending.wait_idle(std::time::Duration::ZERO).await,
        "刷新任务必须登记为在途,停机排空才会等它"
    );

    // 放行上游响应;停机路径用的就是这个等待。
    h.release.notify_one();
    assert!(
        h.st.refresh_flights.pending.wait_idle(std::time::Duration::from_secs(5)).await,
        "刷新任务收尾后在途计数应清零"
    );
    assert_new_credentials_persisted(&h);
    assert_eq!(h.refresh_calls.load(Ordering::SeqCst), 1);

    // 下一个请求直接用上新 token,不再打上游。
    let next = h.st.ensure_credentialed(expired_account()).await.unwrap();
    assert_eq!(next.extra_str("access_token"), Some("at-new"));
    assert_eq!(h.refresh_calls.load(Ordering::SeqCst), 1, "新 token 已新鲜,不再刷新");
}

#[tokio::test(start_paused = true)]
async fn 调用方等待超时先返回_不计账号失败_上游晚到的新rt仍落库() {
    let h = harness();

    // 上游一直不回;两个请求同时在等:都在 REFRESH_CALLER_WAIT 后拿到错误(暂停时钟自动
    // 快进),第二个加入同一个在途任务,不另起刷新。
    let (first, second) = tokio::join!(
        h.st.ensure_credentialed(expired_account()),
        h.st.ensure_credentialed(expired_account()),
    );
    for err in [first.unwrap_err(), second.unwrap_err()] {
        assert_eq!(err.kind, UpstreamErrorKind::Network);
        assert!(err.collateral_failure, "本地等待超时不是账号故障,调用方不得计入账号健康");
    }
    assert_eq!(stored_extra(&h.store)["refresh_token"], "rt-old");
    assert_eq!(h.st.refresh_flights.in_flight_accounts(), 1, "同号只有一个在途刷新任务");
    assert_eq!(h.refresh_calls.load(Ordering::SeqCst), 1, "只打一次上游");

    // 上游在调用方超时之后才回(新 RT 已签发):后台任务不得丢弃这份响应。
    h.release.notify_one();
    assert!(h.st.refresh_flights.pending.wait_idle(std::time::Duration::from_secs(5)).await);
    assert_new_credentials_persisted(&h);
    assert_eq!(h.st.refresh_flights.in_flight_accounts(), 0, "任务收尾后登记项清掉");
    let snap = h.st.scheduler.status_snapshot();
    let acc = snap.iter().find(|a| a.account_id == "acc-r").unwrap();
    assert!(!acc.disabled && acc.reason.is_empty(), "账号健康不受本地等待超时影响");
    assert_eq!(acc.failure_count, 0, "本地等待超时不计失败");
}

#[tokio::test(start_paused = true)]
async fn 上游永远不回_任务按总上限收尾_由任务自己上报一次失败() {
    let h = harness();
    let st = h.st.clone();
    let caller = tokio::spawn(async move { st.ensure_credentialed(expired_account()).await });
    h.started.notified().await;

    // 调用方在 60 秒按本地等待超时离开(连带失败,不计账号健康)。
    let caller_err = caller.await.unwrap().unwrap_err();
    assert!(caller_err.collateral_failure);
    let failures = |h: &Harness| {
        let snap = h.st.scheduler.status_snapshot();
        snap.iter().find(|a| a.account_id == "acc-r").unwrap().failure_count
    };
    assert_eq!(failures(&h), 0);

    // 不放行上游:任务必须在 REFRESH_TASK_HARD_TIMEOUT 内自己收尾,停机等待才有界;
    // 这是真实的上游故障,由任务自己上报一次(此时已没有调用方在看结果)。
    assert!(
        h.st
            .refresh_flights
            .pending
            .wait_idle(refresh_flight::REFRESH_TASK_HARD_TIMEOUT)
            .await,
        "刷新任务超过总上限仍未收尾"
    );
    assert_eq!(failures(&h), 1, "上游不回的真实故障要计一次");
    assert_eq!(stored_extra(&h.store)["refresh_token"], "rt-old", "没刷成就保持旧值");
    assert_eq!(h.st.refresh_flights.in_flight_accounts(), 0);
}

#[tokio::test]
async fn 停机封口后不再起新刷新_已在途的照样等到落库() {
    let h = harness();
    let st = h.st.clone();
    let in_flight = tokio::spawn(async move { st.ensure_credentialed(expired_account()).await });
    h.started.notified().await;

    // 停机:封口并等待;等待期间放行上游,在途刷新落库后等待返回。
    let flights = h.st.refresh_flights.clone();
    let waiter = tokio::spawn(async move {
        flights.close_and_wait(std::time::Duration::from_secs(5)).await
    });
    tokio::task::yield_now().await;
    h.release.notify_one();
    assert!(waiter.await.unwrap(), "封口后应等到在途刷新收尾");
    assert!(in_flight.await.unwrap().is_ok());
    assert_new_credentials_persisted(&h);

    // 封口后后台任务(如配额轮询)再要刷新别的号:不登记、不打上游、连带失败。
    let calls_before = h.refresh_calls.load(Ordering::SeqCst);
    let mut other = (*expired_account()).clone();
    other.account_id = "acc-other".into();
    let err = h.st.ensure_credentialed(Arc::new(other)).await.unwrap_err();
    assert!(err.collateral_failure);
    assert_eq!(h.refresh_calls.load(Ordering::SeqCst), calls_before, "封口后不得再打上游");
    assert_eq!(h.st.refresh_flights.in_flight_accounts(), 0);
}

#[tokio::test]
async fn 被拒token刷新后换成新token() {
    let h = harness();
    let releaser = async {
        h.started.notified().await;
        h.release.notify_one();
    };
    let (got, ()) = tokio::join!(
        h.st.refresh_after_rejection(expired_account(), Some("at-old")),
        releaser,
    );
    assert_eq!(got.unwrap().extra_str("access_token"), Some("at-new"));
    assert_eq!(h.refresh_calls.load(Ordering::SeqCst), 1);
    assert_new_credentials_persisted(&h);
}

#[tokio::test]
async fn 同号并发刷新仍只打一次上游() {
    let h = harness();
    let releaser = async {
        h.started.notified().await;
        h.release.notify_one();
    };
    let (a, b, ()) = tokio::join!(
        h.st.ensure_credentialed(expired_account()),
        h.st.ensure_credentialed(expired_account()),
        releaser,
    );
    assert_eq!(a.unwrap().extra_str("refresh_token"), Some("rt-new"));
    assert_eq!(b.unwrap().extra_str("refresh_token"), Some("rt-new"));
    assert_eq!(
        h.refresh_calls.load(Ordering::SeqCst),
        1,
        "独立任务里仍走单飞锁 + 锁内二次检查"
    );
    assert_new_credentials_persisted(&h);
}
