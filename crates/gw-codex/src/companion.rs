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
use crate::guard::ProtocolGuard;
use crate::identity::{CodexIdentity, CODEX_CLIENT_VERSION};
use crate::transport::http;
use crate::transport::stream::{SseEvent, Usage};

const MAX_PENDING_TURNS: usize = 64;
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// 伴随初始化失败时的短退避，防止故障/401 账号被每个请求反复轰炸。
const CHECK_FAILURE_BACKOFF: Duration = Duration::from_secs(5 * 60);

const ANALYTICS_FORCE_OFF: u8 = 1;
const ANALYTICS_FORCE_ON: u8 = 2;

struct AccountCheckState {
    next_allowed_at: Instant,
    in_flight: bool,
}

pub struct CompanionState {
    sent: Mutex<HashSet<(String, String)>>,
    account_checks: Mutex<HashMap<String, AccountCheckState>>,
    gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    accounts: Mutex<HashMap<String, Account>>,
    /// 最近一次 `wham/accounts/check` 观察到的 `plan_type`（按 RT 指纹隔离，防原地换绑串档位）。
    account_plan_types: Mutex<HashMap<String, (Option<u64>, String)>>,
    /// 待由 `CodexProvider::poll_token_updates()` 汇聚落库的非凭据元数据增量（如 `plan_type` / `subscription_title`）。
    extra_updates: Mutex<HashMap<String, BTreeMap<String, Value>>>,
    turns: Mutex<TurnTracker>,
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
            account_checks: Mutex::new(HashMap::new()),
            gates: Mutex::new(HashMap::new()),
            accounts: Mutex::new(HashMap::new()),
            account_plan_types: Mutex::new(HashMap::new()),
            extra_updates: Mutex::new(HashMap::new()),
            turns: Mutex::new(TurnTracker::default()),
            pending: AtomicUsize::new(0),
            analytics_override: AtomicU8::new(0),
            guard,
        }
    }

    pub(crate) fn plan_type_for(&self, account_id: &str, rt_fp: Option<u64>) -> Option<String> {
        self.account_plan_types
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(account_id)
            .filter(|(stored_rt_fp, _)| *stored_rt_fp == rt_fp)
            .map(|(_, plan)| plan.clone())
    }

    pub(crate) fn clear_account_plan(&self, account_id: &str) {
        self.account_plan_types
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(account_id);
        self.extra_updates
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(account_id);
    }

    pub(crate) fn record_account_plan_type(&self, account: &Account, plan_type: String) {
        let rt_fp = account
            .extra_str("refresh_token")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(gw_core::error::credential_refresh_token_fp);
        self.account_plan_types
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(account.account_id.clone(), (rt_fp, plan_type.clone()));

        let cur_plan = account
            .extra_str("plan_type")
            .and_then(crate::auth::normalize_plan_type);
        let title = crate::quota::plan_display_name(&plan_type);
        let cur_title = account
            .extra_str("subscription_title")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if cur_plan.as_deref() != Some(plan_type.as_str()) || cur_title != Some(title.as_str()) {
            let mut updates = self
                .extra_updates
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let entry = updates.entry(account.account_id.clone()).or_default();
            entry.insert("plan_type".to_owned(), Value::String(plan_type));
            entry.insert("subscription_title".to_owned(), Value::String(title));
        }
    }

    pub(crate) fn drain_extra_updates(&self) -> Vec<(String, BTreeMap<String, Value>)> {
        std::mem::take(
            &mut *self
                .extra_updates
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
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

    pub fn update_account(&self, account: &Account) {
        self.accounts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(account.account_id.clone(), account.clone());
    }

    /// 按 `account_id` 尝试认领一次 `accounts/check + models` 伴随检查名额。
    /// 若该账号仍在 TTL 冷却期内或已有检查在途，返回 `false`。
    fn claim_account_check(&self, account_id: &str, now: Instant) -> bool {
        let mut checks = self
            .account_checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(entry) = checks.get_mut(account_id) {
            if entry.in_flight || now < entry.next_allowed_at {
                return false;
            }
            entry.in_flight = true;
            return true;
        }
        checks.insert(
            account_id.to_owned(),
            AccountCheckState {
                next_allowed_at: now,
                in_flight: true,
            },
        );
        true
    }

    /// 完成一次伴随检查：成功进入 1x~2x `base_ttl`（默认 6~12h）抖动冷却，失败短退避。
    fn finish_account_check(&self, account_id: &str, base_ttl: Duration, succeeded: bool) {
        let mut checks = self
            .account_checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let cooldown = if succeeded {
            jittered_ttl(account_id, base_ttl)
        } else {
            CHECK_FAILURE_BACKOFF.min(base_ttl.max(Duration::from_secs(1)))
        };
        checks.insert(
            account_id.to_owned(),
            AccountCheckState {
                next_allowed_at: Instant::now() + cooldown,
                in_flight: false,
            },
        );
    }

    /// 队列满放弃时立即回退 in-flight 标记，不阻塞下次检查。
    fn release_account_check(&self, account_id: &str) {
        let mut checks = self
            .account_checks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(entry) = checks.get_mut(account_id) {
            entry.in_flight = false;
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

    fn account(&self, account_id: &str) -> Option<Account> {
        self.accounts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(account_id)
            .cloned()
    }

    fn record_sampling(
        &self,
        account_id: &str,
        facts: &RequestFacts,
        observation: SamplingObservation,
    ) -> Vec<TurnRecord> {
        self.turns
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .record(account_id, facts, observation)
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

/// 冷启动首次 `accounts/check + models` 等待预算（超时即放行主请求，绝不阻断推理）。
pub const COLD_START_COMPANION_WAIT_BUDGET: Duration = Duration::from_millis(1_500);

/// 请求开始（异步无阻塞入口，保留兼容）。
pub fn begin_request(ctx: &CompanionCtx, facts: Option<&RequestFacts>) {
    let _ = begin_request_inner(ctx, facts, false);
}

/// 请求开始（冷启动控制面有序门控）：
/// - 若账号首次冷启（或 6~12h TTL 过期）需补发 `wham/accounts/check` 与 `codex/models`，
///   在建 WS 前最多等待 `cold_start_budget`（默认 1.5s），使控制面顺序与 Cloudflare Cookie 注入
///   对齐官方 `codex-cli 0.178.0`；超时或失败均 fail-open 不阻断主推理流。
pub async fn begin_request_gated(
    ctx: &CompanionCtx,
    facts: Option<&RequestFacts>,
    cold_start_budget: Duration,
) {
    let Some(ready_rx) = begin_request_inner(ctx, facts, !cold_start_budget.is_zero()) else {
        return;
    };
    let _ = tokio::time::timeout(cold_start_budget, ready_rx).await;
}

fn begin_request_inner(
    ctx: &CompanionCtx,
    facts: Option<&RequestFacts>,
    want_ready_signal: bool,
) -> Option<tokio::sync::oneshot::Receiver<()>> {
    if !ctx.enabled {
        return None;
    }
    let state = &ctx.state;
    let account_id = ctx.account.account_id.clone();
    state.update_account(&ctx.account);

    let needs_check = state.claim_account_check(&account_id, Instant::now());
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

    if !needs_check && !first_thread {
        return None;
    }
    if !state.reserve() {
        if needs_check {
            state.release_account_check(&account_id);
        }
        if first_thread {
            state.remove_thread(&account_id, &ctx.thread_id);
        }
        tracing::warn!(account = %account_id, thread = %ctx.thread_id, "codex 伴随队列已满，丢弃初始化请求");
        return None;
    }
    let (ready_tx, ready_rx) = if needs_check && want_ready_signal {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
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
        let gate = ctx.state.gate(&account_id);
        let _gate = gate.lock().await;
        let Some(account) = ctx.state.account(&account_id) else {
            if needs_check {
                ctx.state.release_account_check(&account_id);
            }
            if let Some(tx) = ready_tx {
                let _ = tx.send(());
            }
            tracing::warn!(account = %account_id, "codex 伴随请求执行时账号不存在，丢弃");
            return;
        };
        if needs_check {
            let res = run_first_sequence(
                &ctx.config,
                &account,
                &ctx.identity,
                ctx.state.protocol_guard(),
                Some(&ctx.state),
            )
            .await;
            match res {
                Ok(()) => {
                    ctx.state
                        .finish_account_check(&account_id, ctx.config.companion_check_ttl, true);
                }
                Err(error) => {
                    ctx.state
                        .finish_account_check(&account_id, ctx.config.companion_check_ttl, false);
                    if let Some(tx) = ready_tx {
                        let _ = tx.send(());
                    }
                    tracing::warn!(
                        account = %account.account_id,
                        error = %error,
                        "codex 账号伴随初始化请求失败，中止后续步骤"
                    );
                    return;
                }
            }
            if let Some(tx) = ready_tx {
                let _ = tx.send(());
            }
        }
        if let Some(event) = thread_event {
            if let Err(error) = post_analytics(&ctx.config, &account, &ctx.identity, &event).await {
                tracing::warn!(
                    account = %account.account_id,
                    error = %error,
                    "codex_thread_initialized 发送失败"
                );
            }
        }
    });
    ready_rx
}

/// 随流式转发记下本次采样;[`Self::finish`] 或被丢弃(客户端断开)时交给分轮累计器。
pub struct SamplingObserver {
    ctx: Option<CompanionCtx>,
    facts: Option<RequestFacts>,
    observation: SamplingObservation,
}

impl SamplingObserver {
    pub fn new(ctx: CompanionCtx, facts: Option<RequestFacts>) -> Self {
        let facts = if ctx.analytics_enabled() { facts } else { None };
        Self {
            ctx: Some(ctx),
            facts,
            observation: SamplingObservation::new(analytics::facts::now_unix_ms()),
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
            self.observation.output_tokens = usage.output_tokens;
            self.observation.reasoning_output_tokens = usage.reasoning_output_tokens.unwrap_or(0);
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
        let finished = ctx
            .state
            .record_sampling(&ctx.account.account_id, &facts, observation);
        for record in finished {
            spawn_turn_event(&ctx, record);
        }
    }
}

impl Drop for SamplingObserver {
    fn drop(&mut self) {
        // 没走到 finish:客户端断开(默认终态 ClientAborted)或上游出错(已 fail())。
        self.report();
    }
}

fn spawn_turn_event(ctx: &CompanionCtx, record: TurnRecord) {
    if !ctx.analytics_enabled() {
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
        let Some(account) = ctx.state.account(&account_id) else {
            return;
        };
        if let Err(error) = post_analytics(&ctx.config, &account, &ctx.identity, &event).await {
            tracing::warn!(account = %account.account_id, error = %error, "codex_turn_event 发送失败");
        }
    });
}

/// 构造 `wham/accounts/check` 请求头（对齐 0.177.3 抓包精确顺序：`user-agent`（无 `(originator; version)` 后缀）
/// -> `authorization` -> `chatgpt-account-id` -> `accept` -> `accept-encoding`，无 `originator`）。
pub(crate) fn accounts_check_headers(
    access_token: &str,
    account_id: &str,
    identity: &CodexIdentity,
) -> Vec<(String, String)> {
    vec![
        ("user-agent".to_owned(), identity.user_agent_without_suffix()),
        ("authorization".to_owned(), format!("Bearer {access_token}")),
        ("chatgpt-account-id".to_owned(), account_id.to_owned()),
        ("accept".to_owned(), "*/*".to_owned()),
        ("accept-encoding".to_owned(), "zstd,gzip".to_owned()),
    ]
}

/// 构造 `codex/models` 请求头（对齐 0.177.3 抓包：UA 不带 `(originator; version)` 后缀，带 `accept-encoding: zstd,gzip`）。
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
        ("user-agent".to_owned(), identity.user_agent_without_suffix()),
        ("accept".to_owned(), "*/*".to_owned()),
        ("accept-encoding".to_owned(), "zstd,gzip".to_owned()),
    ]
}

async fn run_first_sequence(
    config: &CodexConfig,
    account: &Account,
    identity: &CodexIdentity,
    guard: &ProtocolGuard,
    state: Option<&CompanionState>,
) -> Result<(), crate::transport::TransportError> {
    if let Err(err) = guard.check_lane_before_send() {
        return Err(crate::transport::TransportError::Protocol(err.message));
    }
    let transport = config
        .transport_for_account(account)
        .map_err(|error| crate::transport::TransportError::Protocol(error.to_string()))?;
    let access_token = account.extra_str("access_token").unwrap_or_default();
    let account_id = account.extra_str("chatgpt_account_id").unwrap_or_default();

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
    let account_healthy = guard.record_accounts_check(
        &account.account_id,
        account_id,
        status,
        &check_headers,
        &body,
    );
    if !(200..300).contains(&status) {
        return Err(crate::transport::TransportError::UpstreamStatus {
            status,
            message: String::from_utf8_lossy(&body).into_owned(),
        });
    }
    inspect_accounts_check_drift(&account.account_id, account_id, &body);
    if let Some(state) = state {
        if let Some(plan_type) = extract_accounts_check_plan_type(account_id, &body) {
            state.record_account_plan_type(account, plan_type);
        }
    }
    if !account_healthy {
        // 账号已被 accounts/check 协议守卫隔离（is_deactivated / account_routing_override 等），
        // 立即中止后续 codex/models，不再发多余上游请求。
        return Ok(());
    }

    let started_at = Instant::now();
    let response = http::get(
        &format!(
            "{}codex/models?client_version={}",
            config.chatgpt_base_url, identity.client_version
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
    guard.record_models_catalog(
        &account.account_id,
        &identity.client_version,
        status,
        &models_resp_headers,
        etag.as_deref(),
        &body,
    );
    if !(200..300).contains(&status) {
        return Err(crate::transport::TransportError::UpstreamStatus {
            status,
            message: String::from_utf8_lossy(&body).into_owned(),
        });
    }
    inspect_models_catalog_drift(
        &account.account_id,
        &identity.client_version,
        etag.as_deref(),
        &body,
    );
    Ok(())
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
                return map.get(target_id).and_then(read_entry);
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
        if let Some(min_v) = m
            .get("minimal_client_version")
            .and_then(serde_json::Value::as_str)
        {
            if let (Some(c), Some(req)) = (cur, parse_semver_triple(min_v)) {
                if req > c && max_higher.as_ref().is_none_or(|(best, _)| req > *best) {
                    max_higher = Some((req, min_v.to_owned()));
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
    event: &T,
) -> Result<(), crate::transport::TransportError> {
    let transport = config
        .transport_for_account(account)
        .map_err(|error| crate::transport::TransportError::Protocol(error.to_string()))?;
    let access_token = account.extra_str("access_token").unwrap_or_default();
    let account_id = account.extra_str("chatgpt_account_id").unwrap_or_default();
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
    log_response("codex/analytics-events/events", started_at, status);
    let body = read_body(response).await?;
    if !(200..300).contains(&status) {
        return Err(crate::transport::TransportError::UpstreamStatus {
            status,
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
        assert_eq!(state.turns.lock().unwrap().open_turns(), 0);
        assert_eq!(state.pending.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn observer_without_codex_facts_reports_nothing() {
        let state = Arc::new(CompanionState::new());
        let observer = SamplingObserver::new(ctx(Arc::clone(&state)), None);
        drop(observer);
        assert_eq!(state.turns.lock().unwrap().open_turns(), 0);
        assert_eq!(state.pending.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn account_check_is_throttled_per_account_not_per_thread() {
        let state = CompanionState::new();
        let now = Instant::now();
        assert!(state.claim_account_check("acct-1", now));
        assert!(!state.claim_account_check("acct-1", now), "在途去重");
        state.finish_account_check("acct-1", Duration::from_secs(6 * 3600), true);
        assert!(
            !state.claim_account_check("acct-1", now + Duration::from_secs(60)),
            "6~12h 冷却期内不同线程不应重打"
        );
        assert!(state.claim_account_check("acct-2", now), "其他账号互不影响");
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
        assert_eq!(check[0].1, id.user_agent_without_suffix());
        assert!(
            !check[0].1.contains(&suffix),
            "wham/accounts/check UA 不应带 (originator; version) 后缀: {}",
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
            "codex/models 头顺序必须精确对齐 0.177.3 抓包"
        );
        assert_eq!(models[4].1, id.user_agent_without_suffix());
        assert!(
            !models[4].1.contains(&suffix),
            "codex/models UA 不应带 (originator; version) 后缀: {}",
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
        let err = run_first_sequence(&config, &account, &identity, &guard, None)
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
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        )
                        .await;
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
}
