// 来源：openai/codex backend-client、analytics 与 golden capture.jsonl，已对齐 0.177.3 实测抓包。
// 已修改：
// - `wham/accounts/check` 与 `codex/models` 按 `account_id` 长 TTL（默认 6~12h 带抖动）节流，
//   非 2xx 立即中止，不再每新线程重复触发；
// - Analytics 事件（`codex_thread_initialized` / `codex_turn_event`）默认关闭
//   （`CodexConfig::analytics_enabled = false`，与出站 `"analytics_enabled": false` 一致），
//   仅在显式开启时发送。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gw_core::account::Account;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::analytics::{
    self, RequestFacts, SamplingEnd, SamplingObservation, ToolCall, TurnRecord, TurnTracker,
};
use crate::config::CodexConfig;
use crate::guard::{AccountsCheckOutcome, ProtocolGuard};
use crate::identity::{CodexIdentity, CODEX_CLIENT_VERSION};
use crate::transport::http;
use crate::transport::stream::{SseEvent, Usage};

const MAX_PENDING_TURNS: usize = 64;
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// 伴随初始化失败时的短退避，防止故障/401 账号被每个请求反复轰炸。
const CHECK_FAILURE_BACKOFF: Duration = Duration::from_secs(5 * 60);

const ANALYTICS_FORCE_OFF: u8 = 1;
const ANALYTICS_FORCE_ON: u8 = 2;

#[derive(Default)]
struct AccountCheckTable {
    /// 每个 `account_id` 的单调递增代际号；`reset_account` / `reset_account_check` 递增该值，彻底隔离在途旧冷启检查。
    epochs: HashMap<String, u64>,
    /// 来自 `CodexProvider::sync_accounts` 的权威代理/凭据修订号；拒绝修订号落后的旧请求覆盖伴随状态。
    authoritative_revs: HashMap<String, u64>,
    states: HashMap<String, AccountCheckState>,
    /// 最近一次 `wham/accounts/check` 观察到的 `plan_type`（与代际号同锁保护，防 TOCTOU 与原地换绑串档位）。
    account_plan_types: HashMap<String, (Option<u64>, String)>,
    /// 待由 `CodexProvider::poll_token_updates()` 汇聚落库的非凭据元数据增量（与代际号同锁保护）。
    extra_updates: HashMap<String, BTreeMap<String, Value>>,
    /// 轮次追踪器与代际号同锁保护，确保 `SamplingObserver::report` 与 `reset_account` 零 TOCTOU。
    turns: TurnTracker,
}

struct AccountCheckState {
    next_allowed_at: Instant,
    in_flight: bool,
    /// 同账号在途冷启检查的共享广播通道（false=进行中，true=已完成）；第 2+ 并发请求共享监听，消除 0ms 绕过竞态。
    ready_tx: Option<tokio::sync::watch::Sender<bool>>,
}

enum AccountCheckClaim {
    /// 请求携带的 `proxy_generation` 落后于 `sync_accounts` 已提交权威修订号，必须原地丢弃。
    Stale,
    /// 本请求认领了冷启/到期检查，需由本请求 spawn 执行并在完成时广播（携带认领代际号防旧任务反写）。
    Claimed {
        rx: tokio::sync::watch::Receiver<bool>,
        epoch: u64,
    },
    /// 同账号已有检查在途：第 2+ 并发请求不重复发请求，但共享等待同一个 `watch::Receiver`。
    WaitInFlight(tokio::sync::watch::Receiver<bool>),
    /// 仍在 TTL 冷却期内且无在途检查：无需等待，直接放行。
    Fresh,
}

pub struct CompanionState {
    sent: Mutex<HashSet<(String, String)>>,
    account_checks: Mutex<AccountCheckTable>,
    gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pending: AtomicUsize,
    analytics_override: AtomicU8,
    guard: Arc<ProtocolGuard>,
}

impl Default for CompanionState {
    fn default() -> Self {
        Self::with_guard(Arc::new(ProtocolGuard::new(CODEX_CLIENT_VERSION, false)))
    }
}

impl CompanionState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_guard(guard: Arc<ProtocolGuard>) -> Self {
        Self {
            sent: Mutex::new(HashSet::new()),
            account_checks: Mutex::new(AccountCheckTable::default()),
            gates: Mutex::new(HashMap::new()),
            pending: AtomicUsize::new(0),
            analytics_override: AtomicU8::new(0),
            guard,
        }
    }

    pub(crate) fn set_authoritative_rev(&self, account_id: &str, rev: u64) {
        let mut table = self
            .account_checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        table
            .authoritative_revs
            .entry(account_id.to_owned())
            .and_modify(|cur| *cur = (*cur).max(rev))
            .or_insert(rev);
    }

    pub(crate) fn account_epoch(&self, account_id: &str) -> u64 {
        self.account_checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .epochs
            .get(account_id)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn is_account_epoch_current(&self, account_id: &str, expected_epoch: u64) -> bool {
        self.account_epoch(account_id) == expected_epoch
    }

    pub(crate) fn is_request_current(
        &self,
        account_id: &str,
        request_rev: Option<u64>,
        expected_epoch: u64,
    ) -> bool {
        let table = self
            .account_checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let rev_ok = table
            .authoritative_revs
            .get(account_id)
            .copied()
            .is_none_or(|auth_rev| request_rev.unwrap_or(0) >= auth_rev);
        let epoch_ok = table.epochs.get(account_id).copied().unwrap_or(0) == expected_epoch;
        rev_ok && epoch_ok
    }

    pub(crate) fn plan_type_for(&self, account_id: &str, rt_fp: Option<u64>) -> Option<String> {
        self.account_checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .account_plan_types
            .get(account_id)
            .filter(|(stored_rt_fp, _)| *stored_rt_fp == rt_fp)
            .map(|(_, plan)| plan.clone())
    }

    /// 仅代理切换（根凭据未变）时重置冷启检查槽位与代际号，保留 `account_plan_types`、`extra_updates` 与会话追踪，
    /// 使新出口立即重暖 Cloudflare Cookie 而不必卡在旧在途任务或旧代理失败退避上。
    pub(crate) fn reset_account_check(&self, account_id: &str) {
        let prev_tx = {
            let mut table = self
                .account_checks
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let ep = table.epochs.entry(account_id.to_owned()).or_insert(0);
            *ep = ep.saturating_add(1);
            table
                .states
                .remove(account_id)
                .and_then(|removed| removed.ready_tx)
        };
        if let Some(tx) = prev_tx {
            let _ = tx.send(true);
        }
    }

    /// 原地换绑凭据、单号重置或退役恢复时重置该账号全部伴随态（单调递增代际、清冷却计时、套餐缓存、
    /// 待写增量、活跃轮次与会话），确保在途旧检查绝不污染新凭据并立即重新执行冷启预热。
    pub(crate) fn reset_account(&self, account_id: &str) {
        let prev_tx = {
            let mut table = self
                .account_checks
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let ep = table.epochs.entry(account_id.to_owned()).or_insert(0);
            *ep = ep.saturating_add(1);
            table.account_plan_types.remove(account_id);
            table.extra_updates.remove(account_id);
            table.turns.clear_account(account_id);
            table
                .states
                .remove(account_id)
                .and_then(|removed| removed.ready_tx)
        };
        if let Some(tx) = prev_tx {
            let _ = tx.send(true);
        }
        self.sent
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .retain(|(acc, _)| acc != account_id);
    }

    pub(crate) fn record_account_plan_type_if_epoch(
        &self,
        account: &Account,
        plan_type: String,
        expected_epoch: Option<u64>,
    ) {
        let rt_fp = account
            .extra_str("refresh_token")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(gw_core::error::credential_refresh_token_fp);
        let cur_plan = account
            .extra_str("plan_type")
            .and_then(crate::auth::normalize_plan_type);
        let title = crate::quota::plan_display_name(&plan_type);
        let cur_title = account
            .extra_str("subscription_title")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let needs_extra_update =
            cur_plan.as_deref() != Some(plan_type.as_str()) || cur_title != Some(title.as_str());

        let mut table = self
            .account_checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if expected_epoch
            .is_some_and(|exp| table.epochs.get(&account.account_id).copied().unwrap_or(0) != exp)
        {
            return;
        }
        table
            .account_plan_types
            .insert(account.account_id.clone(), (rt_fp, plan_type.clone()));
        if needs_extra_update {
            let entry = table
                .extra_updates
                .entry(account.account_id.clone())
                .or_default();
            entry.insert("plan_type".to_owned(), Value::String(plan_type));
            entry.insert("subscription_title".to_owned(), Value::String(title));
        }
    }

    pub(crate) fn drain_extra_updates(&self) -> Vec<(String, BTreeMap<String, Value>)> {
        std::mem::take(
            &mut self
                .account_checks
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .extra_updates,
        )
        .into_iter()
        .collect()
    }

    pub fn protocol_guard(&self) -> &Arc<ProtocolGuard> {
        &self.guard
    }

    /// 热配置开关：覆盖默认 `CodexConfig::analytics_enabled`（默认 `false`）。
    pub fn set_analytics_enabled(&self, enabled: bool) {
        self.analytics_override.store(
            if enabled {
                ANALYTICS_FORCE_ON
            } else {
                ANALYTICS_FORCE_OFF
            },
            Ordering::Relaxed,
        );
    }

    /// 当前是否允许主动上报 analytics 事件。
    pub fn analytics_enabled(&self, config_default: bool) -> bool {
        match self.analytics_override.load(Ordering::Relaxed) {
            ANALYTICS_FORCE_OFF => false,
            ANALYTICS_FORCE_ON => true,
            _ => config_default,
        }
    }

    pub fn remove_thread(&self, account_id: &str, thread_id: &str) {
        self.sent
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&(account_id.to_owned(), thread_id.to_owned()));
    }

    pub fn thread_count(&self) -> usize {
        self.sent
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .len()
    }

    /// 按 `account_id` 尝试认领一次 `accounts/check + models` 伴随检查名额：
    /// - 若请求携带的 `request_rev` 落后于 `sync_accounts` 权威修订号，返回 `Stale` 零副作用退出；
    /// - 若已有检查在途，返回 `WaitInFlight(rx)` 让并发请求共享等待完成（消除第 2 请求 0ms 绕过）；
    /// - 若仍在 TTL 冷却期内，返回 `Fresh`；
    /// - 否则标记在途并创建共享 `watch` 通道返回 `Claimed(rx)`。
    fn claim_account_check(
        &self,
        account_id: &str,
        request_rev: Option<u64>,
        now: Instant,
    ) -> AccountCheckClaim {
        let mut table = self
            .account_checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if table
            .authoritative_revs
            .get(account_id)
            .copied()
            .is_some_and(|auth_rev| request_rev.unwrap_or(0) < auth_rev)
        {
            return AccountCheckClaim::Stale;
        }
        let epoch = *table.epochs.entry(account_id.to_owned()).or_insert(0);
        if let Some(entry) = table.states.get_mut(account_id) {
            if entry.in_flight {
                if let Some(tx) = &entry.ready_tx {
                    return AccountCheckClaim::WaitInFlight(tx.subscribe());
                }
                let (tx, rx) = tokio::sync::watch::channel(false);
                entry.ready_tx = Some(tx);
                return AccountCheckClaim::WaitInFlight(rx);
            }
            if now < entry.next_allowed_at {
                return AccountCheckClaim::Fresh;
            }
            let (tx, rx) = tokio::sync::watch::channel(false);
            entry.in_flight = true;
            entry.ready_tx = Some(tx);
            return AccountCheckClaim::Claimed { rx, epoch };
        }
        let (tx, rx) = tokio::sync::watch::channel(false);
        table.states.insert(
            account_id.to_owned(),
            AccountCheckState {
                next_allowed_at: now,
                in_flight: true,
                ready_tx: Some(tx),
            },
        );
        AccountCheckClaim::Claimed { rx, epoch }
    }

    /// 完成一次伴随检查：仅当代际号仍为最新时写入 1x~2x `base_ttl`（默认 6~12h）抖动冷却或短退避并广播唤醒，
    /// 防止换绑前的在途旧检查覆盖新凭据冷却或误偷新凭据的 `ready_tx`。
    fn finish_account_check(
        &self,
        account_id: &str,
        expected_epoch: u64,
        base_ttl: Duration,
        succeeded: bool,
    ) {
        let ready_tx = {
            let mut table = self
                .account_checks
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if table.epochs.get(account_id).copied().unwrap_or(0) != expected_epoch {
                return;
            }
            let prev_tx = table
                .states
                .get_mut(account_id)
                .and_then(|e| e.ready_tx.take());
            let cooldown = if succeeded {
                jittered_ttl(account_id, base_ttl)
            } else {
                CHECK_FAILURE_BACKOFF.min(base_ttl.max(Duration::from_secs(1)))
            };
            table.states.insert(
                account_id.to_owned(),
                AccountCheckState {
                    next_allowed_at: Instant::now() + cooldown,
                    in_flight: false,
                    ready_tx: None,
                },
            );
            prev_tx
        };
        if let Some(tx) = ready_tx {
            let _ = tx.send(true);
        }
    }

    /// 队列满放弃时按代际回退 in-flight 标记并唤醒并发等待者，不阻塞下次检查也不污染换绑后的新代际。
    fn release_account_check(&self, account_id: &str, expected_epoch: u64) {
        let ready_tx = {
            let mut table = self
                .account_checks
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if table.epochs.get(account_id).copied().unwrap_or(0) != expected_epoch {
                return;
            }
            if let Some(entry) = table.states.get_mut(account_id) {
                entry.in_flight = false;
                entry.ready_tx.take()
            } else {
                None
            }
        };
        if let Some(tx) = ready_tx {
            let _ = tx.send(true);
        }
    }

    fn gate(&self, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.gates
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entry(account_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn record_sampling_if_current(
        &self,
        account_id: &str,
        request_rev: Option<u64>,
        expected_epoch: u64,
        facts: &RequestFacts,
        observation: SamplingObservation,
    ) -> Vec<TurnRecord> {
        let mut table = self
            .account_checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let rev_ok = table
            .authoritative_revs
            .get(account_id)
            .copied()
            .is_none_or(|auth_rev| request_rev.unwrap_or(0) >= auth_rev);
        let epoch_ok = table.epochs.get(account_id).copied().unwrap_or(0) == expected_epoch;
        if !(rev_ok && epoch_ok) {
            return Vec::new();
        }
        table.turns.record(account_id, facts, observation)
    }

    #[cfg(test)]
    fn open_turns(&self) -> usize {
        self.account_checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .turns
            .open_turns()
    }

    /// 占一个后台名额;满了返回 false。
    fn reserve(&self) -> bool {
        if self.pending.fetch_add(1, Ordering::SeqCst) >= MAX_PENDING_TURNS {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            return false;
        }
        true
    }
}

/// 在 `[base_ttl, 2 * base_ttl]` 之间按账号与当前时间纳秒计算平滑抖动（默认 6~12 小时）。
fn jittered_ttl(account_id: &str, base_ttl: Duration) -> Duration {
    let base_secs = base_ttl.as_secs();
    if base_secs == 0 {
        return base_ttl;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(account_id.as_bytes());
    hasher.update(nanos.to_le_bytes());
    let digest = hasher.finalize();
    let sample = u64::from_le_bytes(digest[..8].try_into().unwrap_or([0; 8]));
    Duration::from_secs(base_secs + (sample % base_secs.max(1)))
}

struct PendingGuard<'a>(&'a AtomicUsize);

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// RAII 守卫：保护 `claimed_epoch` 对应的 `in_flight` 槽位，无论提前退出（`is_request_current == false` /
/// `StaleEpoch`）、任务取消还是 panic，只要未由 `finish_account_check` 显式解防，Drop 时必释放并唤醒等待者。
struct AccountCheckClaimGuard<'a> {
    state: &'a CompanionState,
    account_id: String,
    epoch: u64,
    armed: bool,
}

impl<'a> AccountCheckClaimGuard<'a> {
    fn new(state: &'a CompanionState, account_id: String, epoch: u64) -> Self {
        Self {
            state,
            account_id,
            epoch,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AccountCheckClaimGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.state.release_account_check(&self.account_id, self.epoch);
        }
    }
}

/// 一次请求的伴随上下文。
#[derive(Clone)]
pub struct CompanionCtx {
    pub config: CodexConfig,
    pub account: Arc<Account>,
    pub identity: CodexIdentity,
    pub thread_id: String,
    pub enabled: bool,
    pub state: Arc<CompanionState>,
}

impl CompanionCtx {
    fn analytics_enabled(&self) -> bool {
        self.enabled && self.state.analytics_enabled(self.config.analytics_enabled)
    }
}

/// 冷启动首次 `accounts/check + models` 等待预算（对齐官方 0.178.0 5s 启动预算；超时即放行主请求，绝不阻断推理）。
pub const COLD_START_COMPANION_WAIT_BUDGET: Duration = Duration::from_millis(4_500);

/// 请求开始（异步无阻塞入口，保留兼容）。
pub fn begin_request(ctx: &CompanionCtx, facts: Option<&RequestFacts>) {
    let _ = begin_request_inner(ctx, facts, false);
}

/// 请求开始（冷启动控制面有序门控）：
/// - 若账号首次冷启（或 6~12h TTL 过期）需补发 `wham/accounts/check` 与 `codex/models`，
///   首个请求及其在途期间的并发请求共同等待至多 `cold_start_budget`（默认 4.5s），使控制面顺序与
///   Cloudflare Cookie 注入对齐官方 `codex-cli 0.178.0`；超时或失败均 fail-open 不阻断主推理流。
pub async fn begin_request_gated(
    ctx: &CompanionCtx,
    facts: Option<&RequestFacts>,
    cold_start_budget: Duration,
) {
    let Some(mut ready_rx) = begin_request_inner(ctx, facts, !cold_start_budget.is_zero()) else {
        return;
    };
    let _ = tokio::time::timeout(cold_start_budget, ready_rx.wait_for(|done| *done)).await;
}

fn begin_request_inner(
    ctx: &CompanionCtx,
    facts: Option<&RequestFacts>,
    want_ready_signal: bool,
) -> Option<tokio::sync::watch::Receiver<bool>> {
    if !ctx.enabled {
        return None;
    }
    let state = &ctx.state;
    let account_id = ctx.account.account_id.clone();
    let request_rev = ctx.config.transport.proxy_generation;
    // 严格在 claim_account_check 之前读取 guard_epoch；与 reset_account -> guard.clear_account 形成
    // happens-before 偏序，确保旧代际请求在任何调度交错下都无法把结果写进重置后的 guard。
    let guard_epoch = state.protocol_guard().account_epoch(&account_id);

    let (claimed_epoch, wait_rx) =
        match state.claim_account_check(&account_id, request_rev, Instant::now()) {
            AccountCheckClaim::Stale => return None,
            AccountCheckClaim::Claimed { rx, epoch } => {
                (Some(epoch), want_ready_signal.then_some(rx))
            }
            AccountCheckClaim::WaitInFlight(rx) => (None, want_ready_signal.then_some(rx)),
            AccountCheckClaim::Fresh => (None, None),
        };
    let spawn_epoch = claimed_epoch.unwrap_or_else(|| state.account_epoch(&account_id));
    let send_analytics = ctx.analytics_enabled() && facts.is_some();
    let first_thread = if send_analytics {
        let key = (account_id.clone(), ctx.thread_id.clone());
        state
            .sent
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(key)
    } else {
        false
    };

    if claimed_epoch.is_none() && !first_thread {
        return wait_rx;
    }
    if !state.reserve() {
        if let Some(epoch) = claimed_epoch {
            state.release_account_check(&account_id, epoch);
        }
        if first_thread {
            state.remove_thread(&account_id, &ctx.thread_id);
        }
        tracing::warn!(account = %account_id, thread = %ctx.thread_id, "codex 伴随队列已满，丢弃初始化请求");
        return if claimed_epoch.is_some() {
            None
        } else {
            wait_rx
        };
    }
    let ctx = ctx.clone();
    let thread_event = if first_thread {
        facts.map(|facts| {
            let created_at =
                analytics::thread_created_at_secs(facts, analytics::facts::now_unix_ms());
            analytics::build_thread_initialized(&ctx.identity, facts, created_at)
        })
    } else {
        None
    };
    tokio::spawn(async move {
        let _pending = PendingGuard(&ctx.state.pending);
        let mut claim_guard = claimed_epoch
            .map(|epoch| AccountCheckClaimGuard::new(&ctx.state, account_id.clone(), epoch));
        let gate = ctx.state.gate(&account_id);
        let _gate = gate.lock().await;
        if !ctx
            .state
            .is_request_current(&account_id, request_rev, spawn_epoch)
        {
            return;
        }
        // 直接使用与 ctx.config（proxy/rev）及 ctx.identity 严格成对绑定的 ctx.account，
        // 绝不回读共享可变表以防旧/新凭据与代理/身份错配。
        let account = Arc::clone(&ctx.account);
        if let Some(epoch) = claimed_epoch {
            let res = run_first_sequence(
                &ctx.config,
                &account,
                &ctx.identity,
                ctx.state.protocol_guard(),
                Some(&ctx.state),
                Some(epoch),
                Some(guard_epoch),
            )
            .await;
            if !ctx
                .state
                .is_request_current(&account_id, request_rev, epoch)
            {
                return;
            }
            match res {
                Ok(FirstSequenceOutcome::Completed) => {
                    ctx.state.finish_account_check(
                        &account_id,
                        epoch,
                        ctx.config.companion_check_ttl,
                        true,
                    );
                    if let Some(guard) = claim_guard.as_mut() {
                        guard.disarm();
                    }
                }
                Ok(FirstSequenceOutcome::StaleEpoch) => {
                    return;
                }
                Err(error) => {
                    ctx.state.finish_account_check(
                        &account_id,
                        epoch,
                        ctx.config.companion_check_ttl,
                        false,
                    );
                    if let Some(guard) = claim_guard.as_mut() {
                        guard.disarm();
                    }
                    tracing::warn!(
                        account = %account.account_id,
                        error = %error,
                        "codex 账号伴随初始化请求失败，中止后续步骤"
                    );
                    return;
                }
            }
        }
        if let Some(event) = thread_event {
            if !ctx
                .state
                .is_request_current(&account_id, request_rev, spawn_epoch)
            {
                return;
            }
            if let Err(error) = post_analytics(
                &ctx.config,
                &account,
                &ctx.identity,
                ctx.state.protocol_guard(),
                &event,
                Some((&ctx.state, request_rev, spawn_epoch, guard_epoch)),
            )
            .await
            {
                tracing::warn!(
                    account = %account.account_id,
                    error = %error,
                    "codex_thread_initialized 发送失败"
                );
            }
        }
    });
    wait_rx
}

/// 随流式转发记下本次采样;[`Self::finish`] 或被丢弃(客户端断开)时交给分轮累计器。
pub struct SamplingObserver {
    ctx: Option<CompanionCtx>,
    facts: Option<RequestFacts>,
    observation: SamplingObservation,
    request_rev: Option<u64>,
    spawn_epoch: u64,
    guard_epoch: u64,
}

impl SamplingObserver {
    pub fn new(ctx: CompanionCtx, facts: Option<RequestFacts>) -> Self {
        let guard_epoch = ctx.state.protocol_guard().account_epoch(&ctx.account.account_id);
        let spawn_epoch = ctx.state.account_epoch(&ctx.account.account_id);
        let request_rev = ctx.config.transport.proxy_generation;
        let facts = if ctx.analytics_enabled() { facts } else { None };
        Self {
            ctx: Some(ctx),
            facts,
            observation: SamplingObservation::new(analytics::facts::now_unix_ms()),
            request_rev,
            spawn_epoch,
            guard_epoch,
        }
    }

    /// 看一个上游事件:记工具调用和终态。
    pub fn observe(&mut self, event: &SseEvent) {
        if self.facts.is_none() {
            return;
        }
        match event.event_type.as_str() {
            "response.output_item.done" => {
                if let Some(call) = ToolCall::from_output_item_event(&event.json) {
                    self.observation.tool_calls.push(call);
                }
            }
            "response.completed" => self.observation.end = SamplingEnd::Completed,
            "response.incomplete" => self.observation.end = SamplingEnd::Incomplete,
            "response.failed" | "error" => self.observation.end = SamplingEnd::Failed,
            _ => {}
        }
    }

    pub fn fail(&mut self) {
        self.observation.end = SamplingEnd::Failed;
    }

    /// 流正常走完:带上用量收尾。
    pub fn finish(mut self, usage: Option<&Usage>) {
        if let Some(usage) = usage {
            self.observation.input_tokens = usage.input_tokens;
            self.observation.cached_input_tokens = usage.cached_input_tokens;
            self.observation.cache_write_input_tokens = usage.cache_write_input_tokens;
            self.observation.output_tokens = usage.output_tokens;
            self.observation.reasoning_output_tokens = usage.reasoning_output_tokens.unwrap_or(0);
            self.observation.total_tokens = usage.total_tokens;
        }
        if self.observation.end == SamplingEnd::ClientAborted {
            // 流走完却没见到终态事件:按失败算,不当成用户中断。
            self.observation.end = SamplingEnd::Failed;
        }
        self.report();
    }

    fn report(&mut self) {
        let Some(ctx) = self.ctx.take() else {
            return;
        };
        let Some(facts) = self.facts.take() else {
            return;
        };
        if !ctx.analytics_enabled() {
            return;
        }
        let mut observation = self.observation.clone();
        observation.finished_at_ms = analytics::facts::now_unix_ms();
        let finished = ctx.state.record_sampling_if_current(
            &ctx.account.account_id,
            self.request_rev,
            self.spawn_epoch,
            &facts,
            observation,
        );
        for record in finished {
            spawn_turn_event(
                &ctx,
                record,
                self.request_rev,
                self.spawn_epoch,
                self.guard_epoch,
            );
        }
    }
}

impl Drop for SamplingObserver {
    fn drop(&mut self) {
        // 没走到 finish:客户端断开(默认终态 ClientAborted)或上游出错(已 fail())。
        self.report();
    }
}

fn spawn_turn_event(
    ctx: &CompanionCtx,
    record: TurnRecord,
    request_rev: Option<u64>,
    spawn_epoch: u64,
    guard_epoch: u64,
) {
    if !ctx.analytics_enabled()
        || !ctx
            .state
            .is_request_current(&ctx.account.account_id, request_rev, spawn_epoch)
    {
        return;
    }
    let Some(event) = analytics::build_turn_event(&ctx.identity, &record) else {
        tracing::debug!(thread = %record.thread_id, turn = %record.turn_id, "本轮以失败收尾,不发 codex_turn_event");
        return;
    };
    if !ctx.state.reserve() {
        tracing::warn!(account = %ctx.account.account_id, thread = %record.thread_id, "codex 伴随队列已满，丢弃 codex_turn_event");
        return;
    }
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let _pending = PendingGuard(&ctx.state.pending);
        let account_id = ctx.account.account_id.clone();
        let gate = ctx.state.gate(&account_id);
        let _gate = gate.lock().await;
        if !ctx
            .state
            .is_request_current(&account_id, request_rev, spawn_epoch)
        {
            return;
        }
        let account = Arc::clone(&ctx.account);
        if let Err(error) = post_analytics(
            &ctx.config,
            &account,
            &ctx.identity,
            ctx.state.protocol_guard(),
            &event,
            Some((&ctx.state, request_rev, spawn_epoch, guard_epoch)),
        )
        .await
        {
            tracing::warn!(account = %account.account_id, error = %error, "codex_turn_event 发送失败");
        }
    });
}

/// 构造 `wham/accounts/check` 请求头（对齐 `0.178.0` 真机稳态抓包精确顺序：`user-agent`（含 `(originator; version)` 后缀）
/// -> `authorization` -> `chatgpt-account-id` -> `accept` -> `accept-encoding`，无 `originator`）。
pub(crate) fn accounts_check_headers(
    access_token: &str,
    account_id: &str,
    identity: &CodexIdentity,
) -> Vec<(String, String)> {
    vec![
        ("user-agent".to_owned(), identity.user_agent()),
        ("authorization".to_owned(), format!("Bearer {access_token}")),
        ("chatgpt-account-id".to_owned(), account_id.to_owned()),
        ("accept".to_owned(), "*/*".to_owned()),
        ("accept-encoding".to_owned(), "zstd,gzip".to_owned()),
    ]
}

/// 构造 `codex/models` 请求头（对齐 `0.178.0` 真机稳态抓包精确顺序：`version` -> `authorization` ->
/// `chatgpt-account-id` -> `originator` -> `user-agent`（含 `(originator; version)` 后缀）-> `accept` -> `accept-encoding`）。
pub(crate) fn models_headers(
    access_token: &str,
    account_id: &str,
    identity: &CodexIdentity,
) -> Vec<(String, String)> {
    vec![
        ("version".to_owned(), identity.client_version.clone()),
        ("authorization".to_owned(), format!("Bearer {access_token}")),
        ("chatgpt-account-id".to_owned(), account_id.to_owned()),
        ("originator".to_owned(), identity.originator.clone()),
        ("user-agent".to_owned(), identity.user_agent()),
        ("accept".to_owned(), "*/*".to_owned()),
        ("accept-encoding".to_owned(), "zstd,gzip".to_owned()),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirstSequenceOutcome {
    Completed,
    StaleEpoch,
}

#[allow(clippy::too_many_arguments)]
async fn run_first_sequence(
    config: &CodexConfig,
    account: &Account,
    identity: &CodexIdentity,
    guard: &ProtocolGuard,
    state: Option<&CompanionState>,
    expected_epoch: Option<u64>,
    expected_guard_epoch: Option<u64>,
) -> Result<FirstSequenceOutcome, crate::transport::TransportError> {
    let epoch_stale = || -> bool {
        matches!((state, expected_epoch), (Some(st), Some(ep)) if !st.is_account_epoch_current(&account.account_id, ep))
            || expected_guard_epoch.is_some_and(|ge| guard.account_epoch(&account.account_id) != ge)
    };
    if epoch_stale() {
        return Ok(FirstSequenceOutcome::StaleEpoch);
    }
    if let Err(err) = guard.check_lane_before_send() {
        return Err(crate::transport::TransportError::Protocol(err.message));
    }
    let transport = config
        .transport_for_account(account)
        .map_err(|error| crate::transport::TransportError::Protocol(error.to_string()))?;
    let access_token = account
        .extra_str("access_token")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            crate::transport::TransportError::Protocol("codex companion 缺少 access_token".to_owned())
        })?;
    let account_id = account
        .extra_str("chatgpt_account_id")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            crate::transport::TransportError::Protocol(
                "codex companion 缺少 chatgpt_account_id".to_owned(),
            )
        })?;

    let started_at = Instant::now();
    let response = http::get(
        &format!("{}wham/accounts/check", config.chatgpt_base_url),
        accounts_check_headers(access_token, account_id, identity),
        &transport,
    )
    .await?;
    let status = response.status;
    let check_headers = response.headers.clone();
    log_response("wham/accounts/check", started_at, status);
    let body = read_body(response).await?;
    if epoch_stale() {
        return Ok(FirstSequenceOutcome::StaleEpoch);
    }
    let check_outcome = guard.record_accounts_check_if_epoch(
        &account.account_id,
        account_id,
        status,
        &check_headers,
        &body,
        expected_guard_epoch,
    );
    if check_outcome == AccountsCheckOutcome::StaleEpoch {
        return Ok(FirstSequenceOutcome::StaleEpoch);
    }
    if !(200..300).contains(&status) {
        return Err(crate::transport::TransportError::UpstreamStatus {
            status,
            headers: check_headers,
            message: String::from_utf8_lossy(&body).into_owned(),
        });
    }
    inspect_accounts_check_drift(&account.account_id, account_id, &body);
    if let Some(state) = state {
        if let Some(plan_type) = extract_accounts_check_plan_type(account_id, &body) {
            state.record_account_plan_type_if_epoch(account, plan_type, expected_epoch);
        }
    }
    if check_outcome != AccountsCheckOutcome::Healthy {
        // 账号在 accounts/check 未通过健康校验（is_deactivated / account_routing_override / target_missing / missing_accounts），
        // 返回 Err 以中止后续 codex/models 与 analytics，并走短退避而非 6-12h 成功冷却。
        return Err(crate::transport::TransportError::Protocol(
            "wham/accounts/check 未通过账号健康校验".to_owned(),
        ));
    }

    if epoch_stale() {
        return Ok(FirstSequenceOutcome::StaleEpoch);
    }
    let started_at = Instant::now();
    // 对齐官方 `models-manager/src/lib.rs:26-33`：`?client_version=` 剥离预发布后缀（`major.minor.patch`），
    // 而请求头 `version:` 保留完整 `identity.client_version`。
    let whole_client_version = parse_semver_triple(&identity.client_version)
        .map(|(maj, min, pat)| format!("{maj}.{min}.{pat}"))
        .unwrap_or_else(|| identity.client_version.clone());
    let response = http::get(
        &format!(
            "{}codex/models?client_version={}",
            config.chatgpt_base_url, whole_client_version
        ),
        models_headers(access_token, account_id, identity),
        &transport,
    )
    .await?;
    let status = response.status;
    let models_resp_headers = response.headers.clone();
    let etag = response
        .header("etag")
        .or_else(|| response.header("x-models-etag"))
        .map(str::to_owned);
    log_response("codex/models", started_at, status);
    let body = read_body(response).await?;
    if epoch_stale() {
        return Ok(FirstSequenceOutcome::StaleEpoch);
    }
    if !guard.record_models_catalog_if_epoch(
        &account.account_id,
        &identity.client_version,
        status,
        &models_resp_headers,
        etag.as_deref(),
        &body,
        expected_guard_epoch,
    ) {
        return Ok(FirstSequenceOutcome::StaleEpoch);
    }
    if !(200..300).contains(&status) {
        return Err(crate::transport::TransportError::UpstreamStatus {
            status,
            headers: models_resp_headers,
            message: String::from_utf8_lossy(&body).into_owned(),
        });
    }
    inspect_models_catalog_drift(
        &account.account_id,
        &identity.client_version,
        etag.as_deref(),
        &body,
    );
    Ok(FirstSequenceOutcome::Completed)
}

/// 仅提取结构化风控/漂移布尔与版本号（严禁记录 email / user_id / token）。
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct AccountsCheckDrift {
    pub is_deactivated: bool,
    pub has_routing_override: bool,
}

/// 严格按 `chatgpt_account_id` 从 `wham/accounts/check` 响应提取目标工作区 `plan_type`
/// （同时兼容官方 `RawAccounts::Map` 与 `RawAccounts::List` 两种形态；目标 ID 非空时绝不串读其他工作区）。
pub(crate) fn extract_accounts_check_plan_type(
    chatgpt_account_id: &str,
    body: &[u8],
) -> Option<String> {
    let val = serde_json::from_slice::<Value>(body).ok()?;
    let target_id = chatgpt_account_id.trim();
    let read_entry = |entry: &Value| {
        entry
            .pointer("/account/plan_type")
            .or_else(|| entry.get("plan_type"))
            .and_then(Value::as_str)
            .and_then(crate::auth::normalize_plan_type)
    };
    if let Some(accounts) = val.get("accounts") {
        if let Some(map) = accounts.as_object() {
            if !target_id.is_empty() {
                if let Some(plan) = map.get(target_id).and_then(read_entry) {
                    return Some(plan);
                }
                return map
                    .values()
                    .find(|entry| {
                        entry.get("id").and_then(Value::as_str) == Some(target_id)
                            || entry.get("account_id").and_then(Value::as_str) == Some(target_id)
                            || entry.pointer("/account/account_id").and_then(Value::as_str)
                                == Some(target_id)
                    })
                    .and_then(read_entry);
            }
            return map.values().find_map(read_entry);
        }
        if let Some(list) = accounts.as_array() {
            if !target_id.is_empty() {
                return list
                    .iter()
                    .find(|entry| {
                        entry.get("id").and_then(Value::as_str) == Some(target_id)
                            || entry.get("account_id").and_then(Value::as_str) == Some(target_id)
                            || entry.pointer("/account/account_id").and_then(Value::as_str)
                                == Some(target_id)
                    })
                    .and_then(read_entry);
            }
            return list.iter().find_map(read_entry);
        }
    }
    val.get("plan_type")
        .and_then(Value::as_str)
        .and_then(crate::auth::normalize_plan_type)
}

pub(crate) fn parse_accounts_check_drift(
    chatgpt_account_id: &str,
    body: &[u8],
) -> AccountsCheckDrift {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        return AccountsCheckDrift::default();
    };
    let parsed = crate::guard::parse_accounts_check_value(chatgpt_account_id, &val);
    AccountsCheckDrift {
        is_deactivated: parsed.is_deactivated,
        has_routing_override: parsed.has_routing_override,
    }
}

fn inspect_accounts_check_drift(local_account_id: &str, chatgpt_account_id: &str, body: &[u8]) {
    let drift = parse_accounts_check_drift(chatgpt_account_id, body);
    if drift.is_deactivated || drift.has_routing_override {
        tracing::warn!(
            account = %local_account_id,
            is_deactivated = drift.is_deactivated,
            has_routing_override = drift.has_routing_override,
            "codex accounts/check 检测到账号状态或路由漂移信号"
        );
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ModelsCatalogDrift {
    pub model_count: usize,
    pub higher_minimal_client_version: Option<String>,
}

fn parse_semver_triple(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let mut parts = core.split('.');
    Some((
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next().unwrap_or("0").parse().ok()?,
    ))
}

pub(crate) fn parse_models_catalog_drift(
    client_version: &str,
    body: &[u8],
) -> ModelsCatalogDrift {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(body) else {
        return ModelsCatalogDrift::default();
    };
    let Some(models) = val.get("models").and_then(serde_json::Value::as_array) else {
        return ModelsCatalogDrift::default();
    };
    let cur = parse_semver_triple(client_version);
    let mut max_higher: Option<((u64, u64, u64), String)> = None;
    for m in models {
        if let Some((req, min_v_str)) =
            m.get("minimal_client_version").and_then(crate::guard::parse_minimal_client_version)
        {
            if let Some(c) = cur {
                if req > c && max_higher.as_ref().is_none_or(|(best, _)| req > *best) {
                    max_higher = Some((req, min_v_str));
                }
            }
        }
    }
    ModelsCatalogDrift {
        model_count: models.len(),
        higher_minimal_client_version: max_higher.map(|(_, s)| s),
    }
}

fn inspect_models_catalog_drift(
    local_account_id: &str,
    client_version: &str,
    etag: Option<&str>,
    body: &[u8],
) {
    let drift = parse_models_catalog_drift(client_version, body);
    if let Some(required) = drift.higher_minimal_client_version.as_deref() {
        tracing::warn!(
            account = %local_account_id,
            client_version,
            required_minimal_client_version = required,
            model_count = drift.model_count,
            etag = etag.unwrap_or(""),
            "codex/models 检测到更高 minimal_client_version 客户端版本漂移"
        );
    }
}

async fn post_analytics<T: Serialize>(
    config: &CodexConfig,
    account: &Account,
    identity: &CodexIdentity,
    guard: &ProtocolGuard,
    event: &T,
    fence: Option<(&CompanionState, Option<u64>, u64, u64)>,
) -> Result<(), crate::transport::TransportError> {
    let is_stale = || -> bool {
        fence.is_some_and(|(st, req_rev, ep, ge)| {
            !st.is_request_current(&account.account_id, req_rev, ep)
                || guard.account_epoch(&account.account_id) != ge
        })
    };
    let expected_guard_epoch = fence.map(|(_, _, _, ge)| ge);
    if is_stale() {
        return Ok(());
    }
    if let Err(err) = guard.check_account_before_send(&account.account_id) {
        return Err(crate::transport::TransportError::Protocol(err.message));
    }
    let transport = config
        .transport_for_account(account)
        .map_err(|error| crate::transport::TransportError::Protocol(error.to_string()))?;
    let access_token = account
        .extra_str("access_token")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            crate::transport::TransportError::Protocol("codex analytics 缺少 access_token".to_owned())
        })?;
    let account_id = account
        .extra_str("chatgpt_account_id")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            crate::transport::TransportError::Protocol(
                "codex analytics 缺少 chatgpt_account_id".to_owned(),
            )
        })?;
    // 头的名字与顺序同 golden 抓包 + accept-encoding: zstd,gzip。
    let headers = vec![
        ("authorization".to_owned(), format!("Bearer {access_token}")),
        ("chatgpt-account-id".to_owned(), account_id.to_owned()),
        ("content-type".to_owned(), "application/json".to_owned()),
        ("originator".to_owned(), identity.originator.clone()),
        ("user-agent".to_owned(), identity.user_agent()),
        ("accept".to_owned(), "*/*".to_owned()),
        ("accept-encoding".to_owned(), "zstd,gzip".to_owned()),
    ];
    let body = serde_json::to_vec(&analytics::events::TrackEventsRequest { events: [event] })?;
    let started_at = Instant::now();
    let response = http::post(
        &format!("{}codex/analytics-events/events", config.chatgpt_base_url),
        headers,
        body,
        &transport,
    )
    .await?;
    let status = response.status;
    let resp_headers = response.headers.clone();
    log_response("codex/analytics-events/events", started_at, status);
    let body = read_body(response).await?;
    if is_stale() {
        return Ok(());
    }
    let _ = guard.inspect_headers_if_epoch(
        status,
        &resp_headers,
        gw_core::error::RequestDelivery::NotSubmitted,
        &account.account_id,
        expected_guard_epoch,
    );
    if !(200..300).contains(&status) {
        let req_key = format!("companion:analytics:{}", account.account_id);
        let _ = guard.inspect_http_error_for_request_if_epoch(
            status,
            &body,
            gw_core::error::RequestDelivery::NotSubmitted,
            &account.account_id,
            &req_key,
            expected_guard_epoch,
        );
        return Err(crate::transport::TransportError::UpstreamStatus {
            status,
            headers: resp_headers,
            message: String::from_utf8_lossy(&body).into_owned(),
        });
    }
    Ok(())
}

async fn read_body(
    response: crate::transport::http::HttpResponse,
) -> Result<Vec<u8>, crate::transport::TransportError> {
    tokio::time::timeout(BODY_TIMEOUT, response.into_bytes())
        .await
        .map_err(|_| crate::transport::TransportError::Timeout)?
}

fn log_response(path: &str, started_at: Instant, status: u16) {
    tracing::info!(
        path,
        status,
        duration_ms = started_at.elapsed().as_millis() as u64,
        "codex 伴随请求完成"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(state: Arc<CompanionState>) -> CompanionCtx {
        CompanionCtx {
            config: CodexConfig::default(),
            account: Arc::new(Account {
                account_id: "codex-test".to_owned(),
                provider: "codex".to_owned(),
                max_concurrency: 1,
                disabled: false,
                created_at: 0,
                extra: Default::default(),
            }),
            identity: CodexIdentity::generate("codex-test"),
            thread_id: "thread-full".to_owned(),
            enabled: true,
            state,
        }
    }

    #[tokio::test]
    async fn full_companion_queue_drops_without_leaking_thread_marker() {
        let state = Arc::new(CompanionState::new());
        state.pending.store(MAX_PENDING_TURNS, Ordering::SeqCst);
        let mut c = ctx(Arc::clone(&state));
        c.config.analytics_enabled = true;
        let facts = RequestFacts::from_body(
            r#"{"model":"gpt-6.2-sol","input":[],"client_metadata":{"turn_id":"t1","x-codex-turn-metadata":"{\"thread_id\":\"th\"}"}}"#,
            "gpt-6.2-sol",
        );
        begin_request(&c, facts.as_ref());
        assert_eq!(state.pending.load(Ordering::SeqCst), MAX_PENDING_TURNS);
        assert_eq!(state.thread_count(), 0);
    }

    #[tokio::test]
    async fn analytics_is_disabled_by_default_even_with_valid_facts() {
        let state = Arc::new(CompanionState::new());
        let facts = RequestFacts::from_body(
            r#"{"model":"gpt-6.2-sol","input":[],"client_metadata":{"turn_id":"t1","x-codex-turn-metadata":"{\"thread_id\":\"th\"}"}}"#,
            "gpt-6.2-sol",
        );
        let observer = SamplingObserver::new(ctx(Arc::clone(&state)), facts);
        drop(observer);
        assert_eq!(state.open_turns(), 0);
        assert_eq!(state.pending.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn observer_without_codex_facts_reports_nothing() {
        let state = Arc::new(CompanionState::new());
        let observer = SamplingObserver::new(ctx(Arc::clone(&state)), None);
        drop(observer);
        assert_eq!(state.open_turns(), 0);
        assert_eq!(state.pending.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn account_check_is_throttled_per_account_not_per_thread() {
        let state = CompanionState::new();
        let now = Instant::now();
        assert!(matches!(
            state.claim_account_check("acct-1", None, now),
            AccountCheckClaim::Claimed { .. }
        ));
        assert!(
            matches!(
                state.claim_account_check("acct-1", None, now),
                AccountCheckClaim::WaitInFlight(_)
            ),
            "在途去重且返回共享等待 watch 通道"
        );
        state.finish_account_check("acct-1", 0, Duration::from_secs(6 * 3600), true);
        assert!(
            matches!(
                state.claim_account_check("acct-1", None, now + Duration::from_secs(60)),
                AccountCheckClaim::Fresh
            ),
            "6~12h 冷却期内不同线程不应重打"
        );
        assert!(
            matches!(
                state.claim_account_check("acct-2", None, now),
                AccountCheckClaim::Claimed { .. }
            ),
            "其他账号互不影响"
        );
    }

    #[test]
    fn companion_headers_match_01773_capture() {
        let id = CodexIdentity::generate("hdr-test");
        let suffix = format!("({}; {})", id.originator, id.client_version);

        let check = accounts_check_headers("tok", "acct-1", &id);
        let check_names: Vec<&str> = check.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            check_names,
            vec![
                "user-agent",
                "authorization",
                "chatgpt-account-id",
                "accept",
                "accept-encoding",
            ],
            "wham/accounts/check 头顺序必须精确对齐 0.177.3 抓包"
        );
        assert_eq!(check[0].1, id.user_agent());
        assert!(
            check[0].1.contains(&suffix),
            "wham/accounts/check 稳态 UA 应与 0.178.0 真机一致带 (originator; version) 后缀: {}",
            check[0].1
        );
        assert_eq!(check[4].1, "zstd,gzip");

        let models = models_headers("tok", "acct-1", &id);
        let model_names: Vec<&str> = models.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            model_names,
            vec![
                "version",
                "authorization",
                "chatgpt-account-id",
                "originator",
                "user-agent",
                "accept",
                "accept-encoding",
            ],
            "codex/models 头顺序必须精确对齐 0.178.0 真机抓包"
        );
        assert_eq!(models[4].1, id.user_agent());
        assert!(
            models[4].1.contains(&suffix),
            "codex/models 稳态 UA 应与 0.178.0 真机一致带 (originator; version) 后缀: {}",
            models[4].1
        );
        assert_eq!(models[6].1, "zstd,gzip");
    }

    #[tokio::test]
    async fn non_2xx_accounts_check_aborts_before_models_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let seen_paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_paths);
        let upstream_task = tokio::spawn(async move {
            if let Ok((mut sock, _)) = upstream.accept().await {
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if let Some(path) = req.lines().next().and_then(|l| l.split_whitespace().nth(1)) {
                    seen_clone.lock().unwrap().push(path.to_owned());
                }
                let _ = sock
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                    .await;
            }
        });

        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let proxy_task = tokio::spawn(async move {
            if let Ok((mut client, _)) = proxy.accept().await {
                let mut buf = [0u8; 1024];
                let n = client.read(&mut buf).await.unwrap_or(0);
                let first = String::from_utf8_lossy(&buf[..n]);
                let target = first
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_owned();
                if let Ok(mut remote) = TcpStream::connect(target).await {
                    let _ = client
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await;
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
                }
            }
        });

        let mut account = Account {
            account_id: "codex-abort-test".to_owned(),
            provider: "codex".to_owned(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: Default::default(),
        };
        account.extra.insert(
            "proxy".to_owned(),
            serde_json::Value::String(format!("http://{proxy_addr}")),
        );
        account.extra.insert(
            "access_token".to_owned(),
            serde_json::Value::String("fake-tok".to_owned()),
        );
        account.extra.insert(
            "chatgpt_account_id".to_owned(),
            serde_json::Value::String("acct-1".to_owned()),
        );
        let config = CodexConfig {
            chatgpt_base_url: format!("http://{upstream_addr}/backend-api/"),
            ..CodexConfig::default()
        };
        let identity = CodexIdentity::generate("codex-abort-test");
        let guard = ProtocolGuard::new(CODEX_CLIENT_VERSION, false);
        let err = run_first_sequence(&config, &account, &identity, &guard, None, None, None)
            .await
            .expect_err("401 accounts/check 必须中止后续请求");
        assert_eq!(err.status_code(), Some(401));
        let _ = upstream_task.await;
        let _ = proxy_task.await;
        assert_eq!(
            *seen_paths.lock().unwrap(),
            vec!["/backend-api/wham/accounts/check".to_owned()],
            "accounts/check 非 2xx 后不得继续请求 codex/models"
        );
    }

    #[test]
    fn accounts_check_and_models_drift_parsers_extract_structured_signals() {
        let healthy = br#"{"accounts":{"acct-1":{"account":{"is_deactivated":false,"account_routing_override":null}}}}"#;
        assert_eq!(
            parse_accounts_check_drift("acct-1", healthy),
            AccountsCheckDrift {
                is_deactivated: false,
                has_routing_override: false,
            }
        );

        let drifted = br#"{"accounts":{"acct-1":{"account":{"is_deactivated":true,"account_routing_override":{"region":"eu"}}}}}"#;
        assert_eq!(
            parse_accounts_check_drift("acct-1", drifted),
            AccountsCheckDrift {
                is_deactivated: true,
                has_routing_override: true,
            }
        );

        assert_eq!(
            parse_accounts_check_drift("acct-1", b"not-json"),
            AccountsCheckDrift::default()
        );

        let models_ok = br#"{"models":[{"slug":"gpt-6.3-astra","minimal_client_version":"0.178.0"},{"slug":"gpt-5.4","minimal_client_version":"0.111.0"}]}"#;
        assert_eq!(
            parse_models_catalog_drift("0.178.0", models_ok),
            ModelsCatalogDrift {
                model_count: 2,
                higher_minimal_client_version: None,
            }
        );

        let models_drifted = br#"{"models":[{"slug":"a","minimal_client_version":"0.179.0"},{"slug":"b","minimal_client_version":"0.181.2"},{"slug":"c","minimal_client_version":"bad-ver"}]}"#;
        assert_eq!(
            parse_models_catalog_drift("0.178.0", models_drifted),
            ModelsCatalogDrift {
                model_count: 3,
                higher_minimal_client_version: Some("0.181.2".to_owned()),
            }
        );

        // Map 与 List 形态严格按 chatgpt_account_id 提取 plan_type，绝不串读无关工作区，且拒绝脏值
        let map_body = br#"{"accounts":{"ws-1":{"account":{"plan_type":"ProLite"}},"ws-2":{"account":{"plan_type":"free"}}}}"#;
        assert_eq!(extract_accounts_check_plan_type("ws-1", map_body).as_deref(), Some("prolite"));
        assert_eq!(extract_accounts_check_plan_type("ws-missing", map_body), None);

        let list_body = br#"{"accounts":[{"id":"ws-a","plan_type":"plus"},{"id":"ws-b","plan_type":"evil space!"}]}"#;
        assert_eq!(extract_accounts_check_plan_type("ws-a", list_body).as_deref(), Some("plus"));
        assert_eq!(extract_accounts_check_plan_type("ws-b", list_body), None);
        assert_eq!(extract_accounts_check_plan_type("ws-other", list_body), None);
    }

    #[tokio::test]
    async fn begin_request_gated_waits_for_cold_start_and_fails_open_on_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        async fn spawn_local_proxy() -> std::net::SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((mut client, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = client.read(&mut buf).await.unwrap_or(0);
                        let first = String::from_utf8_lossy(&buf[..n]);
                        let target = first
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("")
                            .to_owned();
                        if let Ok(mut remote) = TcpStream::connect(target).await {
                            let _ = client
                                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                                .await;
                            let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
                        }
                    });
                }
            });
            addr
        }

        // Part 1: 正常冷启必须等 wham/accounts/check 与 codex/models 都完成后才返回
        let fast = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fast_addr = fast.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen);
        tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut sock, _)) = fast.accept().await {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if let Some(path) = req.lines().next().and_then(|l| l.split_whitespace().nth(1))
                    {
                        seen_srv.lock().unwrap().push(path.to_owned());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let body = if req.contains("/wham/accounts/check") {
                        r#"{"accounts":{"acct-fast":{"account":{"account_id":"acct-fast","is_deactivated":false}}},"account_ordering":["acct-fast"]}"#
                    } else {
                        r#"{"models":[{"slug":"gpt-5.4","minimal_client_version":"0.178.0"}]}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
        });

        let proxy_addr = spawn_local_proxy().await;
        let state = Arc::new(CompanionState::new());
        let mut account = Account {
            account_id: "codex-gate-fast".to_owned(),
            provider: "codex".to_owned(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: Default::default(),
        };
        account.extra.insert(
            "proxy".to_owned(),
            serde_json::Value::String(format!("http://{proxy_addr}")),
        );
        account.extra.insert(
            "access_token".to_owned(),
            serde_json::Value::String("tok-fast".to_owned()),
        );
        account.extra.insert(
            "chatgpt_account_id".to_owned(),
            serde_json::Value::String("acct-fast".to_owned()),
        );
        let c = CompanionCtx {
            config: CodexConfig {
                chatgpt_base_url: format!("http://{fast_addr}/backend-api/"),
                ..CodexConfig::default()
            },
            account: Arc::new(account),
            identity: CodexIdentity::generate("codex-gate-fast"),
            thread_id: "th-fast".to_owned(),
            enabled: true,
            state: Arc::clone(&state),
        };
        begin_request_gated(&c, None, COLD_START_COMPANION_WAIT_BUDGET).await;
        let models_path = format!(
            "/backend-api/codex/models?client_version={}",
            crate::identity::CODEX_CLIENT_VERSION
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                "/backend-api/wham/accounts/check".to_owned(),
                models_path,
            ],
            "冷启动门控返回前必须已完成 accounts/check -> models 顺序调用"
        );

        // Part 2: 慢上游超过等待预算时 fail-open 放行，不得拖慢主请求
        let slow = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_addr = slow.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((_sock, _)) = slow.accept().await {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        let mut slow_acct = (*c.account).clone();
        slow_acct.account_id = "codex-gate-slow".to_owned();
        let c_slow = CompanionCtx {
            config: CodexConfig {
                chatgpt_base_url: format!("http://{slow_addr}/backend-api/"),
                ..CodexConfig::default()
            },
            account: Arc::new(slow_acct),
            identity: CodexIdentity::generate("codex-gate-slow"),
            thread_id: "th-slow".to_owned(),
            enabled: true,
            state: Arc::new(CompanionState::new()),
        };
        let started = Instant::now();
        begin_request_gated(&c_slow, None, Duration::from_millis(60)).await;
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "慢控制面超时后必须立即 fail-open 放行: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn slice2_b10_concurrent_second_request_waits_for_in_flight_cold_start_check() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        async fn spawn_local_proxy() -> std::net::SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((mut client, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = client.read(&mut buf).await.unwrap_or(0);
                        let first = String::from_utf8_lossy(&buf[..n]);
                        let target = first
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("")
                            .to_owned();
                        if let Ok(mut remote) = TcpStream::connect(target).await {
                            let _ = client
                                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                                .await;
                            let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
                        }
                    });
                }
            });
            addr
        }

        assert_eq!(COLD_START_COMPANION_WAIT_BUDGET, Duration::from_millis(4_500));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let check_hits = Arc::new(AtomicUsize::new(0));
        let check_hits_srv = Arc::clone(&check_hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = Arc::clone(&check_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    if path.contains("/wham/accounts/check") {
                        hits.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(220)).await;
                        let body = r#"{"accounts":{"acct-conc":{"account":{"account_id":"acct-conc","is_deactivated":false}}},"account_ordering":["acct-conc"]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: __cf_bm=shared_cookie; Path=/; HttpOnly; Secure\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let body = r#"{"models":[]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let proxy_addr = spawn_local_proxy().await;
        let state = Arc::new(CompanionState::new());
        let mut account = Account {
            account_id: "codex-gate-concurrent".to_owned(),
            provider: "codex".to_owned(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: Default::default(),
        };
        account.extra.insert(
            "proxy".to_owned(),
            serde_json::Value::String(format!("http://{proxy_addr}")),
        );
        account.extra.insert(
            "access_token".to_owned(),
            serde_json::Value::String("tok-conc".to_owned()),
        );
        account.extra.insert(
            "chatgpt_account_id".to_owned(),
            serde_json::Value::String("acct-conc".to_owned()),
        );
        let account = Arc::new(account);
        let mk_ctx = |thread: &str| CompanionCtx {
            config: CodexConfig {
                chatgpt_base_url: format!("http://{addr}/backend-api/"),
                ..CodexConfig::default()
            },
            account: Arc::clone(&account),
            identity: CodexIdentity::generate("codex-gate-concurrent"),
            thread_id: thread.to_owned(),
            enabled: true,
            state: Arc::clone(&state),
        };
        let c1 = mk_ctx("th-1");
        let c2 = mk_ctx("th-2");

        let t0 = Instant::now();
        let (e1, e2) = tokio::join!(
            async {
                begin_request_gated(&c1, None, Duration::from_millis(1_500)).await;
                t0.elapsed()
            },
            async {
                tokio::time::sleep(Duration::from_millis(25)).await;
                begin_request_gated(&c2, None, Duration::from_millis(1_500)).await;
                t0.elapsed()
            }
        );
        assert_eq!(
            check_hits.load(Ordering::SeqCst),
            1,
            "同账号并发冷启只应发 1 次 wham/accounts/check"
        );
        assert!(
            e1 >= Duration::from_millis(180) && e2 >= Duration::from_millis(180),
            "第 2 个并发请求必须共享等待在途 accounts/check 完成，不得 0ms 抢跑 (e1={e1:?}, e2={e2:?})"
        );
    }

    #[tokio::test]
    async fn round3_slice2_reset_account_epoch_blocks_stale_in_flight_check() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        async fn spawn_local_proxy() -> std::net::SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((mut client, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = client.read(&mut buf).await.unwrap_or(0);
                        let first = String::from_utf8_lossy(&buf[..n]);
                        let target = first
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("")
                            .to_owned();
                        if let Ok(mut remote) = TcpStream::connect(target).await {
                            let _ = client
                                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                                .await;
                            let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
                        }
                    });
                }
            });
            addr
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let check_hits = Arc::new(AtomicUsize::new(0));
        let check_hits_srv = Arc::clone(&check_hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = Arc::clone(&check_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    if path.contains("/wham/accounts/check") {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let is_old = req.to_ascii_lowercase().contains("chatgpt-account-id: ws-old");
                        if is_old {
                            tokio::time::sleep(Duration::from_millis(220)).await;
                        }
                        let body = if is_old {
                            r#"{"accounts":{"ws-old":{"account":{"account_id":"ws-old","is_deactivated":true,"plan_type":"plus"}}},"account_ordering":["ws-old"]}"#
                        } else {
                            r#"{"accounts":{"ws-new":{"account":{"account_id":"ws-new","is_deactivated":false,"plan_type":"pro"}}},"account_ordering":["ws-new"]}"#
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let body = r#"{"models":[{"slug":"gpt-5.4","minimal_client_version":"0.178.0"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let proxy_addr = spawn_local_proxy().await;
        let guard = Arc::new(ProtocolGuard::new("0.178.0", false));
        let state = Arc::new(CompanionState::with_guard(Arc::clone(&guard)));
        let mk_acct = |ws: &str, rt: &str| {
            let mut a = Account {
                account_id: "codex-epoch-race".to_owned(),
                provider: "codex".to_owned(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: Default::default(),
            };
            a.extra.insert(
                "proxy".to_owned(),
                Value::String(format!("http://{proxy_addr}")),
            );
            a.extra.insert("access_token".to_owned(), Value::String(format!("at-{ws}")));
            a.extra.insert("refresh_token".to_owned(), Value::String(rt.to_owned()));
            a.extra.insert("chatgpt_account_id".to_owned(), Value::String(ws.to_owned()));
            Arc::new(a)
        };
        let mk_ctx = |acct: Arc<Account>, thread: &str| CompanionCtx {
            config: CodexConfig {
                chatgpt_base_url: format!("http://{addr}/backend-api/"),
                ..CodexConfig::default()
            },
            account: acct,
            identity: CodexIdentity::generate("codex-epoch-race"),
            thread_id: thread.to_owned(),
            enabled: true,
            state: Arc::clone(&state),
        };

        let old_ctx = mk_ctx(mk_acct("ws-old", "rt-old"), "th-old");
        let new_ctx = mk_ctx(mk_acct("ws-new", "rt-new"), "th-new");

        // 1) 启动旧凭据冷启检查（服务端阻塞 220ms 才返回 is_deactivated=true）
        let old_handle = tokio::spawn(async move {
            begin_request_gated(&old_ctx, None, Duration::from_millis(500)).await;
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        // 2) 旧检查仍在途时原地换绑重置账号（推进 epoch）
        state.reset_account("codex-epoch-race");
        // 3) 立即用新凭据发起冷启检查
        begin_request_gated(&new_ctx, None, Duration::from_millis(1_500)).await;
        old_handle.await.unwrap();
        // 等待旧任务彻底结束
        tokio::time::sleep(Duration::from_millis(260)).await;

        assert!(
            check_hits.load(Ordering::SeqCst) >= 2,
            "换绑重置后新凭据必须立即执行独立冷启检查，不得被旧检查冷却吞掉"
        );
        assert!(
            guard.check_account_before_send("codex-epoch-race").is_ok(),
            "旧代际在途检查延迟返回的 is_deactivated=true 绝不得隔离换绑后的新健康凭据"
        );
        let drained = state.drain_extra_updates();
        let plan = drained
            .iter()
            .find(|(id, _)| id == "codex-epoch-race")
            .and_then(|(_, d)| d.get("plan_type"))
            .and_then(Value::as_str);
        assert_eq!(
            plan,
            Some("pro"),
            "待写增量只能保留新凭据 pro，绝不得被旧代际 plus 污染"
        );
    }

    #[tokio::test]
    async fn round4_slice2_stale_proxy_rev_and_observer_epoch_fence() {
        let guard = Arc::new(ProtocolGuard::new("0.178.0", false));
        let state = Arc::new(CompanionState::with_guard(Arc::clone(&guard)));
        state.set_analytics_enabled(true);

        // 1) P1-1: 落后于 authoritative_rev 的旧请求必须被 claim_account_check 静默拒绝，不写冷却/退避
        state.set_authoritative_rev("acct-rev", 5);
        assert!(matches!(
            state.claim_account_check("acct-rev", Some(4), Instant::now()),
            AccountCheckClaim::Stale
        ));
        let mut stale_ctx = ctx(Arc::clone(&state));
        Arc::make_mut(&mut stale_ctx.account).account_id = "acct-rev".to_owned();
        stale_ctx.config.transport.proxy_generation = Some(4);
        assert!(
            begin_request_inner(&stale_ctx, None, true).is_none(),
            "旧 revision 请求不得认领伴随检查或污染新代际状态"
        );
        // 新 revision 仍可立即正常认领
        assert!(matches!(
            state.claim_account_check("acct-rev", Some(5), Instant::now()),
            AccountCheckClaim::Claimed { .. }
        ));

        // 2) P1-2: SamplingObserver 在构造时捕获 epoch；若中途 reset_account，收尾时绝不写入 TurnTracker 或发事件
        let mut obs_ctx = ctx(Arc::clone(&state));
        Arc::make_mut(&mut obs_ctx.account).account_id = "acct-obs".to_owned();
        obs_ctx.config.analytics_enabled = true;
        obs_ctx.config.transport.proxy_generation = Some(2);
        state.set_authoritative_rev("acct-obs", 2);
        let facts = RequestFacts::from_body(
            r#"{"model":"gpt-6.3-astra","input":[],"client_metadata":{"turn_id":"t-obs","x-codex-turn-metadata":"{\"thread_id\":\"th-obs\"}"}}"#,
            "gpt-6.3-astra",
        );
        let observer = SamplingObserver::new(obs_ctx, facts);
        state.reset_account("acct-obs");
        observer.finish(None);
        assert_eq!(state.open_turns(), 0);
        assert_eq!(state.pending.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn round5_slice2_proxy_rev_bump_releases_in_flight_and_guard_reset_skips_models_ttl() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        async fn spawn_local_proxy() -> std::net::SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((mut client, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = client.read(&mut buf).await.unwrap_or(0);
                        let first = String::from_utf8_lossy(&buf[..n]);
                        let target = first
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("")
                            .to_owned();
                        if let Ok(mut remote) = TcpStream::connect(target).await {
                            let _ = client
                                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                                .await;
                            let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
                        }
                    });
                }
            });
            addr
        }

        // 1) RAII ClaimGuard: 仅提升 authoritative_rev（不调 reset_account）使在途任务提前退出，
        //    必须自动释放 in_flight 并唤醒等待者，绝不永久泄漏造成后续请求次次 4.5s 超时。
        let proxy_addr = spawn_local_proxy().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                tokio::time::sleep(Duration::from_millis(120)).await;
                let body = r#"{"accounts":{"ws-1":{"account":{"plan_type":"plus"}}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"models":[{"slug":"gpt-6.3-astra","minimal_client_version":"0.178.0","use_responses_lite":true}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let guard = Arc::new(ProtocolGuard::new("0.178.0", false));
        let state = Arc::new(CompanionState::with_guard(Arc::clone(&guard)));
        state.set_authoritative_rev("acct-r5-leak", 1);

        let mut c = ctx(Arc::clone(&state));
        let acct_mut = Arc::make_mut(&mut c.account);
        acct_mut.account_id = "acct-r5-leak".to_owned();
        acct_mut
            .extra
            .insert("access_token".to_owned(), Value::String("at-r5".to_owned()));
        acct_mut
            .extra
            .insert("refresh_token".to_owned(), Value::String("rt-r5".to_owned()));
        acct_mut
            .extra
            .insert("chatgpt_account_id".to_owned(), Value::String("ws-1".to_owned()));
        acct_mut
            .extra
            .insert("proxy".to_owned(), Value::String(format!("http://{proxy_addr}")));
        c.config.chatgpt_base_url = format!("http://{addr}/backend-api/");
        c.config.transport.proxy_generation = Some(1);

        let mut rx = begin_request_inner(&c, None, true).expect("rev=1 应认领");
        tokio::time::sleep(Duration::from_millis(30)).await;
        // 仅推进 authoritative_rev（模拟仅切代理且未调 reset_account），验证 RAII Drop 兜底释放 in_flight
        state.set_authoritative_rev("acct-r5-leak", 2);
        let woke = tokio::time::timeout(Duration::from_millis(500), rx.wait_for(|done| *done)).await;
        assert!(matches!(woke, Ok(Ok(_))), "P1-1: 提前退出的在途任务必须通过 RAII 唤醒并发等待者: {woke:?}");
        assert!(
            matches!(
                state.claim_account_check("acct-r5-leak", Some(2), Instant::now()),
                AccountCheckClaim::Claimed { .. }
            ),
            "P1-1: 提前退出后 in_flight 必须已释放，rev=2 可立即重新认领"
        );

        // 2) reset_account_check 重置检查槽位与 epoch，但保留 account_plan_types
        let acct = Arc::clone(&c.account);
        let ep_before = state.account_epoch("acct-r5-leak");
        state.record_account_plan_type_if_epoch(&acct, "pro".to_owned(), Some(ep_before));
        state.reset_account_check("acct-r5-leak");
        assert!(state.account_epoch("acct-r5-leak") > ep_before);
        let rt_fp = acct
            .extra_str("refresh_token")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(gw_core::error::credential_refresh_token_fp);
        assert_eq!(state.plan_type_for("acct-r5-leak", rt_fp).as_deref(), Some("pro"));
        assert!(matches!(
            state.claim_account_check("acct-r5-leak", Some(2), Instant::now()),
            AccountCheckClaim::Claimed { .. }
        ));

        // 3) P2-3: 并发 guard.reset() 导致 record_models_catalog_if_epoch 返回 false
        let old_guard_epoch = guard.account_epoch("acct-r5-models");
        guard.reset();
        assert!(
            !guard.record_models_catalog_if_epoch(
                "acct-r5-models",
                "0.178.0",
                200,
                &[],
                None,
                br#"{"models":[{"slug":"gpt-6.3-astra","use_responses_lite":true}]}"#,
                Some(old_guard_epoch),
            ),
            "P2-3: guard.reset() 后旧代际 record_models_catalog_if_epoch 必须返回 false"
        );
    }
}
