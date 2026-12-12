//! 按账号共享的单飞刷新任务(2026-12-07 重启/取消丢凭据审查)。
//!
//! 同一账号同一时刻最多一个刷新任务;其余调用方(普通过期、403 后重刷、后台人工刷新)
//! 直接等这个任务的结果,不再各自 spawn 一个任务去排刷新锁。
//!
//! - 任务是独立的 tokio 任务:调用方被取消(客户端断开)或等待超时,任务照样跑完并落库;
//! - 任务在 spawn **之前**登记进 `pending`;停机时 [`RefreshFlights::close_and_wait`] 先在
//!   同一把表锁下封口(不再登记新任务),再按 [`REFRESH_TASK_HARD_TIMEOUT`] 等现有任务收尾;
//! - 任务的异步部分(等刷新锁 + 上游刷新 + 孪生自愈)受 [`REFRESH_TASK_HARD_TIMEOUT`]
//!   约束;超时是真实的上游故障,由任务**自己**上报一次账号健康(调用方多半早已离开)。
//!   刷新成功后的 SQLite 落库是同步的,**有意不受**这个上限截断——提交到一半不能被取消;
//!   它通常毫秒级(跨进程写锁另有 5 秒 busy_timeout),进程正常退出时 runtime 也会等它
//!   写完,只有超过容器停机宽限期被 SIGKILL 才会丢;
//! - 调用方最多等 [`REFRESH_CALLER_WAIT`]。等待超时是**本地等待**超时,不是账号故障:
//!   返回的错误带 `collateral_failure`,调用方不得把它计入账号健康。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use gw_core::account::Account;
use gw_core::error::UpstreamError;

use super::{PendingWrites, WorkerState};

/// 调用方(请求)等刷新结果的上限。Kiro/IdC/social 刷新正常 1~3 秒返回。
pub(super) const REFRESH_CALLER_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// 一次刷新任务异步部分的总上限(含等锁、孪生自愈第二次刷新;不截断同步落库)。只防上游永远不回、一直持锁;
/// 停机排空按它等。远大于正常刷新耗时,也大于调用方等待,上游晚到的响应仍会被收下。
pub(super) const REFRESH_TASK_HARD_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(90);

pub(super) type RefreshResult = Result<Arc<Account>, UpstreamError>;
type Flight = Shared<BoxFuture<'static, RefreshResult>>;

/// 共享任务表的键:同一账号的普通刷新与「403 后第二次重刷」分开共享,后者不会再加入
/// 一个只看有效期、可能原样交回被拒 token 的普通刷新(审查 12-07 第三轮第 4 条)。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum FlightKind {
    Refresh,
    RejectionRetry,
}

#[derive(Default)]
struct FlightTable {
    /// 停机封口后不再登记新任务(已有任务照常加入)。
    closing: bool,
    flights: HashMap<(String, FlightKind), (u64, Flight)>,
}

pub(super) struct RefreshFlights {
    table: parking_lot::Mutex<FlightTable>,
    next_id: AtomicU64,
    /// 在途刷新任务计数(停机等待用),与 usage 落库的计数分开。
    pub(super) pending: Arc<PendingWrites>,
}

fn table_key(account_id: &str, kind: FlightKind) -> (String, FlightKind) {
    (account_id.to_string(), kind)
}

fn closed_flight() -> Flight {
    futures::future::ready(Err(UpstreamError::network(
        "worker 正在停机,不再发起新的凭证刷新",
    )
    .as_collateral_failure()))
    .boxed()
    .shared()
}

impl RefreshFlights {
    pub(super) fn new() -> Self {
        Self {
            table: parking_lot::Mutex::new(FlightTable::default()),
            next_id: AtomicU64::new(0),
            pending: PendingWrites::new(),
        }
    }

    /// 有在途任务就加入它;没有就用 `start` 起一个。返回调用方要等的共享结果。
    pub(super) fn join_or_start<Fut>(
        self: &Arc<Self>,
        st: &Arc<WorkerState>,
        account_id: &str,
        kind: FlightKind,
        start: impl FnOnce() -> Fut,
    ) -> Flight
    where
        Fut: std::future::Future<Output = RefreshResult> + Send + 'static,
    {
        let key = table_key(account_id, kind);
        let mut table = self.table.lock();
        if let Some((_, flight)) = table.flights.get(&key) {
            return flight.clone();
        }
        if table.closing {
            return closed_flight();
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let in_flight = self.pending.enter();
        let registry = Arc::clone(self);
        let st = Arc::clone(st);
        let task_key = key.clone();
        let body = start();
        // 在持有表锁时 spawn + 登记:任务收尾要拿同一把锁才能删自己的登记项,
        // 因而不可能抢在登记之前收尾、留下一条永远已完成的陈旧登记。
        let handle = tokio::spawn(async move {
            let _in_flight = in_flight;
            let result = run_bounded(&st, &task_key.0, body).await;
            registry.finish(&task_key, id);
            result
        });
        let flight: Flight = async move {
            handle.await.unwrap_or_else(|join_error| {
                tracing::error!("凭证刷新任务异常结束: {join_error}");
                Err(UpstreamError::network(format!("凭证刷新任务异常结束: {join_error}"))
                    .as_collateral_failure())
            })
        }
        .boxed()
        .shared();
        table.flights.insert(key, (id, flight.clone()));
        flight
    }

    fn finish(&self, key: &(String, FlightKind), id: u64) {
        let mut table = self.table.lock();
        if table.flights.get(key).is_some_and(|(current, _)| *current == id) {
            table.flights.remove(key);
        }
    }

    /// 停机:先封口(与登记同一把锁,封口之后不可能再有新任务登记),再等现有任务收尾。
    /// 返回是否在时限内全部收尾。
    pub(super) async fn close_and_wait(&self, timeout: std::time::Duration) -> bool {
        self.table.lock().closing = true;
        self.pending.wait_idle(timeout).await
    }

    #[cfg(test)]
    pub(super) fn in_flight_accounts(&self) -> usize {
        self.table.lock().flights.len()
    }
}

/// 任务体:总时长封顶 + panic 兜底(调用方可能早已离开,必须在任务里自己记日志/上报)。
async fn run_bounded<Fut>(st: &WorkerState, account_id: &str, body: Fut) -> RefreshResult
where
    Fut: std::future::Future<Output = RefreshResult> + Send + 'static,
{
    let guarded = std::panic::AssertUnwindSafe(body).catch_unwind();
    match tokio::time::timeout(REFRESH_TASK_HARD_TIMEOUT, guarded).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => {
            tracing::error!(account = %account_id, "凭证刷新任务 panic");
            Err(UpstreamError::network("凭证刷新任务异常结束").as_collateral_failure())
        }
        Err(_) => {
            tracing::warn!(
                account = %account_id,
                timeout_secs = REFRESH_TASK_HARD_TIMEOUT.as_secs(),
                "凭证刷新任务超过总上限,放弃这次刷新"
            );
            let error = UpstreamError::network(format!(
                "凭证刷新超时({} 秒)",
                REFRESH_TASK_HARD_TIMEOUT.as_secs()
            ));
            // 上游真的不回:这是账号/出口的真实故障。调用方此时多半已按本地等待超时离开,
            // 由任务自己上报一次;交给仍在等的调用方的副本标成连带失败,免得重复计数。
            let gen = st.scheduler.current_suspend_gen(account_id);
            st.scheduler.report_upstream_failure(account_id, &error, gen);
            Err(error.as_collateral_failure())
        }
    }
}

/// 调用方等待共享结果,最多 [`REFRESH_CALLER_WAIT`]。超时 = 本地等待超时(连带失败)。
pub(super) async fn wait_for(flight: Flight) -> RefreshResult {
    match tokio::time::timeout(REFRESH_CALLER_WAIT, flight).await {
        Ok(result) => result,
        Err(_) => {
            tracing::warn!(
                wait_secs = REFRESH_CALLER_WAIT.as_secs(),
                "凭证刷新超过调用方等待上限,本次请求先返回,刷新在后台继续并落库"
            );
            Err(UpstreamError::network(format!(
                "凭证刷新超过 {} 秒,后台继续",
                REFRESH_CALLER_WAIT.as_secs()
            ))
            .as_collateral_failure())
        }
    }
}
