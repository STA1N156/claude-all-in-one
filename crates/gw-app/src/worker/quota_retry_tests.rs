use super::*;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

struct Mock {
    errors: parking_lot::Mutex<VecDeque<UpstreamError>>,
    calls: parking_lot::Mutex<Vec<(String, Instant)>>,
}

#[async_trait::async_trait]
impl Provider for Mock {
    fn family(&self) -> &'static str { "claude-dario" }
    fn account_schema(&self) -> &'static [gw_core::account::FieldSpec] { &[] }
    fn affinity_key(&self, _: &ChatRequest) -> Option<String> { Some("synthetic-session".into()) }
    async fn list_models(&self) -> Result<Vec<gw_core::model::ModelInfo>, UpstreamError> { Ok(vec![]) }
    async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> { Ok(account.clone()) }
    async fn chat(&self, _: ChatRequest, ctx: &CallCtx) -> Result<gw_core::provider::ChatStream, UpstreamError> {
        self.calls.lock().push((ctx.account.account_id.clone(), Instant::now()));
        if let Some(error) = self.errors.lock().pop_front() { return Err(error); }
        Ok(tests::text_reply_stream())
    }
}

fn quota(wait: Duration) -> UpstreamError {
    let mut error = UpstreamError::new(UpstreamErrorKind::QuotaExhausted, "synthetic quota window")
        .with_delivery(gw_core::error::RequestDelivery::NotSubmitted);
    error.quota_retry_after = Some(wait);
    error
}

fn rig(errors: Vec<UpstreamError>, count: usize) -> (Arc<WorkerState>, Arc<Mock>) {
    let mock = Arc::new(Mock { errors: parking_lot::Mutex::new(errors.into()), calls: Default::default() });
    let (mut st, account) = tests::instream_401_state(mock.clone());
    let accounts = (0..count).map(|i| {
        let mut account = (*account).clone();
        account.account_id = format!("account-{i}");
        account.provider = "claude-dario".into();
        Arc::new(account)
    }).collect();
    let config = gw_core::config::SchedulerConfig { dario_rate_limit_cooldown_secs: 1, ..Default::default() };
    Arc::get_mut(&mut st).unwrap().scheduler = AccountScheduler::new(accounts, &config);
    (st, mock)
}

fn headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(crate::CLIENT_KEY_HEADER, "synthetic-owner".parse().unwrap());
    headers
}

async fn request(st: Arc<WorkerState>) -> axum::response::Response {
    handle_chat(st, headers(), tests::owned_request_body(false), Wire::Anthropic).await
}

#[tokio::test]
async fn quota_retry_short_limits_do_not_spend_account_budget() {
    let errors = (0..3).map(|_| UpstreamError::new(UpstreamErrorKind::RateLimited, "synthetic short limit")).collect();
    let (st, mock) = rig(errors, 2);
    let response = tokio::time::timeout(Duration::from_secs(8), request(st)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let calls = mock.calls.lock();
    assert_eq!(calls.len(), 4, "同号可在总预算内继续等待重试，不在第二次 429 后退出");
    assert!(calls.iter().all(|call| call.0 == calls[0].0));
}

#[tokio::test]
async fn quota_retry_real_60_second_pause_then_backup_stays_anchored() {
    let (st, mock) = rig(vec![quota(Duration::from_secs(3600))], 2);
    let task = tokio::spawn(request(st.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!task.is_finished());
    assert_eq!(mock.calls.lock().len(), 1, "等待期间不重复请求已知耗尽账号，也不提前触达备用号");
    let response = tokio::time::timeout(Duration::from_secs(65), task).await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let first = mock.calls.lock()[0].clone();
    let second = mock.calls.lock()[1].clone();
    assert_ne!(first.0, second.0);
    assert!(second.1.duration_since(first.1) >= Duration::from_secs(60));
    st.scheduler.reset_account(&first.0);
    let response = request(st).await;
    assert_eq!(response.status(), StatusCode::OK);
    axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(mock.calls.lock()[2].0, second.0, "原号恢复不自动回跳");
}

#[tokio::test]
async fn quota_retry_after_same_account_retries_still_has_backup_budget() {
    let (st, mock) = rig(vec![
        UpstreamError::new(UpstreamErrorKind::RateLimited, "synthetic short limit"),
        quota(Duration::from_secs(3600)),
    ], 3);
    let response = tokio::time::timeout(Duration::from_secs(68), request(st)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let calls = mock.calls.lock();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].0, calls[1].0);
    assert_ne!(calls[1].0, calls[2].0, "同号先重试过，不应提前耗尽备用号名额");
    assert!(calls[2].1.duration_since(calls[1].1) >= Duration::from_secs(60));
}

#[tokio::test]
async fn quota_retry_window_recovery_and_cancellation_keep_original() {
    let (st, mock) = rig(vec![quota(Duration::from_millis(100))], 2);
    let response = request(st).await;
    assert_eq!(response.status(), StatusCode::OK);
    axum::body::to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    {
        let calls = mock.calls.lock();
        assert_eq!(calls[0].0, calls[1].0);
    }

    let (st, mock) = rig(vec![quota(Duration::from_secs(3600))], 2);
    let task = tokio::spawn(request(st.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(mock.calls.lock().len(), 1);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(mock.calls.lock().len(), 1);
    assert!(st.scheduler.status_snapshot().iter().all(|entry| entry.available_permits == 1));
    assert!(tokio::time::timeout(Duration::from_millis(100), request(st)).await.is_err());
    assert_eq!(mock.calls.lock().len(), 1, "后续同会话请求沿用已知额度状态和等待，不再请求耗尽账号");
}

#[tokio::test]
async fn quota_retry_unknown_delivery_never_replays_even_with_quota_hint() {
    let error = quota(Duration::from_secs(3600)).with_delivery(gw_core::error::RequestDelivery::Unknown);
    let (st, mock) = rig(vec![error], 2);
    let response = request(st).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(mock.calls.lock().len(), 1);
}

#[tokio::test]
async fn quota_retry_never_touches_third_account_when_two_are_exhausted() {
    let (st, mock) = rig(vec![quota(Duration::from_secs(3600)), quota(Duration::from_secs(3600))], 3);
    let response = tokio::time::timeout(Duration::from_secs(65), request(st)).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let calls = mock.calls.lock();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].0, calls[1].0);
}
