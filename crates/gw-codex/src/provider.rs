use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use gw_core::account::{Account, FieldSpec, FieldType};
use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use gw_core::model::ModelInfo;
use gw_core::provider::{
    AccountQuota, CallCtx, ChatRequest, ChatStream, ChatUsage, NativeDiagnostics, NativeItem,
    NativeRequest, NativeStream, Provider, QuotaSnapshot,
};
use serde_json::Value;

use crate::auth::{
    account_jwt_plan_type, map_transport_error, map_transport_error_with_guard, normalize_plan_type,
    refresh_account_with_identity_and_guard, RefreshReason,
};
use crate::companion;
use crate::config::CodexConfig;
use crate::diag::CodexDiagSnapshot;
use crate::guard::{logical_request_key, ProtocolGuard};
use crate::identity::{
    is_dynamic_client_mode, parse_account_client_mode_override, resolve_control_plane_client_mode,
    resolve_effective_client_mode, CodexClientMode, CodexClientModePolicy, CodexIdentity,
    CODEX_CLIENT_VERSION,
};
use crate::quota::{
    fetch_account_quota_with_options, plan_display_name, stamp_windows_observed_at,
    windows_from_snapshots,
};
use crate::translator::{
    detect_client_flavor, translate_request_with_ownership, SessionAccountTracker, TranslateOptions,
};
#[cfg(test)]
use crate::transport::session::preflight_validate_session_request;
use crate::transport::session::{
    preflight_validate_session_request_with_options, CodexSessionManager, SessionRequest,
};
use crate::transport::stream::{
    rate_limits_from_event, rate_limits_from_headers, RateLimitSnapshot,
};
use crate::transport::{AccountTransportPool, TransportConfig};

static ACCOUNT_SCHEMA: &[FieldSpec] = &[
    FieldSpec::new("access_token", "Access Token", FieldType::Password, true),
    FieldSpec::new("refresh_token", "Refresh Token", FieldType::Password, true),
    FieldSpec::new("id_token", "ID Token", FieldType::Password, true),
    FieldSpec::new(
        "chatgpt_account_id",
        "ChatGPT Account ID",
        FieldType::String,
        true,
    ),
    FieldSpec::new("expires_at", "Expires At", FieldType::String, false),
    FieldSpec::new("proxy", "HTTP/HTTPS 代理（必填）", FieldType::String, true),
    FieldSpec::new(
        "codex_installation_id",
        "Codex Installation ID",
        FieldType::String,
        false,
    ),
    FieldSpec::new(
        "codex_originator",
        "Codex Originator",
        FieldType::String,
        false,
    ),
    FieldSpec::new(
        "codex_client_version",
        "Codex Client Version",
        FieldType::String,
        false,
    ),
    FieldSpec::new("codex_os_type", "Codex OS Type", FieldType::String, false),
    FieldSpec::new(
        "codex_os_version",
        "Codex OS Version",
        FieldType::String,
        false,
    ),
    FieldSpec::new("codex_arch", "Codex Arch", FieldType::String, false),
    FieldSpec::new("codex_terminal", "Codex Terminal", FieldType::String, false),
    FieldSpec::new("codex_timezone", "Codex Timezone", FieldType::String, false),
    FieldSpec::new("codex_home_dir", "Codex Home Dir", FieldType::String, false),
    FieldSpec::new(
        "codex_client_mode",
        "Codex Client Mode (cli / desktop / dynamic)",
        FieldType::String,
        false,
    ),
];

#[derive(Clone)]
struct CachedQuota {
    quota: AccountQuota,
    fetched_at: Instant,
    observed_at: SystemTime,
    /// P1-03: 绑定该配额快照对应的账号 RT 指纹，防止原地换绑 RT 后新身份读到旧身份缓存。
    rt_fp: Option<u64>,
}

fn codex_rt_fp(account: &Account) -> Option<u64> {
    account
        .extra_str("refresh_token")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(gw_core::error::credential_refresh_token_fp)
}

/// P1-02: 计算 Codex 根凭据身份指纹（`refresh_token` + `chatgpt_account_id` + `email`），
/// 代理不变但管理员原地换绑凭据时也能推进 revision 并驱逐旧认证 WS 连接。
fn codex_cred_fingerprint(account: &Account) -> u64 {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for key in ["refresh_token", "chatgpt_account_id", "email"] {
        h.update(key.as_bytes());
        h.update(b"=");
        if let Some(val) = account.extra_str(key).map(str::trim) {
            if key == "email" {
                h.update(val.to_ascii_lowercase().as_bytes());
            } else {
                h.update(val.as_bytes());
            }
        }
        h.update(b"\0");
    }
    let digest = h.finalize();
    u64::from_be_bytes(digest[..8].try_into().unwrap())
}

/// 计算账号出站客户端模式/身份投影指纹（`codex_client_mode` + `codex_originator` + `codex_os_type`），
/// 变更时及时驱逐旧模式空闲 WS 连接并清理 `account_active_modes`，不破坏 HTTP/2 池与配额缓存。
fn codex_mode_fingerprint(account: &Account) -> u64 {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for key in ["codex_client_mode", "codex_originator", "codex_os_type"] {
        h.update(key.as_bytes());
        h.update(b"=");
        if let Some(val) = account.extra_str(key).map(str::trim) {
            h.update(val.to_ascii_lowercase().as_bytes());
        }
        h.update(b"\0");
    }
    let digest = h.finalize();
    u64::from_be_bytes(digest[..8].try_into().unwrap())
}

type RequestKey = (String, String);
type SharedSession = Arc<tokio::sync::Mutex<CodexSessionManager>>;
type RenderedPayload = Arc<Mutex<Option<String>>>;

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
struct WsSessionKey {
    account_id: String,
    client_mode: CodexClientMode,
    scope_key: String,
    raw_thread_id: String,
    wire_thread_id: String,
}

struct ManagedSession {
    proxy_url: Option<String>,
    proxy_revision: u64,
    last_used: Instant,
    last_used_seq: u64,
    in_flight: Arc<AtomicUsize>,
    manager: SharedSession,
}

struct SessionInFlightGuard {
    session_in_flight: Arc<AtomicUsize>,
}

impl Drop for SessionInFlightGuard {
    fn drop(&mut self) {
        self.session_in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 同一把互斥锁同步维护会话注册表、单账号并发 WS 上限与被驱逐但仍在推流的会话集合，
/// 彻底消除锁外读旧上限竞态、单会话多排队虚增计数与 `evict_account_sessions()` 漏记在途流。
struct SessionRegistry {
    max_ws_per_account: usize,
    max_ws_explicit: bool,
    sessions: HashMap<WsSessionKey, ManagedSession>,
    evicted_sessions: HashMap<String, Vec<Arc<AtomicUsize>>>,
}

impl SessionRegistry {
    fn new(max_ws_per_account: usize) -> Self {
        Self {
            max_ws_per_account: max_ws_per_account.max(1),
            max_ws_explicit: false,
            sessions: HashMap::new(),
            evicted_sessions: HashMap::new(),
        }
    }

    fn effective_max_ws(&self, account_max_concurrency: usize) -> usize {
        if self.max_ws_explicit {
            self.max_ws_per_account.max(1)
        } else {
            self.max_ws_per_account
                .max(account_max_concurrency)
                .max(1)
        }
    }

    fn record_evicted(&mut self, account_id: &str, in_flight: Arc<AtomicUsize>) {
        if in_flight.load(Ordering::Acquire) > 0 {
            let list = self
                .evicted_sessions
                .entry(account_id.to_owned())
                .or_default();
            if !list.iter().any(|existing| Arc::ptr_eq(existing, &in_flight)) {
                list.push(in_flight);
            }
        }
    }

    /// 已被 `evict_account_sessions()` 或覆盖移除、但仍在推流中的活跃会话（socket）数。
    fn evicted_active_count(&self, account_id: &str) -> usize {
        self.evicted_sessions.get(account_id).map_or(0, |list| {
            list.iter()
                .filter(|counter| counter.load(Ordering::Acquire) > 0)
                .count()
        })
    }

    fn prune_dead_account_counters(&mut self) {
        self.evicted_sessions.retain(|_, list| {
            list.retain(|counter| counter.load(Ordering::Acquire) > 0);
            !list.is_empty()
        });
    }
}

pub struct CodexProvider {
    config: CodexConfig,
    registry: Mutex<SessionRegistry>,
    rendered_payloads: Mutex<HashMap<RequestKey, (RenderedPayload, Instant)>>,
    diagnostics: Arc<Mutex<HashMap<RequestKey, (NativeDiagnostics, Instant)>>>,
    quotas: Arc<Mutex<HashMap<String, CachedQuota>>>,
    /// 按 `account_id` 去重合并的增量落库队列（防止高并发重复入队与旧快照覆盖）。
    updates: Mutex<HashMap<String, BTreeMap<String, Value>>>,
    transport_pool: Arc<AccountTransportPool>,
    /// 权威配置修订号（每次 `sync_accounts` 或代理变更单调递增），防止迟到旧快照覆写新代理。
    config_revision: AtomicU64,
    synced_accounts_active: AtomicBool,
    account_revisions: Mutex<HashMap<String, (u64, Option<String>, u64, Option<u64>)>>,
    /// 每个账号最近一次 `sync_accounts` 观测到的客户端模式/OS 投影指纹，用于检测 `extra.codex_client_mode` 变更并驱逐旧模式空闲 WS。
    account_mode_fps: Mutex<HashMap<String, u64>>,
    session_tracker: Arc<SessionAccountTracker>,
    companion_state: Arc<companion::CompanionState>,
    companion_enabled: AtomicBool,
    analytics_enabled: AtomicBool,
    allow_fast_tier: AtomicBool,
    default_reasoning_effort: Mutex<String>,
    /// 单调递增的会话使用序号，用于同 Instant 刻度下的确定性 LRU 驱逐。
    session_use_seq: AtomicU64,
    last_session_reap: Mutex<Option<Instant>>,
    /// 每号配额**代际**(用重置卡时递增)。任何写配额缓存的路径(wham/usage 查询、推理流
    /// 结束时的 rate-limit 快照)都在开始时记下代际,写入时**在 `quotas` 锁内**再比对,
    /// 代际变了就不写:用卡前已在途的旧查询/旧流晚到也盖不掉新快照(Kimi 审查 M5)。
    /// 锁序固定 `quotas` → `quota_gens`。
    quota_gens: Arc<Mutex<HashMap<String, u64>>>,
    /// 最近因上游返回 401（`TokenInvalid`）需要恢复刷新的账号时间戳，供 `refresh_auth` 精准上报 `unauthorized_recovery`。
    recent_unauthorized: Arc<Mutex<HashMap<String, Instant>>>,
    /// B9：记录动态模式下每个账号最近活跃推理客户端模式（CLI / Desktop）；
    /// 在 `SingleCli` / `LockPerAccount` / 账号级显式锁定模式下完全跳过该表，由冻结配置单源决定。
    account_active_modes: Mutex<HashMap<String, CodexClientMode>>,
    /// 全局出站客户端模式锁定策略（默认 `SingleCli`，支持热更）。
    client_mode_policy: AtomicU8,
    /// 运行时 fail-closed 协议守卫（account / model / lane 三层隔离与多号滑窗确认）。
    guard: Arc<ProtocolGuard>,
}

impl CodexProvider {
    pub fn from_config(cfg: &Value) -> anyhow::Result<Self> {
        let mut config = CodexConfig::default();
        if let Some(enabled) = cfg.get("codex_companion_enabled").and_then(Value::as_bool) {
            config.companion_enabled = enabled;
        }
        if let Some(enabled) = cfg.get("codex_analytics_enabled").and_then(Value::as_bool) {
            config.analytics_enabled = enabled;
        }
        if let Some(enabled) = cfg.get("codex_allow_fast_tier").and_then(Value::as_bool) {
            config.allow_fast_tier = enabled;
        }
        if let Some(effort) = cfg
            .get("codex_default_reasoning_effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            config.default_reasoning_effort = Some(effort.to_owned());
        }
        if let Some(policy) = cfg
            .get("codex_client_mode_policy")
            .and_then(Value::as_str)
            .and_then(CodexClientModePolicy::parse)
        {
            config.client_mode_policy = policy;
        }
        let provider = Self::new(config);
        if let Some(limit) = cfg.get("codex_max_ws_per_account").and_then(Value::as_u64) {
            let mut reg = provider
                .registry
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            reg.max_ws_per_account = (limit as usize).max(1);
            reg.max_ws_explicit = true;
        }
        Ok(provider)
    }

    pub fn with_max_ws_per_account(self, limit: usize) -> Self {
        let mut reg = self
            .registry
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        reg.max_ws_per_account = limit.max(1);
        reg.max_ws_explicit = true;
        drop(reg);
        self
    }

    pub fn new(config: CodexConfig) -> Self {
        let companion_enabled = config.companion_enabled;
        let analytics_enabled = config.analytics_enabled;
        let allow_fast_tier = config.allow_fast_tier;
        let client_mode_policy = config.client_mode_policy;
        let default_reasoning_effort = config
            .default_reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("medium")
            .to_owned();
        let guard = Arc::new(ProtocolGuard::from_env(CODEX_CLIENT_VERSION));
        let companion_state = Arc::new(companion::CompanionState::with_guard(Arc::clone(&guard)));
        companion_state.set_analytics_enabled(analytics_enabled);
        Self {
            config,
            registry: Mutex::new(SessionRegistry::new(4)),
            rendered_payloads: Mutex::new(HashMap::new()),
            diagnostics: Arc::new(Mutex::new(HashMap::new())),
            quotas: Arc::new(Mutex::new(HashMap::new())),
            updates: Mutex::new(HashMap::new()),
            transport_pool: Arc::new(AccountTransportPool::new()),
            config_revision: AtomicU64::new(1),
            synced_accounts_active: AtomicBool::new(false),
            account_revisions: Mutex::new(HashMap::new()),
            account_mode_fps: Mutex::new(HashMap::new()),
            session_tracker: Arc::new(SessionAccountTracker::new()),
            companion_state,
            companion_enabled: AtomicBool::new(companion_enabled),
            analytics_enabled: AtomicBool::new(analytics_enabled),
            allow_fast_tier: AtomicBool::new(allow_fast_tier),
            default_reasoning_effort: Mutex::new(default_reasoning_effort),
            session_use_seq: AtomicU64::new(1),
            last_session_reap: Mutex::new(None),
            quota_gens: Arc::new(Mutex::new(HashMap::new())),
            recent_unauthorized: Arc::new(Mutex::new(HashMap::new())),
            account_active_modes: Mutex::new(HashMap::new()),
            client_mode_policy: AtomicU8::new(client_mode_policy.to_u8()),
            guard,
        }
    }

    pub fn client_mode_policy(&self) -> CodexClientModePolicy {
        CodexClientModePolicy::from_u8(self.client_mode_policy.load(Ordering::Relaxed))
    }

    pub fn set_client_mode_policy(&self, policy: CodexClientModePolicy) {
        let resolved = policy.resolved();
        let prev = CodexClientModePolicy::from_u8(
            self.client_mode_policy
                .swap(resolved.to_u8(), Ordering::AcqRel),
        );
        if prev != resolved {
            // 策略变更立即清空动态内存态并驱逐冲突模式下的空闲 WS，防止旧模式长连接继续挂在同出口上。
            self.account_active_modes
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clear();
            let mut connections = Vec::new();
            {
                let mut reg = self
                    .registry
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                let to_evict: Vec<WsSessionKey> = reg
                    .sessions
                    .iter()
                    .filter(|(k, _entry)| match resolved {
                        CodexClientModePolicy::SingleCli | CodexClientModePolicy::Unknown => {
                            k.client_mode == CodexClientMode::Desktop
                        }
                        CodexClientModePolicy::LockPerAccount => true,
                        CodexClientModePolicy::Dynamic => false,
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in to_evict {
                    if let Some(entry) = reg.sessions.remove(&k) {
                        reg.record_evicted(&k.account_id, Arc::clone(&entry.in_flight));
                        if let Ok(mut locked) = entry.manager.try_lock() {
                            if let Some(conn) = locked.take_connection_for_reap() {
                                connections.push(conn);
                            }
                        }
                    }
                    self.companion_state
                        .remove_thread(&k.account_id, &k.wire_thread_id);
                }
                reg.prune_dead_account_counters();
            }
            for mut conn in connections {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        conn.close().await;
                    });
                }
            }
        }
    }

    /// 返回该账号当前控制面应使用的出站身份：
    /// 锁定模式下严格由账号覆写与全局策略确定性决定（零内存漂移）；动态模式下延续最近活跃推理模式。
    fn active_identity(&self, account: &Account) -> CodexIdentity {
        let base = self.identity(account);
        let account_override =
            parse_account_client_mode_override(account.extra_str("codex_client_mode"));
        let policy = self.client_mode_policy();
        let active_runtime = if is_dynamic_client_mode(account_override, policy) {
            self.account_active_modes
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .get(&account.account_id)
                .copied()
        } else {
            None
        };
        let mode =
            resolve_control_plane_client_mode(&base, account_override, policy, active_runtime);
        base.for_client_mode(mode)
    }

    pub fn protocol_guard(&self) -> &Arc<ProtocolGuard> {
        &self.guard
    }

    fn record_extra_update(&self, account_id: &str, delta: BTreeMap<String, Value>) {
        if delta.is_empty() {
            return;
        }
        let mut guard = self
            .updates
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let entry = guard.entry(account_id.to_owned()).or_default();
        let filtered = reconcile_codex_identity_delta(entry, &delta);
        entry.extend(filtered);
    }

    /// 携带当前完整 `account.extra` 对账后再合入待写增量队列，确保 B15 地理时区（`egress_geo`/`timezone`）
    /// 与 `codex_os_type` 等上下文在同周期多次更新时绝不因稀疏 `entry` 缺失上下文而被误丢。
    fn record_extra_update_for_account(&self, account: &Account, delta: BTreeMap<String, Value>) {
        if delta.is_empty() {
            return;
        }
        let mut guard = self
            .updates
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let entry = guard.entry(account.account_id.clone()).or_default();
        let mut merged = account.extra.clone();
        for (k, v) in entry.iter() {
            merged.insert(k.clone(), v.clone());
        }
        let filtered = reconcile_codex_identity_delta(&merged, &delta);
        entry.extend(filtered);
    }

    fn identity(&self, account: &Account) -> CodexIdentity {
        let extra_map = account.extra.clone().into_iter().collect();
        let proxy = account
            .extra_str("proxy")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (identity, delta) =
            CodexIdentity::resolve_preserving_with_proxy(&extra_map, &account.account_id, proxy);
        self.record_extra_update_for_account(account, delta);
        identity
    }

    fn evict_account_sessions(&self, account_id: &str) {
        let mut connections = Vec::new();
        {
            let mut registry = self
                .registry
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let keys: Vec<WsSessionKey> = registry
                .sessions
                .keys()
                .filter(|key| key.account_id == account_id)
                .cloned()
                .collect();
            for key in keys {
                if let Some(managed) = registry.sessions.remove(&key) {
                    registry.record_evicted(&key.account_id, Arc::clone(&managed.in_flight));
                    if let Ok(mut locked) = managed.manager.try_lock() {
                        if let Some(conn) = locked.take_connection_for_reap() {
                            connections.push(conn);
                        }
                    }
                }
                self.companion_state
                    .remove_thread(&key.account_id, &key.wire_thread_id);
            }
            registry.prune_dead_account_counters();
        }
        // P2-7：不在此处按账号清空 rendered_payloads，避免在途流因代理切换/令牌刷新被驱逐后日志丢失 payload；
        // 每个请求完成后会自行按 request_key 取出并移除，insert_rendered_payload 另有容量上限防泄漏。
        for mut connection in connections {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    connection.close().await;
                });
            }
        }
    }

    fn next_authoritative_revision(&self, account_id: &str) -> u64 {
        let floor = self
            .transport_pool
            .account_revision(account_id)
            .saturating_add(1);
        let mut current = self.config_revision.load(Ordering::Acquire);
        loop {
            let next = current.saturating_add(1).max(floor);
            match self.config_revision.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(observed) => current = observed,
            }
        }
    }

    pub fn sweep_idle_transport_pool(&self) -> usize {
        self.transport_pool.sweep_idle()
    }

    fn resolve_account_proxy_revision(
        &self,
        account: &Account,
    ) -> Result<(Option<String>, u64), UpstreamError> {
        let proxy = account
            .extra_str("proxy")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let synced_mode = self.synced_accounts_active.load(Ordering::Acquire);
        if synced_mode && self.transport_pool.is_account_retired(&account.account_id) {
            return Err(UpstreamError::new(
                UpstreamErrorKind::Other,
                format!(
                    "codex 账号 {} 已被移除或停用，拒绝重建代理传输状态",
                    account.account_id
                ),
            )
            .as_fresh_conn_retry()
            .as_collateral_failure()
            .with_delivery(RequestDelivery::NotSubmitted));
        }
        let cred_fp = codex_cred_fingerprint(account);
        let rt_fp = codex_rt_fp(account);
        let (revision, changed) = {
            let mut revs = self
                .account_revisions
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some((auth_rev, auth_proxy, auth_cred_fp, _)) =
                revs.get(&account.account_id).cloned()
            {
                if auth_proxy == proxy && auth_cred_fp == cred_fp {
                    (auth_rev, false)
                } else if synced_mode {
                    // DB 同步已确立权威配置版本：拒绝使用携带旧代理或旧根凭据的迟到账号快照，绝不覆盖新状态；
                    // 标为 collateral_failure 防止本地快照滞后误累加健康账号的 failure_count。
                    return Err(UpstreamError::new(
                        UpstreamErrorKind::Other,
                        format!(
                            "codex 账号 {} 代理或凭据快照已过期（当前权威版本 rev={auth_rev}），拒绝沿用旧快照",
                            account.account_id
                        ),
                    )
                    .as_fresh_conn_retry()
                    .as_collateral_failure()
                    .with_delivery(RequestDelivery::NotSubmitted));
                } else {
                    let next_rev = self.next_authoritative_revision(&account.account_id);
                    match self.transport_pool.sync_account_proxy_revision(
                        &account.account_id,
                        next_rev,
                        proxy.as_deref(),
                    ) {
                        Ok(changed) => {
                            revs.insert(
                                account.account_id.clone(),
                                (next_rev, proxy.clone(), cred_fp, rt_fp),
                            );
                            (next_rev, changed || auth_cred_fp != cred_fp)
                        }
                        Err(stale) => {
                            return Err(UpstreamError::new(
                                UpstreamErrorKind::Other,
                                format!("codex 账号 {} 代理版本过期：{stale}", account.account_id),
                            )
                            .as_fresh_conn_retry()
                            .with_delivery(RequestDelivery::NotSubmitted));
                        }
                    }
                }
            } else if synced_mode {
                // 权威同步模式下未登记/已移除的账号绝不得经由迟到快照重建传输槽位；
                // 标为 collateral_failure 避免同步微窗误累加健康账号的 failure_count。
                return Err(UpstreamError::new(
                    UpstreamErrorKind::Other,
                    format!(
                        "codex 账号 {} 不在当前权威活跃账号集中，拒绝创建代理传输状态",
                        account.account_id
                    ),
                )
                .as_fresh_conn_retry()
                .as_collateral_failure()
                .with_delivery(RequestDelivery::NotSubmitted));
            } else {
                let next_rev = self.next_authoritative_revision(&account.account_id);
                match self.transport_pool.sync_account_proxy_revision(
                    &account.account_id,
                    next_rev,
                    proxy.as_deref(),
                ) {
                    Ok(changed) => {
                        revs.insert(
                            account.account_id.clone(),
                            (next_rev, proxy.clone(), cred_fp, rt_fp),
                        );
                        (next_rev, changed)
                    }
                    Err(stale) => {
                        return Err(UpstreamError::new(
                            UpstreamErrorKind::Other,
                            format!("codex 账号 {} 代理版本过期：{stale}", account.account_id),
                        )
                        .as_fresh_conn_retry()
                        .with_delivery(RequestDelivery::NotSubmitted));
                    }
                }
            }
        };
        if changed {
            self.evict_account_sessions(&account.account_id);
        }
        Ok((proxy, revision))
    }

    fn transport_for_account(
        &self,
        account: &Account,
    ) -> Result<(TransportConfig, u64), UpstreamError> {
        let (_, proxy_rev) = self.resolve_account_proxy_revision(account)?;
        let mut transport = self.config.transport_for_account(account)?;
        transport.account_id = Some(account.account_id.clone());
        transport.pool = Some(Arc::clone(&self.transport_pool));
        transport.proxy_generation = Some(proxy_rev);
        Ok((transport, proxy_rev))
    }

    fn config_for_account(&self, account: &Account) -> Result<CodexConfig, UpstreamError> {
        let (_, proxy_rev) = self.resolve_account_proxy_revision(account)?;
        let mut cfg = self.config.clone();
        cfg.analytics_enabled = self.analytics_enabled.load(Ordering::Relaxed);
        cfg.default_reasoning_effort = Some(
            self.default_reasoning_effort
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone(),
        );
        cfg.transport.account_id = Some(account.account_id.clone());
        cfg.transport.pool = Some(Arc::clone(&self.transport_pool));
        cfg.transport.proxy_generation = Some(proxy_rev);
        Ok(cfg)
    }

    async fn run_native(
        &self,
        request: NativeRequest,
        ctx: &CallCtx,
        account: &Account,
    ) -> Result<NativeStream, UpstreamError> {
        // Checkpoint A：建连/伴随初始化前先过运行时 fail-closed 协议守卫，已锁存时零上游网络流量。
        self.guard
            .check_before_send(&account.account_id, &request.model)?;
        // 发包之前记下配额代际:流结束写 rate-limit 快照时比对,期间用过重置卡就不写(旧窗口)。
        let quota_gen = self.quota_gen(&account.account_id);
        self.reap_sessions(false);
        let base_identity = self.identity(account);
        let incoming_flavor = detect_client_flavor(&request.body, &request.headers);
        let requested_mode = if incoming_flavor.is_desktop() {
            CodexClientMode::Desktop
        } else {
            CodexClientMode::Cli
        };
        let analytics_enabled = self.analytics_enabled.load(Ordering::Relaxed);
        let allow_fast_tier = self.allow_fast_tier.load(Ordering::Relaxed);
        let default_reasoning_effort = self
            .default_reasoning_effort
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        // 保留原始可区分的客户端 thread_id（如 `team/a` vs `team/b`）供内部会话隔离；
        // 外发线缆头/体由 translator 单独做 wire-safe 清洗，绝不把 `ctx.session_id` 当线缆头。
        let raw_thread_id = raw_client_thread_id(&request);
        let internal_scope_key = internal_session_scope(&request, ctx);
        let logical_req_key =
            logical_request_key(&internal_scope_key, &request.model, &request.body);
        let account_override =
            parse_account_client_mode_override(account.extra_str("codex_client_mode"));
        let client_mode_policy = self.client_mode_policy();
        let dynamic_mode = is_dynamic_client_mode(account_override, client_mode_policy);
        let desired_mode = resolve_effective_client_mode(
            &base_identity,
            account_override,
            client_mode_policy,
            requested_mode,
        );
        let mut session_ids = self.session_tracker.resolve_with_mode(
            &internal_scope_key,
            &account.account_id,
            &raw_thread_id,
            desired_mode,
        );
        // 锁定模式下（含默认 single_cli / lock_per_account / 账号级 cli|desktop 覆写）强制覆盖线程缓存模式，
        // 确保配置热切后立即生效且单账号跨端永不横跳；仅动态模式下沿用同线程锁定模式。
        let effective_mode = if dynamic_mode {
            session_ids.client_mode.unwrap_or(desired_mode)
        } else {
            session_ids.client_mode = Some(desired_mode);
            desired_mode
        };
        let identity = base_identity.for_client_mode(effective_mode);
        let effective_projected_mode = if identity.is_desktop_mode() {
            CodexClientMode::Desktop
        } else {
            CodexClientMode::Cli
        };
        if dynamic_mode {
            self.account_active_modes
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(account.account_id.clone(), effective_projected_mode);
        } else {
            self.account_active_modes
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&account.account_id);
        }
        let resolved_generation = session_ids.generation;
        let (raw_turn_id, turn_started_at_ms) = self.session_tracker.resolve_turn(
            &internal_scope_key,
            &raw_thread_id,
            &account.account_id,
            &request.body,
        );
        session_ids.active_turn_started_at_ms = Some(turn_started_at_ms);
        let (transport, proxy_rev) = self.transport_for_account(account)?;
        let effective_proxy = transport.proxy_url.clone();
        let translate_options = TranslateOptions {
            default_reasoning_effort,
            analytics_enabled,
            allow_fast_tier,
        };
        let translated = translate_request_with_ownership(
            &request.body,
            &request.headers,
            &request.model,
            &raw_turn_id,
            &account.account_id,
            &identity,
            &session_ids,
            &self.session_tracker,
            &translate_options,
        )
        .map_err(|error| {
            UpstreamError::bad_request(error.to_string())
                .with_delivery(RequestDelivery::NotSubmitted)
        })?;
        if !translated.fixes.dropped_lite_tools.is_empty() {
            tracing::warn!(
                account = %account.account_id,
                model = %request.model,
                flavor = ?translated.flavor,
                dropped_lite_tools = ?translated.fixes.dropped_lite_tools,
                "codex Lite 请求包含不支持的 hosted 工具，已按白名单剥离"
            );
        }
        let wire_thread_id = translated.thread_id;
        let turn_id = translated.turn_id;
        let analytics_facts = if analytics_enabled {
            crate::analytics::RequestFacts::from_body(&translated.body, &request.model)
        } else {
            None
        };
        let diag_effort = crate::diag::requested_effort(&translated.body);
        let diag_requested_tier = crate::diag::requested_service_tier(&translated.body);
        if !translated.fixes.is_empty()
            || translated.stripped_foreign_reasoning > 0
            || translated.stripped_previous_response_id
            || translated.stripped_unknown_input_items > 0
            || translated.stripped_unknown_content_parts > 0
            || translated.demoted_instructions
            || translated.cleaned_identity_lines > 0
        {
            tracing::info!(
                model = %request.model,
                flavor = ?translated.flavor,
                client_mode = ?translated.client_mode,
                switched_account = session_ids.switched_account,
                wrapped_string_input = translated.fixes.wrapped_string_input,
                dropped_lite_tools = ?translated.fixes.dropped_lite_tools,
                stripped_foreign_reasoning = translated.stripped_foreign_reasoning,
                stripped_previous_response_id = translated.stripped_previous_response_id,
                stripped_unknown_input_items = translated.stripped_unknown_input_items,
                stripped_unknown_content_parts = translated.stripped_unknown_content_parts,
                demoted_instructions = translated.demoted_instructions,
                cleaned_identity_lines = translated.cleaned_identity_lines,
                "codex 原生请求已完成统一规整/翻译"
            );
        }
        // P2-8：为每次请求分配独立的 rendered payload 槽位，杜绝复用 manager 时并发/连续请求串写日志。
        let request_rendered_payload: RenderedPayload = Arc::new(Mutex::new(None));
        let session_request = SessionRequest {
            account_id: account
                .extra_str("chatgpt_account_id")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| UpstreamError::bad_request("codex 缺少 chatgpt_account_id"))?
                .to_owned(),
            thread_id: wire_thread_id.clone(),
            turn_id: turn_id.clone(),
            identity: identity.clone(),
            access_token: account
                .extra_str("access_token")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| UpstreamError::bad_request("codex 缺少 access_token"))?
                .to_owned(),
            client_headers: translated.headers,
            body: translated.body,
            wrapped_lite_function_names: translated.wrapped_lite_function_names,
            rendered_payload: Some(Arc::clone(&request_rendered_payload)),
        };
        // P2-7：在获取 WS 会话准入与调用 `companion::begin_request()` 之前先完成本地出站 preflight
        // schema 校验，保证违规报文零伴随请求、零遥测、零 WS/HTTP 建连。
        if let Err(error) = preflight_validate_session_request_with_options(
            &session_request,
            analytics_enabled,
            allow_fast_tier,
        ) {
            return Err(map_transport_error(error).with_delivery(RequestDelivery::NotSubmitted));
        }
        let session_key = WsSessionKey {
            account_id: account.account_id.clone(),
            client_mode: translated.client_mode,
            scope_key: internal_scope_key.clone(),
            raw_thread_id: raw_thread_id.clone(),
            wire_thread_id: wire_thread_id.clone(),
        };
        // P1-1 / B14：在同一把 `registry` 互斥锁内读取权威 `max_ws`、复核 proxy_revision、
        // 计入被驱逐但仍在推流的活跃会话 (`evicted_active`) 并执行准入/LRU 驱逐，彻底消除热更新竞态。
        let (manager, in_flight_guard, connections_to_close) = {
            let mut registry = self
                .registry
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            registry.prune_dead_account_counters();
            let max_ws = registry.effective_max_ws(account.max_concurrency as usize);
            let current_pool_rev = self.transport_pool.account_revision(&account.account_id);
            if self.transport_pool.is_account_retired(&account.account_id)
                || current_pool_rev > proxy_rev
            {
                return Err(UpstreamError::new(
                    UpstreamErrorKind::Other,
                    format!(
                        "codex 账号 {} 代理修订号已推进或已退役（requested={proxy_rev}, current={current_pool_rev}），拒绝写入过期 WS manager",
                        account.account_id
                    ),
                )
                .as_fresh_conn_retry()
                .with_delivery(RequestDelivery::NotSubmitted));
            }
            let now = Instant::now();
            let use_seq = self.session_use_seq.fetch_add(1, Ordering::Relaxed);
            let matches_current = registry.sessions.get(&session_key).is_some_and(|entry| {
                entry.proxy_url == effective_proxy && entry.proxy_revision == proxy_rev
            });
            let evicted_active = registry.evicted_active_count(&account.account_id);
            let mut connections_to_close = Vec::new();
            let mut existing_other = 0usize;
            let mut idle_candidates: Vec<(WsSessionKey, Instant, u64)> = Vec::new();
            for (key, managed) in registry.sessions.iter() {
                if key.account_id != account.account_id || (matches_current && *key == session_key)
                {
                    continue;
                }
                existing_other += 1;
                if managed.in_flight.load(Ordering::Acquire) == 0 {
                    if let Ok(locked) = managed.manager.try_lock() {
                        idle_candidates.push((
                            key.clone(),
                            locked.last_activity().max(managed.last_used),
                            managed.last_used_seq,
                        ));
                    }
                }
            }
            let active_other = existing_other
                .saturating_sub(idle_candidates.len())
                .saturating_add(evicted_active);
            let mut effective_existing_other = existing_other.saturating_add(evicted_active);
            if active_other >= max_ws {
                return Err(UpstreamError::new(
                    UpstreamErrorKind::Overloaded,
                    format!(
                        "codex 账号 {} 活跃 WebSocket 会话已达上限 ({max_ws})",
                        account.account_id
                    ),
                )
                .local_capacity()
                .with_delivery(RequestDelivery::NotSubmitted));
            }
            if effective_existing_other >= max_ws {
                idle_candidates.sort_by_key(|(_, last_used, seq)| (*last_used, *seq));
                for (victim_key, _, _) in idle_candidates {
                    if effective_existing_other < max_ws {
                        break;
                    }
                    let still_idle = registry.sessions.get(&victim_key).is_some_and(|managed| {
                        managed.in_flight.load(Ordering::Acquire) == 0
                    });
                    if !still_idle {
                        continue;
                    }
                    let mut reaped_conn = None;
                    if let Some(managed) = registry.sessions.get(&victim_key) {
                        let Ok(mut locked) = managed.manager.try_lock() else {
                            continue;
                        };
                        reaped_conn = locked.take_connection_for_reap();
                    }
                    if registry.sessions.remove(&victim_key).is_some() {
                        self.companion_state
                            .remove_thread(&victim_key.account_id, &victim_key.wire_thread_id);
                        if let Some(conn) = reaped_conn {
                            connections_to_close.push(conn);
                        }
                        effective_existing_other -= 1;
                    }
                }
            }
            if effective_existing_other >= max_ws {
                drop(registry);
                for mut conn in connections_to_close {
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn(async move {
                            conn.close().await;
                        });
                    }
                }
                return Err(UpstreamError::new(
                    UpstreamErrorKind::Overloaded,
                    format!(
                        "codex 账号 {} 活跃 WebSocket 会话已达上限 ({max_ws})",
                        account.account_id
                    ),
                )
                .local_capacity()
                .with_delivery(RequestDelivery::NotSubmitted));
            }
            if matches_current {
                let entry = registry.sessions.get_mut(&session_key).unwrap();
                entry.last_used = now;
                entry.last_used_seq = use_seq;
                entry.in_flight.fetch_add(1, Ordering::AcqRel);
                let guard = SessionInFlightGuard {
                    session_in_flight: Arc::clone(&entry.in_flight),
                };
                (entry.manager.clone(), guard, connections_to_close)
            } else {
                let fresh = Arc::new(tokio::sync::Mutex::new(
                    CodexSessionManager::new(transport, self.config.endpoints())
                        .with_analytics_enabled(analytics_enabled)
                        .with_allow_fast_tier(allow_fast_tier),
                ));
                let in_flight = Arc::new(AtomicUsize::new(1));
                let guard = SessionInFlightGuard {
                    session_in_flight: Arc::clone(&in_flight),
                };
                let old_account_id = session_key.account_id.clone();
                if let Some(old) = registry.sessions.insert(
                    session_key,
                    ManagedSession {
                        proxy_url: effective_proxy,
                        proxy_revision: proxy_rev,
                        last_used: now,
                        last_used_seq: use_seq,
                        in_flight,
                        manager: Arc::clone(&fresh),
                    },
                ) {
                    registry.record_evicted(&old_account_id, Arc::clone(&old.in_flight));
                    if let Ok(mut locked) = old.manager.try_lock() {
                        if let Some(conn) = locked.take_connection_for_reap() {
                            connections_to_close.push(conn);
                        }
                    }
                }
                (fresh, guard, connections_to_close)
            }
        };
        for mut conn in connections_to_close {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    conn.close().await;
                });
            }
        }
        let request_key = (account.account_id.clone(), request.request_id.clone());
        {
            let mut locked = manager.lock().await;
            locked.set_analytics_enabled(analytics_enabled);
            locked.set_allow_fast_tier(allow_fast_tier);
        }
        self.rendered_payloads
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(
                request_key.clone(),
                (request_rendered_payload, Instant::now()),
            );
        let companion_ctx = companion::CompanionCtx {
            config: self.config_for_account(account)?,
            account: Arc::new(account.clone()),
            identity: identity.clone(),
            thread_id: wire_thread_id.clone(),
            enabled: self.companion_enabled.load(Ordering::Relaxed),
            state: Arc::clone(&self.companion_state),
        };
        companion::begin_request_gated(
            &companion_ctx,
            analytics_facts.as_ref(),
            companion::COLD_START_COMPANION_WAIT_BUDGET,
        )
        .await;
        // Checkpoint B：冷启动伴随检查若在等待预算内触发了 account/model/lane 守卫，建 WS 前立即拦截。
        self.guard
            .check_before_send(&account.account_id, &request.model)?;
        // 观察者先建:建流失败(上游拒绝)时它随 `?` 被丢弃,按失败计入本轮。
        let mut observer = companion::SamplingObserver::new(companion_ctx, analytics_facts);
        let diag_started = Instant::now();
        let session = match CodexSessionManager::stream(manager, session_request).await {
            Ok(session) => session,
            Err(error) => {
                observer.fail();
                // 建流前/首事件失败（含被 RequestWritten 包装的 UpstreamEvent）均刷入 diagnostics 供 worker 收集，
                // 且绝不提交 pending 跨号切换（重试继续剥离旧号状态）。
                let mut pre_diag = crate::diag::CodexDiag::new(diag_started, &[], &request.model);
                pre_diag.set_context(account.account_id.clone(), diag_effort.clone(), "ws");
                if let Some(body) = unwrap_upstream_event_body(&error) {
                    if let Ok(val) = serde_json::from_str::<Value>(body) {
                        if let Some(ev_type) = val.get("type").and_then(Value::as_str) {
                            pre_diag.observe(ev_type, body);
                        }
                    }
                }
                let snap = pre_diag.log(&account.account_id, diag_effort.as_deref(), "ws", None);
                store_diagnostics(&self.diagnostics, request_key, snap);
                let delivery = delivery_for_start_error(&error);
                let mapped = map_transport_error_with_guard(
                    error,
                    delivery,
                    Some(&self.guard),
                    &account.account_id,
                    &logical_req_key,
                );
                if mapped.kind == UpstreamErrorKind::TokenInvalid
                    && !mapped.non_refreshable
                    && matches!(mapped.status_code, Some(401) | None)
                {
                    self.record_recent_unauthorized_if_current(&account.account_id, quota_gen);
                }
                return Err(mapped);
            }
        };
        // 上游已接纳建流：按本次解析到的精确代际提交会话归属（并发切换时旧代际不会覆盖新代际）。
        self.session_tracker.commit_account_generation(
            &internal_scope_key,
            &raw_thread_id,
            &account.account_id,
            resolved_generation,
        );
        let raw_response_headers = session.response_headers().to_vec();
        self.guard.inspect_headers(200, &raw_response_headers, RequestDelivery::Submitted)?;
        let header_observed_at = session.response_headers_observed_at();
        let header_rate_limits = rate_limits_from_headers(&raw_response_headers);
        // 仅当响应头携带真实观察时间戳（新建 WS 握手或 HTTP 响应）时记录初始配额快照；
        // 复用 WS 连接的轮次 `response_headers_observed_at()` 为 None，绝不把陈旧握手头重新打成新时刻。
        let initial_rate_limit = header_observed_at.and_then(|observed_at| {
            (!header_rate_limits.is_empty()).then_some((header_rate_limits, observed_at))
        });
        // Provider 边界严格下行响应头白名单（零黑名单、零未知头透传；`x-codex-turn-state` 不在白名单内）。
        let downstream_headers: Vec<(String, String)> = raw_response_headers
            .iter()
            .filter(|(name, _)| crate::vendor::headers::is_allowed_downstream_responses_header(name))
            .cloned()
            .collect();
        let account_id = account.account_id.clone();
        let account_rt_fp = codex_rt_fp(account);
        let account_plan_fallback: Option<(String, String)> = account_jwt_plan_type(account)
            .or_else(|| account.extra_str("plan_type").and_then(normalize_plan_type))
            .map(|plan| (plan.to_uppercase(), plan_display_name(&plan)))
            .or_else(|| {
                account
                    .extra_str("subscription_title")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|title| (title.to_uppercase(), title.to_owned()))
            });
        let companion_state = Arc::clone(&self.companion_state);
        let quotas = Arc::clone(&self.quotas);
        let quota_gens = Arc::clone(&self.quota_gens);
        let diagnostics = Arc::clone(&self.diagnostics);
        let session_tracker = Arc::clone(&self.session_tracker);
        let guard = Arc::clone(&self.guard);
        let recent_unauthorized = Arc::clone(&self.recent_unauthorized);
        let stream_logical_req_key = logical_req_key;
        // 降级诊断(见 crate::diag):回包模型名不再可信,按请求收集其余线索；
        // 使用 RAII 守卫确保无论正常结束、流内错误还是客户端提前断连 Drop，都会落盘日志并写入 diagnostics 供 worker 收集。
        let mut diag =
            crate::diag::CodexDiag::new(diag_started, &raw_response_headers, &request.model);
        diag.set_context(account_id.clone(), diag_effort.clone(), "ws");
        diag.set_requested_service_tier(diag_requested_tier);
        let diag_guard = DiagFlushGuard {
            diag,
            diagnostics,
            request_key,
            account_id: account_id.clone(),
            effort: diag_effort,
            flushed: false,
        };
        let stream = async_stream::try_stream! {
            let _in_flight_guard = in_flight_guard;
            let mut observer = observer;
            let mut diag_guard = diag_guard;
            let mut latest_rate_limit = initial_rate_limit;
            let mut emitted_content = false;
            yield NativeItem::ResponseHeaders(downstream_headers);
            let mut session = session;
            while let Some(event) = futures::StreamExt::next(&mut session).await {
                let event = match event {
                    Ok(event) => event,
                    Err(error) => {
                        observer.fail();
                        diag_guard.flush("ws", None);
                        let mapped = map_transport_error_with_guard(
                            error,
                            RequestDelivery::Submitted,
                            Some(&guard),
                            &account_id,
                            &stream_logical_req_key,
                        );
                        if mapped.kind == UpstreamErrorKind::TokenInvalid
                            && !mapped.non_refreshable
                            && matches!(mapped.status_code, Some(401) | None)
                        {
                            record_recent_unauthorized_if_current_maps(
                                &quota_gens,
                                &recent_unauthorized,
                                &account_id,
                                quota_gen,
                            );
                        }
                        Err(mapped)?;
                        unreachable!("上一行已返回错误")
                    }
                };
                guard.observe_sse_event_type(&event.event_type);
                if event_emits_answer_or_tool_content(&event.event_type, &event.json) {
                    emitted_content = true;
                }
                if event.event_type == "response.completed" {
                    if let Err(guard_err) = guard.inspect_completed_usage(emitted_content, &event.json) {
                        observer.fail();
                        diag_guard.flush("ws", None);
                        Err(guard_err)?;
                        unreachable!("上一行已返回错误")
                    }
                }
                session_tracker.observe_upstream_event(&account_id, &event.json);
                if let Some(rl) = rate_limits_from_event(&event.json) {
                    if rl.primary.is_some() || rl.secondary.is_some() {
                        latest_rate_limit = Some((vec![rl], SystemTime::now()));
                    }
                }
                observer.observe(&event);
                diag_guard.observe(&event.event_type, &event.json);
                yield NativeItem::Frame(bytes::Bytes::from(event.to_sse()));
            }
            let Some(outcome) = session.take_outcome() else {
                observer.fail();
                diag_guard.flush("ws", None);
                Err(UpstreamError::new(UpstreamErrorKind::ServerError, "codex 流结束但缺少完成状态"))?;
                unreachable!("上一行已返回错误")
            };
            let live_plan = companion_state
                .plan_type_for(&account_id, account_rt_fp)
                .map(|plan| (plan.to_uppercase(), plan_display_name(&plan)))
                .or_else(|| account_plan_fallback.clone());
            if let Some((snapshots, observed_at)) = latest_rate_limit {
                cache_quota(
                    &quotas,
                    &quota_gens,
                    &account_id,
                    quota_gen,
                    account_rt_fp,
                    &snapshots,
                    observed_at,
                    live_plan.as_ref(),
                );
            } else if let Some(observed_at) = header_observed_at {
                cache_quota(
                    &quotas,
                    &quota_gens,
                    &account_id,
                    quota_gen,
                    account_rt_fp,
                    &outcome.rate_limits,
                    observed_at,
                    live_plan.as_ref(),
                );
            }
            let transport = match outcome.transport {
                crate::transport::session::SessionTransport::WebSocket => "ws",
                crate::transport::session::SessionTransport::Http => "http",
            };
            diag_guard.flush(transport, outcome.usage.as_ref());
            observer.finish(outcome.usage.as_ref());
            if let Some(usage) = outcome.usage {
                yield NativeItem::Usage(ChatUsage {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cache_read_tokens: usage.cached_input_tokens,
                    cache_creation_tokens: 0,
                    real_cache_read_tokens: 0,
                    metering_credit: 0.0,
                });
            }
        };
        let stream: NativeStream = Box::pin(stream);
        Ok(stream)
    }

    fn reap_sessions(&self, force: bool) {
        let now = std::time::Instant::now();
        {
            let mut last = self
                .last_session_reap
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if !force
                && last.is_some_and(|at| now.duration_since(at) < self.config.session_reap_interval)
            {
                return;
            }
            *last = Some(now);
        }
        let idle_timeout = self.config.transport.idle_timeout;
        let mut remove = Vec::new();
        let mut connections = Vec::new();
        {
            let mut registry = self.registry.lock().unwrap_or_else(|poison| poison.into_inner());
            for (key, managed) in registry.sessions.iter() {
                if managed.in_flight.load(Ordering::Acquire) > 0 {
                    continue;
                }
                let Ok(mut manager) = managed.manager.try_lock() else {
                    continue;
                };
                if now.duration_since(manager.last_activity().max(managed.last_used)) >= idle_timeout
                {
                    remove.push(key.clone());
                    if let Some(connection) = manager.take_connection_for_reap() {
                        connections.push(connection);
                    }
                }
            }
            let excess = registry
                .sessions
                .len()
                .saturating_sub(self.config.session_lru_limit.max(1));
            if excess > 0 {
                let mut candidates = registry
                    .sessions
                    .iter()
                    .filter(|(key, managed)| {
                        !remove.contains(key) && managed.in_flight.load(Ordering::Acquire) == 0
                    })
                    .filter_map(|(key, managed)| {
                        managed.manager.try_lock().ok().map(|locked| {
                            (
                                key.clone(),
                                locked.last_activity().max(managed.last_used),
                                managed.last_used_seq,
                                managed.manager.clone(),
                            )
                        })
                    })
                    .collect::<Vec<_>>();
                candidates.sort_by_key(|(_, last_activity, seq, _)| (*last_activity, *seq));
                for (key, _, _, manager) in candidates.into_iter().take(excess) {
                    if let Some(connection) = manager
                        .try_lock()
                        .ok()
                        .and_then(|mut manager| manager.take_connection_for_reap())
                    {
                        connections.push(connection);
                    }
                    remove.push(key);
                }
            }
            for key in remove {
                registry.sessions.remove(&key);
                self.companion_state
                    .remove_thread(&key.account_id, &key.wire_thread_id);
            }
            registry.prune_dead_account_counters();
        }
        // 主动清扫过期 HTTP/2 连接池与过期 Cookie，防止空闲 H2 keepalive 任务常驻。
        self.transport_pool.sweep_idle();
        {
            let mut payloads = self
                .rendered_payloads
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            payloads.retain(|_, (_, created_at)| now.duration_since(*created_at) < idle_timeout);
            let cap = self.config.session_lru_limit.max(1) * 2;
            if payloads.len() > cap {
                let mut entries = payloads
                    .iter()
                    .map(|(key, (_, created_at))| (key.clone(), *created_at))
                    .collect::<Vec<_>>();
                entries.sort_by_key(|(_, created_at)| *created_at);
                for (key, _) in entries.into_iter().take(payloads.len() - cap) {
                    payloads.remove(&key);
                }
            }
        }
        {
            let mut diagnostics = self
                .diagnostics
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            diagnostics.retain(|_, (_, created_at)| now.duration_since(*created_at) < idle_timeout);
            let cap = self.config.session_lru_limit.max(1) * 2;
            if diagnostics.len() > cap {
                let mut entries = diagnostics
                    .iter()
                    .map(|(key, (_, created_at))| (key.clone(), *created_at))
                    .collect::<Vec<_>>();
                entries.sort_by_key(|(_, created_at)| *created_at);
                for (key, _) in entries.into_iter().take(diagnostics.len() - cap) {
                    diagnostics.remove(&key);
                }
            }
        }
        // 持久模式（Persistent Mode）在 Resting 等待外部状态期间可能静默数小时后再续传；
        // 保留 24 小时线程与账号所有权映射（受 SessionAccountTracker 内部容量上限保护），避免唤醒后丢失 thread/mode/rs_* 归属。
        self.session_tracker
            .reap_idle(idle_timeout.max(Duration::from_secs(24 * 3600)));
        for mut connection in connections {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    connection.close().await;
                });
            }
        }
    }

    /// 在同一把 `registry` 互斥锁内原子更新 `max_ws_per_account` 并按 LRU 裁剪超出新上限的空闲会话，
    /// 彻底消除热更新与并发准入之间的窗口竞态。
    fn set_max_ws_and_trim_idle_sessions(&self, max_ws: usize) {
        let max_ws = max_ws.max(1);
        let mut connections_to_close = Vec::new();
        {
            let mut registry = self
                .registry
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            registry.max_ws_per_account = max_ws;
            registry.max_ws_explicit = true;
            let mut per_account_total: HashMap<String, usize> = HashMap::new();
            let mut per_account_idle: HashMap<String, Vec<(WsSessionKey, Instant, u64)>> =
                HashMap::new();
            for (key, managed) in registry.sessions.iter() {
                *per_account_total.entry(key.account_id.clone()).or_insert(0) += 1;
                if managed.in_flight.load(Ordering::Acquire) == 0 {
                    if let Ok(locked) = managed.manager.try_lock() {
                        per_account_idle
                            .entry(key.account_id.clone())
                            .or_default()
                            .push((
                                key.clone(),
                                locked.last_activity().max(managed.last_used),
                                managed.last_used_seq,
                            ));
                    }
                }
            }
            for (account_id, registered_total) in per_account_total {
                let total = registered_total.saturating_add(registry.evicted_active_count(&account_id));
                if total <= max_ws {
                    continue;
                }
                let mut excess = total - max_ws;
                let Some(mut idle) = per_account_idle.remove(&account_id) else {
                    continue;
                };
                idle.sort_by_key(|(_, last_used, seq)| (*last_used, *seq));
                for (victim_key, _, _) in idle {
                    if excess == 0 {
                        break;
                    }
                    let still_idle = registry.sessions.get(&victim_key).is_some_and(|managed| {
                        managed.in_flight.load(Ordering::Acquire) == 0
                    });
                    if !still_idle {
                        continue;
                    }
                    let mut reaped_conn = None;
                    if let Some(managed) = registry.sessions.get(&victim_key) {
                        let Ok(mut locked) = managed.manager.try_lock() else {
                            continue;
                        };
                        reaped_conn = locked.take_connection_for_reap();
                    }
                    if registry.sessions.remove(&victim_key).is_some() {
                        self.companion_state
                            .remove_thread(&victim_key.account_id, &victim_key.wire_thread_id);
                        if let Some(conn) = reaped_conn {
                            connections_to_close.push(conn);
                        }
                        excess -= 1;
                    }
                }
            }
            registry.prune_dead_account_counters();
        }
        for mut conn in connections_to_close {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    conn.close().await;
                });
            }
        }
    }

    #[doc(hidden)]
    pub fn reap_sessions_now(&self) {
        self.reap_sessions(true);
    }

    #[doc(hidden)]
    pub fn session_resource_counts_for_test(&self) -> (usize, usize, usize) {
        (
            self.registry
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .sessions
                .len(),
            self.rendered_payloads
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .len(),
            self.companion_state.thread_count(),
        )
    }

    fn rendered_payload(&self, account_id: &str, request_id: Option<&str>) -> Option<String> {
        let mut payloads = self
            .rendered_payloads
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let key = if let Some(request_id) = request_id {
            (account_id.to_owned(), request_id.to_owned())
        } else {
            payloads
                .keys()
                .find(|(account, _)| account == account_id)
                .cloned()?
        };
        let (payload, _) = payloads.remove(&key)?;
        let rendered = payload.lock().unwrap_or_else(|poison| poison.into_inner()).take();
        rendered
    }

    /// 该号当前的配额代际(写缓存前在开始处记下)。
    fn quota_gen(&self, account_id: &str) -> u64 {
        current_gen(&self.quota_gens, account_id)
    }

    /// 作废该号的配额快照:同一临界区内递增代际并删缓存。
    fn invalidate_quota(&self, account_id: &str) {
        let mut quotas = self.quotas.lock().unwrap_or_else(|poison| poison.into_inner());
        *self
            .quota_gens
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entry(account_id.to_owned())
            .or_insert(0) += 1;
        quotas.remove(account_id);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn cached_quota(&self, account_id: &str) -> Option<CachedQuota> {
        self.quotas
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(account_id)
            .cloned()
    }

    /// P1-03: 按账号当前 RT 指纹过滤配额缓存，避免原地换绑后读取到旧身份的额度/重置卡快照。
    fn cached_quota_for(&self, account: &Account) -> Option<CachedQuota> {
        let cur_rt_fp = codex_rt_fp(account);
        self.quotas
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&account.account_id)
            .filter(|cached| cached.rt_fp == cur_rt_fp)
            .cloned()
    }

    #[cfg(test)]
    fn record_recent_unauthorized(&self, account_id: &str) {
        let mut unauth = self
            .recent_unauthorized
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        unauth.retain(|_, seen| seen.elapsed() < Duration::from_secs(120));
        unauth.insert(account_id.to_owned(), Instant::now());
    }

    fn record_recent_unauthorized_if_current(&self, account_id: &str, expected_gen: u64) {
        record_recent_unauthorized_if_current_maps(
            &self.quota_gens,
            &self.recent_unauthorized,
            account_id,
            expected_gen,
        );
    }

    async fn refresh_auth_with_mode(
        &self,
        account: &Account,
        forced: bool,
    ) -> Result<Account, UpstreamError> {
        self.guard.check_account_before_send(&account.account_id)?;
        let cfg = self.config_for_account(account)?;
        let recent_unauth = {
            let mut unauth = self
                .recent_unauthorized
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            unauth
                .remove(&account.account_id)
                .is_some_and(|at| at.elapsed() < Duration::from_secs(60))
        };
        // 对齐官方 `login/src/auth/manager.rs:2346-2349`：60s 内刚发生过 401 时（含 `wham/usage` 兜底刷新），
        // 即使上层走 forced 刷新入口也统一发送 `unauthorized_recovery`，纯手动强刷才发 `forced`。
        let reason = if recent_unauth {
            RefreshReason::UnauthorizedRecovery
        } else if forced {
            RefreshReason::Forced
        } else {
            RefreshReason::ProactiveExpiry
        };
        let active_id = self.active_identity(account);
        let refreshed = refresh_account_with_identity_and_guard(
            account,
            &cfg,
            reason,
            Some(&active_id),
            Some(&self.guard),
        )
        .await?;
        // 注：不再在提交 scheduler/DB 之前抢跑修改 `companion_state.accounts`、`updates` 或 `account_revisions`
        // （防止 CAS 冲突被丢弃的刷新污染伴随快照或待写增量）；调用方（gw-app `do_refresh_and_persist`）在
        // `scheduler` 落盘新凭据后立即串行调 `sync_accounts` 同步权威 revision、伴随快照与 JWT 档位。
        self.evict_account_sessions(&account.account_id);
        Ok(refreshed)
    }
}

#[async_trait]
impl Provider for CodexProvider {
    fn family(&self) -> &'static str {
        "codex"
    }

    fn account_schema(&self) -> &'static [FieldSpec] {
        ACCOUNT_SCHEMA
    }

    fn validate_account(&self, account: &Account) -> Result<(), UpstreamError> {
        self.config.validate_account(account)
    }

    fn validate_on_load(&self) -> bool {
        true
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>, UpstreamError> {
        let catalog: Value =
            serde_json::from_str(include_str!("../vendor/models-manager/models.json"))
                .map_err(|error| UpstreamError::new(UpstreamErrorKind::Other, error.to_string()))?;
        let models = catalog["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|model| model["visibility"] == "list")
            .map(|model| ModelInfo {
                id: model["slug"].as_str().unwrap_or_default().to_owned(),
                display_name: model["display_name"].as_str().map(ToOwned::to_owned),
                context_length: model["context_window"].as_u64().map(|value| value as u32),
                supports_thinking: true,
                supports_tools: true,
                supports_vision: model["input_modalities"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item == "image")),
            })
            .collect();
        Ok(models)
    }

    async fn chat(&self, _req: ChatRequest, _ctx: &CallCtx) -> Result<ChatStream, UpstreamError> {
        Err(UpstreamError::bad_request(
            "codex 通道仅支持原生 /v1/responses，不支持 /v1/messages",
        ))
    }

    fn native_responses(&self) -> bool {
        true
    }

    fn openai_wire(&self) -> bool {
        true
    }

    fn chat_completions_wire(&self) -> bool {
        false
    }

    fn responses_wire(&self) -> bool {
        true
    }

    async fn chat_native(
        &self,
        req: NativeRequest,
        ctx: &CallCtx,
    ) -> Result<NativeStream, UpstreamError> {
        self.config.validate_account(&ctx.account)?;
        // 401 TokenInvalid 直接返回给 WorkerState::refresh_after_rejection() 走全局单锁同步刷新落库，
        // 严禁在 provider 内部维护第二套刷新锁或延迟 30s 回写整份 extra。
        self.run_native(req, ctx, &ctx.account).await
    }

    async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
        self.refresh_auth_with_mode(account, false).await
    }

    async fn refresh_auth_forced(&self, account: &Account) -> Result<Account, UpstreamError> {
        self.refresh_auth_with_mode(account, true).await
    }

    fn poll_token_updates(&self) -> Vec<(String, BTreeMap<String, Value>)> {
        for (account_id, delta) in self.companion_state.drain_extra_updates() {
            self.record_extra_update(&account_id, delta);
        }
        std::mem::take(
            &mut *self
                .updates
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        )
        .into_iter()
        .collect()
    }

    async fn account_quota(
        &self,
        account: &Account,
    ) -> Result<Option<AccountQuota>, UpstreamError> {
        self.guard.check_account_before_send(&account.account_id)?;
        let cfg = self.config_for_account(account)?;
        // 代际必须在读旧缓存**之前**记下:这份旧缓存及其失败回写都绑定这个代际,
        // 读完缓存后才发生的用卡会让回写被拒(Kimi 三审 Medium-1)。
        let gen = self.quota_gen(&account.account_id);
        let rt_fp = codex_rt_fp(account);
        let cached = self.cached_quota_for(account);
        if let Some(cached) = &cached {
            let used = cached.quota.percent_used;
            let ttl_secs = if used >= 99.0 {
                5
            } else if used >= 90.0 {
                15
            } else if used >= 75.0 {
                30
            } else {
                60
            };
            if cached.fetched_at.elapsed().as_secs() < ttl_secs {
                return Ok(Some(cached.quota.clone()));
            }
        }
        let active_id = self.active_identity(account);
        match fetch_account_quota_with_options(
            account,
            &cfg,
            Some(Arc::clone(&self.transport_pool)),
            Some(&active_id),
            Some(&self.guard),
        )
        .await
        {
            Ok(mut quota) => {
                let observed_at = SystemTime::now();
                stamp_windows_observed_at(&mut quota, observed_at);
                // 查询途中该号用过重置卡或已换绑:这份结果可能是旧代际的,既不写缓存也不污染新代际 updates。
                let stored = store_quota_if_current(
                    &self.quotas,
                    &self.quota_gens,
                    &account.account_id,
                    gen,
                    CachedQuota {
                        quota: quota.clone(),
                        fetched_at: Instant::now(),
                        observed_at,
                        rt_fp,
                    },
                );
                if stored {
                    if let Some(plan) = quota.currency.as_deref().and_then(normalize_plan_type) {
                        let cur_plan = account.extra_str("plan_type").and_then(normalize_plan_type);
                        let title = plan_display_name(&plan);
                        let cur_title = account
                            .extra_str("subscription_title")
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if cur_plan.as_deref() != Some(plan.as_str())
                            || cur_title != Some(title.as_str())
                        {
                            let mut delta = BTreeMap::new();
                            delta.insert("plan_type".to_owned(), Value::String(plan));
                            delta.insert("subscription_title".to_owned(), Value::String(title));
                            self.record_extra_update_for_account(account, delta);
                        }
                    }
                }
                Ok(Some(quota))
            }
            Err(error) => {
                if error.kind == UpstreamErrorKind::TokenInvalid
                    && !error.non_refreshable
                    && error.status_code == Some(401)
                {
                    self.record_recent_unauthorized_if_current(&account.account_id, gen);
                }
                // 仅对瞬态网络/5xx/过载/429 错误回退旧配额缓存；对 401/402/403/守卫阻断/配额耗尽/账号问题必须原样上抛，
                // 保证 worker 的 401 刷新自愈与 402/403 自动停号绝不被旧缓存吞掉。
                let can_fallback_stale = matches!(
                    error.kind,
                    UpstreamErrorKind::Network
                        | UpstreamErrorKind::ServerError
                        | UpstreamErrorKind::Overloaded
                        | UpstreamErrorKind::RateLimited
                ) && error.account_issue.is_none();
                if can_fallback_stale {
                    if let Some(mut cached) = cached {
                        cached.fetched_at = Instant::now();
                        if store_quota_if_current(
                            &self.quotas,
                            &self.quota_gens,
                            &account.account_id,
                            gen,
                            cached.clone(),
                        ) {
                            return Ok(Some(cached.quota));
                        }
                    }
                }
                Err(error)
            }
        }
    }

    fn quota_is_local(&self) -> bool {
        false
    }

    fn quota_is_passive(&self) -> bool {
        true
    }

    fn cached_account_quota(&self, account_id: &str) -> Option<AccountQuota> {
        // 先读当前权威 RT 指纹（释放锁后再读 quotas，避免嵌套锁），延续 P1-03 原地换绑隔离语义。
        let expected_rt_fp = self
            .account_revisions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(account_id)
            .map(|(_, _, _, rt_fp)| *rt_fp);
        self.quotas
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(account_id)
            .filter(|cached| expected_rt_fp.is_none_or(|exp| cached.rt_fp == exp))
            .map(|cached| cached.quota.clone())
    }

    async fn passive_account_quota(&self, account: &Account) -> Option<QuotaSnapshot> {
        self.cached_quota_for(account).map(|cached| QuotaSnapshot {
            quota: cached.quota,
            observed_at: cached.observed_at,
        })
    }

    fn reset_credit_supported(&self) -> bool {
        true
    }

    async fn consume_reset_credit(
        &self,
        account: &Account,
        redeem_request_id: &str,
    ) -> Result<gw_core::provider::ResetCreditOutcome, UpstreamError> {
        self.guard.check_account_before_send(&account.account_id)?;
        let cfg = self.config_for_account(account)?;
        // 发出前、拿到结果后各作废一次:任何与用卡交错的旧配额查询都写不回缓存。
        self.invalidate_quota(&account.account_id);
        let req_gen = self.quota_gen(&account.account_id);
        let active_id = self.active_identity(account);
        let result = crate::reset_credit::consume_reset_credit_with_options(
            account,
            &cfg,
            redeem_request_id,
            Some(Arc::clone(&self.transport_pool)),
            Some(&active_id),
            Some(&self.guard),
        )
        .await;
        let outcome = match result {
            Ok(outcome) => {
                self.invalidate_quota(&account.account_id);
                outcome
            }
            Err(error) => {
                if error.kind == UpstreamErrorKind::TokenInvalid
                    && !error.non_refreshable
                    && error.status_code == Some(401)
                {
                    self.record_recent_unauthorized_if_current(&account.account_id, req_gen);
                }
                self.invalidate_quota(&account.account_id);
                return Err(error);
            }
        };
        // 立刻真打一次 wham/usage 写入新快照(代际在两次作废之后记下,允许写回),
        // 调用方随后读到的就是用卡后的额度与卡数。失败不影响用卡结果。
        let gen = self.quota_gen(&account.account_id);
        let rt_fp = codex_rt_fp(account);
        match fetch_account_quota_with_options(
            account,
            &cfg,
            Some(Arc::clone(&self.transport_pool)),
            Some(&active_id),
            Some(&self.guard),
        )
        .await
        {
            Ok(mut quota) => {
                let observed_at = SystemTime::now();
                stamp_windows_observed_at(&mut quota, observed_at);
                store_quota_if_current(
                    &self.quotas,
                    &self.quota_gens,
                    &account.account_id,
                    gen,
                    CachedQuota {
                        quota,
                        fetched_at: Instant::now(),
                        observed_at,
                        rt_fp,
                    },
                );
            }
            Err(error) => {
                tracing::warn!(account = %account.account_id, "重置卡后回读额度失败: {error}");
            }
        }
        Ok(outcome)
    }

    fn render_upstream_payload(&self, req: &ChatRequest, account: &Account) -> Option<String> {
        let _ = req;
        self.rendered_payload(&account.account_id, None)
    }

    fn render_native_upstream_payload(
        &self,
        req: &NativeRequest,
        account: &Account,
    ) -> Option<String> {
        self.rendered_payload(&account.account_id, Some(&req.request_id))
    }

    fn take_native_diagnostics(
        &self,
        req: &NativeRequest,
        account: &Account,
    ) -> Option<NativeDiagnostics> {
        self.diagnostics
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&(account.account_id.clone(), req.request_id.clone()))
            .map(|(diag, _)| diag)
    }

    fn sync_accounts(&self, accounts: &[Arc<Account>]) {
        self.synced_accounts_active.store(true, Ordering::Release);
        let active_ids: HashSet<String> = accounts
            .iter()
            .map(|a| a.account_id.clone())
            .collect();
        let mut evicted_accounts: Vec<String> = Vec::new();
        let mut invalidated_quotas: Vec<String> = Vec::new();
        let mut proxy_changed_only: Vec<String> = Vec::new();
        let mut companion_revs: Vec<(String, u64)> = Vec::new();
        let mut plan_backfills: Vec<(String, BTreeMap<String, Value>)> = Vec::new();
        {
            let mut revs = self
                .account_revisions
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            for account in accounts {
                let proxy = account
                    .extra_str("proxy")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let cred_fp = codex_cred_fingerprint(account);
                let rt_fp = codex_rt_fp(account);
                let mode_fp = codex_mode_fingerprint(account);
                let mode_changed = {
                    let mut mode_fps = self
                        .account_mode_fps
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    mode_fps
                        .insert(account.account_id.clone(), mode_fp)
                        .is_some_and(|prev| prev != mode_fp)
                };
                if mode_changed {
                    self.account_active_modes
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .remove(&account.account_id);
                    evicted_accounts.push(account.account_id.clone());
                }
                let is_retired = self.transport_pool.is_account_retired(&account.account_id);
                let mut cred_changed = false;
                let mut unchanged_active = false;
                if let Some((existing_rev, existing_proxy, existing_cred_fp, _)) =
                    revs.get(&account.account_id)
                {
                    cred_changed = *existing_cred_fp != cred_fp;
                    if !is_retired && *existing_proxy == proxy && !cred_changed {
                        // 代理与根凭据身份均未变化且未退役：保持原 revision 不动，幂等校验，绝不驱逐活跃 WS manager。
                        let _ = self.transport_pool.sync_account_proxy_revision(
                            &account.account_id,
                            *existing_rev,
                            proxy.as_deref(),
                        );
                        companion_revs.push((account.account_id.clone(), *existing_rev));
                        unchanged_active = true;
                    }
                }
                // 对存量缺少 plan_type/subscription_title 的账号，或根凭据已提交变更后的账号，
                // 直接从本地已落库的 id_token/access_token JWT 无网络回填/校正。
                let cur_plan = account.extra_str("plan_type").and_then(normalize_plan_type);
                let cur_title = account
                    .extra_str("subscription_title")
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let missing_plan = cur_plan.is_none();
                let missing_title = cur_title.is_none();
                if missing_plan || missing_title || cred_changed {
                    if let Some(plan) = account_jwt_plan_type(account) {
                        let title = plan_display_name(&plan);
                        let mut delta = BTreeMap::new();
                        if missing_plan || (cred_changed && cur_plan.as_deref() != Some(plan.as_str())) {
                            delta.insert("plan_type".to_owned(), Value::String(plan.clone()));
                        }
                        if missing_title || (cred_changed && cur_title != Some(title.as_str())) {
                            delta.insert("subscription_title".to_owned(), Value::String(title));
                        }
                        if !delta.is_empty() {
                            plan_backfills.push((account.account_id.clone(), delta));
                        }
                    }
                }
                if unchanged_active {
                    continue;
                }
                // P1-02 & P1-03: 首次出现、有效代理变更、根凭据身份原地换绑或已退役账号重新激活时
                // 均推进 revision、驱逐旧认证 WS 连接，并在身份变化或重新激活时作废旧配额缓存。
                let next_rev = self.next_authoritative_revision(&account.account_id);
                let changed = self
                    .transport_pool
                    .sync_account_proxy_revision(&account.account_id, next_rev, proxy.as_deref())
                    .unwrap_or(false);
                if cred_changed || is_retired {
                    self.transport_pool.reset_account_state(&account.account_id);
                }
                revs.insert(account.account_id.clone(), (next_rev, proxy, cred_fp, rt_fp));
                companion_revs.push((account.account_id.clone(), next_rev));
                if changed || cred_changed || is_retired {
                    evicted_accounts.push(account.account_id.clone());
                }
                if cred_changed || is_retired {
                    invalidated_quotas.push(account.account_id.clone());
                } else if changed {
                    proxy_changed_only.push(account.account_id.clone());
                }
            }
            let removed: Vec<String> = revs
                .keys()
                .filter(|id| !active_ids.contains(*id))
                .cloned()
                .collect();
            for id in removed {
                revs.remove(&id);
                let retire_rev = self.next_authoritative_revision(&id);
                companion_revs.push((id.clone(), retire_rev));
                self.account_mode_fps
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .remove(&id);
                invalidated_quotas.push(id.clone());
                evicted_accounts.push(id);
            }
        }
        for (account_id, rev) in companion_revs {
            self.companion_state.set_authoritative_rev(&account_id, rev);
        }
        for account_id in proxy_changed_only {
            self.companion_state.reset_account_check(&account_id);
        }
        for account_id in invalidated_quotas {
            self.invalidate_quota(&account_id);
            // 严格先 reset_account 再 clear_account：与 companion::begin_request_inner 的
            // guard.account_epoch() -> claim_account_check() 形成 happens-before 偏序，杜绝 TOCTOU。
            self.companion_state.reset_account(&account_id);
            self.guard.clear_account(&account_id);
            self.updates
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&account_id);
            self.recent_unauthorized
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&account_id);
            self.account_active_modes
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&account_id);
        }
        for (account_id, delta) in plan_backfills {
            self.record_extra_update(&account_id, delta);
        }
        // 也驱逐任何仍在 sessions 缓存中但已不在活跃账号集内的旧账号
        {
            let registry = self
                .registry
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            for key in registry.sessions.keys() {
                if !active_ids.contains(&key.account_id)
                    && !evicted_accounts.contains(&key.account_id)
                {
                    evicted_accounts.push(key.account_id.clone());
                }
            }
        }
        for account_id in evicted_accounts {
            self.evict_account_sessions(&account_id);
        }
        self.transport_pool.retire_removed_accounts(&active_ids);
        self.transport_pool.sweep_idle();
    }

    fn sweep_idle_transports(&self) {
        self.reap_sessions(false);
        self.transport_pool.sweep_idle();
    }

    fn refresh_lead_secs(&self) -> u64 {
        300
    }

    fn apply_hot_settings(&self, settings: &Value) -> Result<(), String> {
        if let Some(enabled) = settings
            .get("codex_companion_enabled")
            .and_then(Value::as_bool)
        {
            self.companion_enabled.store(enabled, Ordering::Relaxed);
        }
        if let Some(enabled) = settings
            .get("codex_analytics_enabled")
            .and_then(Value::as_bool)
        {
            self.analytics_enabled.store(enabled, Ordering::Relaxed);
            self.companion_state.set_analytics_enabled(enabled);
        }
        if let Some(enabled) = settings
            .get("codex_allow_fast_tier")
            .and_then(Value::as_bool)
        {
            self.allow_fast_tier.store(enabled, Ordering::Relaxed);
        }
        if let Some(effort) = settings
            .get("codex_default_reasoning_effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            *self
                .default_reasoning_effort
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = effort.to_owned();
        }
        if let Some(policy) = settings
            .get("codex_client_mode_policy")
            .and_then(Value::as_str)
            .and_then(CodexClientModePolicy::parse)
        {
            self.set_client_mode_policy(policy);
        }
        if let Some(limit) = settings
            .get("codex_max_ws_per_account")
            .and_then(Value::as_u64)
        {
            self.set_max_ws_and_trim_idle_sessions((limit as usize).max(1));
        }
        Ok(())
    }

    fn hot_settings_supported(&self) -> bool {
        true
    }

    fn feature_config_health(&self) -> Option<Value> {
        Some(self.guard.snapshot())
    }

    fn reset_protocol_guard(&self) {
        self.guard.reset();
    }

    fn reset_protocol_guard_if_seq(&self, expected_seq: Option<u64>) -> Result<u64, u64> {
        self.guard.reset_if_seq(expected_seq)
    }

    fn clear_account_protocol_guard(&self, account_id: &str) {
        self.companion_state.reset_account(account_id);
        self.guard.clear_account(account_id);
        self.invalidate_quota(account_id);
    }

    async fn oauth_exchange(
        &self,
        proxy: Option<&str>,
        code: &str,
        verifier: &str,
        state: &str,
    ) -> Result<Value, UpstreamError> {
        crate::oauth::exchange_authorization_code(
            &self.config,
            Some(&self.guard),
            proxy,
            code,
            verifier,
            state,
        )
        .await
    }
}

fn event_emits_answer_or_tool_content(event_type: &str, json: &str) -> bool {
    if matches!(
        event_type,
        "response.output_text.delta"
            | "response.output_text.done"
            | "response.refusal.delta"
            | "response.refusal.done"
            | "response.function_call_arguments.delta"
            | "response.custom_tool_call_input.delta"
    ) {
        return true;
    }
    if event_type == "response.output_item.done" {
        if let Ok(val) = serde_json::from_str::<Value>(json) {
            if let Some(item_type) = val.pointer("/item/type").and_then(Value::as_str) {
                return matches!(
                    item_type,
                    "message"
                        | "function_call"
                        | "custom_tool_call"
                        | "local_shell_call"
                        | "computer_call"
                );
            }
        }
    }
    false
}

fn delivery_for_start_error(error: &crate::transport::TransportError) -> RequestDelivery {
    use crate::transport::TransportError as E;
    match error {
        // 请求发出后的超时（HTTP TTFB / body read / WS 读写超时）一律判 Unknown，防止重复推理。
        E::RequestWritten(_) | E::Timeout => RequestDelivery::Unknown,
        E::UpstreamStatus { status, .. } => {
            if (400..500).contains(status) {
                RequestDelivery::NotSubmitted
            } else {
                RequestDelivery::Unknown
            }
        }
        E::UpstreamEvent { status, body } => {
            if status.is_some_and(|status| (400..500).contains(&status))
                || crate::auth::is_explicit_pre_generation_rejection_json(body)
            {
                RequestDelivery::NotSubmitted
            } else {
                RequestDelivery::Unknown
            }
        }
        // 仅明确发生在提交请求前的建连/握手超时与本地出站 schema 拦截才判 NotSubmitted。
        E::LocalSchema(_)
        | E::ConnectTimeout
        | E::Io(_)
        | E::Tls(_)
        | E::Url(_)
        | E::Http(_)
        | E::WebSocket(_)
        | E::PreviousResponseNotFound
        | E::WebSocketConnectionLimitReached
        | E::WebsocketMessageTooLarge => RequestDelivery::NotSubmitted,
        E::Json(_) | E::Rewrite(_) | E::Protocol(_) => RequestDelivery::Unknown,
    }
}

fn current_gen(gens: &Mutex<HashMap<String, u64>>, account_id: &str) -> u64 {
    gens.lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(account_id)
        .copied()
        .unwrap_or(0)
}

/// 锁序严格 `quota_gens -> recent_unauthorized`：仅当账号配额代际仍与请求发起时一致才登记 401 恢复标记，
/// 杜绝凭据换绑/移除后在途旧流或旧用卡请求污染新凭据的 `unauthorized_recovery`。
fn record_recent_unauthorized_if_current_maps(
    quota_gens: &Mutex<HashMap<String, u64>>,
    recent_unauthorized: &Mutex<HashMap<String, Instant>>,
    account_id: &str,
    expected_gen: u64,
) {
    let gens = quota_gens
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if gens.get(account_id).copied().unwrap_or(0) != expected_gen {
        return;
    }
    let mut unauth = recent_unauthorized
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    unauth.retain(|_, seen| seen.elapsed() < Duration::from_secs(120));
    unauth.insert(account_id.to_owned(), Instant::now());
}

/// 代际没变才写入(比对与写入在同一把 `quotas` 锁内,锁序 quotas → gens)。返回是否写入。
fn store_quota_if_current(
    quotas: &Mutex<HashMap<String, CachedQuota>>,
    gens: &Mutex<HashMap<String, u64>>,
    account_id: &str,
    gen: u64,
    cached: CachedQuota,
) -> bool {
    let mut quotas = quotas.lock().unwrap_or_else(|poison| poison.into_inner());
    if current_gen(gens, account_id) != gen {
        return false;
    }
    quotas.insert(account_id.to_owned(), cached);
    true
}

#[allow(clippy::too_many_arguments)]
fn cache_quota(
    quotas: &Mutex<HashMap<String, CachedQuota>>,
    gens: &Mutex<HashMap<String, u64>>,
    account_id: &str,
    gen: u64,
    rt_fp: Option<u64>,
    snapshots: &[RateLimitSnapshot],
    observed_at: SystemTime,
    fallback_plan: Option<&(String, String)>,
) {
    let windows = windows_from_snapshots(snapshots);
    if windows.is_empty() {
        return;
    }
    // 流内的 rate-limit 快照只带窗口:标签、档位、重置卡张数仅在同 RT 身份下沿用上一份 wham/usage 的结果,
    // 否则每次普通推理都会把卡数抹成「不知道」(Kimi 审查 L1)；若尚无 wham/usage，则回退使用
    // accounts/check 或 JWT/extra 已知档位，确保冷启首轮即可在面板展示档位。同一把锁内读改写;
    // 流开始后该号用过重置卡/换绑(代际变了)或已有更新时刻的同身份观测快照就不写，避免陈旧快照误解冷却。
    let mut quotas = quotas.lock().unwrap_or_else(|poison| poison.into_inner());
    if current_gen(gens, account_id) != gen {
        return;
    }
    if let Some(existing) = quotas.get(account_id) {
        if existing.rt_fp == rt_fp && existing.observed_at > observed_at {
            return;
        }
    }
    let previous = quotas
        .get(account_id)
        .filter(|cached| cached.rt_fp == rt_fp)
        .map(|cached| &cached.quota);
    let currency = previous
        .and_then(|q| q.currency.clone())
        .or_else(|| fallback_plan.map(|(currency, _)| currency.clone()));
    let mut quota = AccountQuota::from_windows(windows, currency);
    quota.plan_tier = previous
        .and_then(|q| q.plan_tier.clone())
        .or_else(|| fallback_plan.map(|(_, tier)| tier.clone()));
    quota.reset_credits = previous.and_then(|q| q.reset_credits);
    stamp_windows_observed_at(&mut quota, observed_at);
    quotas.insert(
        account_id.to_owned(),
        CachedQuota {
            quota,
            fetched_at: Instant::now(),
            observed_at,
            rt_fp,
        },
    );
}

/// 将待落库的 Codex 身份增量与当前账号 `extra` 对账：
/// - `codex_client_version` 仅在缺失或严格更大（单调 semver 升级）时采纳，绝不降级；
/// - `codex_home_dir` 仅在缺失、为空串或旧水印路径（`/home/codex` / `/Users/codex`）时允许升级为非水印路径；
/// - 其余 `codex_*` 身份字段仅在当前缺失或为空串时补齐，绝不覆盖已有 `codex_installation_id` 等固化值；
/// - 非 `codex_*` 键原样透传。
pub fn reconcile_codex_identity_delta(
    current_extra: &BTreeMap<String, Value>,
    delta: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for (key, value) in delta {
        if key == "codex_client_version" {
            let incoming = value.as_str().map(str::trim).unwrap_or_default();
            if incoming.is_empty() {
                continue;
            }
            let current = current_extra
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if current.is_empty() || semver_gt(incoming, current) {
                out.insert(key.clone(), Value::String(incoming.to_owned()));
            }
        } else if key == "codex_home_dir" {
            let incoming = value.as_str().map(str::trim).unwrap_or_default();
            if incoming.is_empty() || crate::identity::is_watermark_home_dir(incoming) {
                continue;
            }
            let current = current_extra
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if current.is_empty() || crate::identity::is_watermark_home_dir(current) {
                out.insert(key.clone(), Value::String(incoming.to_owned()));
            }
        } else if key.starts_with("codex_") {
            let current = current_extra
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            let incoming = value.as_str().map(str::trim).unwrap_or_default();
            let allow_canonical_migration = match key.as_str() {
                "codex_terminal" => {
                    crate::identity::is_legacy_invalid_terminal(current)
                        && incoming == "WindowsTerminal"
                }
                "codex_arch" => {
                    current.eq_ignore_ascii_case("aarch64")
                        && incoming == "arm64"
                        && current_extra
                            .get("codex_os_type")
                            .and_then(Value::as_str)
                            .is_some_and(|os| crate::identity::runtime_os_for_type(os) == "macos")
                }
                "codex_originator" => {
                    current.eq_ignore_ascii_case("codex_desktop") && incoming == "Codex Desktop"
                }
                "codex_timezone" => {
                    !incoming.is_empty()
                        && crate::identity::explicit_geo_timezone_from_btree(current_extra)
                            .as_deref()
                            == Some(incoming)
                        && current != incoming
                }
                _ => false,
            };
            if current.is_empty() || allow_canonical_migration {
                out.insert(key.clone(), value.clone());
            }
        } else {
            out.insert(key.clone(), value.clone());
        }
    }
    out
}

fn semver_gt(lhs: &str, rhs: &str) -> bool {
    match (
        crate::guard::parse_semver_triple(lhs),
        crate::guard::parse_semver_triple(rhs),
    ) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

struct DiagFlushGuard {
    diag: crate::diag::CodexDiag,
    diagnostics: Arc<Mutex<HashMap<RequestKey, (NativeDiagnostics, Instant)>>>,
    request_key: RequestKey,
    account_id: String,
    effort: Option<String>,
    flushed: bool,
}

impl DiagFlushGuard {
    fn observe(&mut self, event_type: &str, json: &str) {
        self.diag.observe(event_type, json);
    }

    fn flush(&mut self, transport: &str, usage: Option<&crate::transport::stream::Usage>) {
        if self.flushed {
            return;
        }
        self.flushed = true;
        let snap = self
            .diag
            .log(&self.account_id, self.effort.as_deref(), transport, usage);
        store_diagnostics(&self.diagnostics, self.request_key.clone(), snap);
    }
}

impl Drop for DiagFlushGuard {
    fn drop(&mut self) {
        self.flush("ws", None);
    }
}

fn store_diagnostics(
    diagnostics: &Mutex<HashMap<RequestKey, (NativeDiagnostics, Instant)>>,
    key: RequestKey,
    snap: CodexDiagSnapshot,
) {
    diagnostics
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(key, (snap.to_native_diagnostics(), Instant::now()));
}

fn unwrap_upstream_event_body(error: &crate::transport::TransportError) -> Option<&str> {
    use crate::transport::TransportError as E;
    match error {
        E::UpstreamEvent { body, .. } => Some(body.as_str()),
        E::RequestWritten(inner) => unwrap_upstream_event_body(inner),
        _ => None,
    }
}

/// 从客户端线缆头或请求体提取原始可区分的线程标识（如 `team/a` vs `team/b`），保留供内部隔离；
/// 严禁把网关内部 `ctx.session_id`（可能包含 `group\0session` 亲和键）当作客户端 thread_id，
/// 且外发线缆头/体的 wire-safe 清洗由 translator 单独负责。
fn raw_client_thread_id(request: &NativeRequest) -> String {
    for candidate in ["thread-id", "session-id"] {
        if let Some(value) = request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(candidate))
            .map(|(_, value)| value.trim())
            .filter(|v| !v.is_empty() && !v.contains('\0'))
        {
            return value.to_owned();
        }
    }
    serde_json::from_str::<Value>(&request.body)
        .ok()
        .and_then(|body| {
            body["prompt_cache_key"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty() && !v.contains('\0'))
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default()
}

/// 组装仅供内部隔离使用的会话作用域键（包含 authenticated client/group 与调度会话键），永不写入上游报文。
fn internal_session_scope(request: &NativeRequest, ctx: &CallCtx) -> String {
    let scope = request.session_scope.as_deref().unwrap_or("");
    if !scope.is_empty() && !ctx.session_id.is_empty() {
        format!("{scope}\0{}", ctx.session_id)
    } else if !scope.is_empty() {
        scope.to_owned()
    } else if !ctx.session_id.is_empty() {
        ctx.session_id.clone()
    } else {
        request.request_id.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::TransportError;

    fn weekly_snapshot(pct: f64) -> RateLimitSnapshot {
        RateLimitSnapshot {
            limit_id: "codex".into(),
            primary: Some(crate::transport::stream::RateLimitWindow {
                used_percent: pct,
                window_minutes: Some(10080),
                reset_at: Some(1),
            }),
            secondary: None,
        }
    }

    /// 流内 rate-limit 快照只更新窗口,不能把 wham/usage 读到的卡数/档位抹掉(Kimi L1)。
    #[test]
    fn stream_snapshot_keeps_reset_credits_label_and_tier() {
        let quotas = Mutex::new(HashMap::new());
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_010);
        let t_old = SystemTime::UNIX_EPOCH + Duration::from_secs(900);
        let mut first = AccountQuota::from_windows(Vec::new(), Some("PROLITE".into()));
        first.plan_tier = Some("Pro".into());
        first.reset_credits = Some(2);
        quotas.lock().unwrap().insert(
            "a".to_string(),
            CachedQuota {
                quota: first,
                fetched_at: Instant::now(),
                observed_at: t0,
                rt_fp: Some(111),
            },
        );
        let gens = Mutex::new(HashMap::new());
        // 陈旧 observed_at 不得覆盖新快照
        cache_quota(&quotas, &gens, "a", 0, Some(111), &[weekly_snapshot(99.0)], t_old, None);
        assert_eq!(quotas.lock().unwrap().get("a").unwrap().quota.percent_used, 0.0);
        // 更新时刻快照允许覆盖，并保留卡数/档位与真实 observed_at
        cache_quota(&quotas, &gens, "a", 0, Some(111), &[weekly_snapshot(40.0)], t1, None);
        let entry = quotas.lock().unwrap().get("a").unwrap().clone();
        assert_eq!(entry.observed_at, t1);
        assert_eq!(entry.quota.reset_credits, Some(2));
        assert_eq!(entry.quota.plan_tier.as_deref(), Some("Pro"));
        assert_eq!(entry.quota.currency.as_deref(), Some("PROLITE"));
        assert_eq!(entry.quota.percent_used, 40.0);
        assert_eq!(entry.quota.windows[0].observed_at, Some(1_010));
        // 没有上一份但传入回退档位时自动补全档位与标签，卡数仍为 None
        let plus_fallback = ("PLUS".to_owned(), "Plus".to_owned());
        cache_quota(
            &quotas,
            &gens,
            "b",
            0,
            Some(222),
            &[weekly_snapshot(10.0)],
            t1,
            Some(&plus_fallback),
        );
        let b_entry = quotas.lock().unwrap().get("b").unwrap().clone();
        assert_eq!(b_entry.quota.reset_credits, None);
        assert_eq!(b_entry.quota.plan_tier.as_deref(), Some("Plus"));
        assert_eq!(b_entry.quota.currency.as_deref(), Some("PLUS"));
        assert_eq!(b_entry.quota.windows[0].observed_at, Some(1_010));
    }

    /// 用卡递增代际:代际变化前开始的查询 / 推理流不得写回,之后开始的可以(Kimi M5)。
    #[test]
    fn quota_generation_blocks_stale_writers_from_queries_and_streams() {
        let p = CodexProvider::new(CodexConfig::default());
        let old_gen = p.quota_gen("a");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000);
        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(2_010);
        p.quotas.lock().unwrap().insert(
            "a".to_string(),
            CachedQuota {
                quota: AccountQuota::from_windows(Vec::new(), None),
                fetched_at: Instant::now(),
                observed_at: t0,
                rt_fp: Some(111),
            },
        );
        p.invalidate_quota("a");
        assert!(p.cached_quota("a").is_none(), "作废即删缓存");
        let new_gen = p.quota_gen("a");
        assert_ne!(old_gen, new_gen);

        // 旧查询晚到:不写
        let stale = CachedQuota {
            quota: AccountQuota::from_windows(Vec::new(), None),
            fetched_at: Instant::now(),
            observed_at: t1,
            rt_fp: Some(111),
        };
        assert!(!store_quota_if_current(&p.quotas, &p.quota_gens, "a", old_gen, stale));
        assert!(p.cached_quota("a").is_none());
        // 旧推理流晚到:不写
        cache_quota(&p.quotas, &p.quota_gens, "a", old_gen, Some(111), &[weekly_snapshot(100.0)], t1, None);
        assert!(p.cached_quota("a").is_none(), "用卡前开始的流不得写回 100% 旧窗口");
        // 新查询:写
        let mut fresh = AccountQuota::from_windows(Vec::new(), None);
        fresh.reset_credits = Some(1);
        assert!(store_quota_if_current(
            &p.quotas,
            &p.quota_gens,
            "a",
            new_gen,
            CachedQuota {
                quota: fresh,
                fetched_at: Instant::now(),
                observed_at: t0,
                rt_fp: Some(111),
            },
        ));
        // 新流:写,且保留卡数
        cache_quota(&p.quotas, &p.quota_gens, "a", new_gen, Some(111), &[weekly_snapshot(3.0)], t1, None);
        let q = p.cached_quota("a").unwrap().quota;
        assert_eq!((q.percent_used, q.reset_credits), (3.0, Some(1)));
        assert_eq!(p.quota_gen("b"), 0, "别的号不受影响");
    }

    #[test]
    fn cached_account_quota_exposes_live_snapshot_and_backfills_jwt_plan_type_on_sync() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;

        let mk_jwt = |plan: &str| {
            let payload = URL_SAFE_NO_PAD.encode(format!(
                r#"{{"email":"u@example.com","https://api.openai.com/auth":{{"chatgpt_plan_type":"{plan}"}},"exp":4102444800}}"#
            ));
            format!("hdr.{payload}.sig")
        };

        let p = CodexProvider::new(CodexConfig::default());
        let mut acct_a = Account {
            account_id: "cx-live".to_owned(),
            provider: "codex".to_owned(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([
                ("id_token".to_owned(), Value::String(mk_jwt("plus"))),
                ("access_token".to_owned(), Value::String("at-a".to_owned())),
                ("refresh_token".to_owned(), Value::String("rt-a".to_owned())),
                ("chatgpt_account_id".to_owned(), Value::String("cgpt-a".to_owned())),
                ("proxy".to_owned(), Value::String("http://127.0.0.1:18080".to_owned())),
            ]),
        };
        p.sync_accounts(&[Arc::new(acct_a.clone())]);

        // 1) sync_accounts 自动从 id_token JWT 回填 plan_type & subscription_title
        let updates = p.poll_token_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0, "cx-live");
        assert_eq!(updates[0].1.get("plan_type"), Some(&Value::String("plus".to_owned())));
        assert_eq!(
            updates[0].1.get("subscription_title"),
            Some(&Value::String("Plus".to_owned()))
        );

        // 已落库后再 sync 不重复产生增量
        acct_a.extra.insert("plan_type".to_owned(), Value::String("plus".to_owned()));
        acct_a.extra.insert("subscription_title".to_owned(), Value::String("Plus".to_owned()));
        p.sync_accounts(&[Arc::new(acct_a.clone())]);
        assert!(p.poll_token_updates().is_empty());

        // 2) 流内缓存后 cached_account_quota() 立即返回窗口 + 档位（无需等待被动 sweep）
        let gen = p.quota_gen("cx-live");
        let fallback = ("PLUS".to_owned(), "Plus".to_owned());
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(3_000);
        cache_quota(
            &p.quotas,
            &p.quota_gens,
            "cx-live",
            gen,
            codex_rt_fp(&acct_a),
            &[weekly_snapshot(12.0)],
            t,
            Some(&fallback),
        );
        let live = p.cached_account_quota("cx-live").expect("应立即返回内存快照");
        assert_eq!(live.percent_used, 12.0);
        assert_eq!(live.plan_tier.as_deref(), Some("Plus"));
        assert_eq!(live.currency.as_deref(), Some("PLUS"));

        // 3) 原地换绑新 RT 后 cached_account_quota() 必须立即作废，绝不泄露旧身份额度
        let mut acct_b = acct_a.clone();
        acct_b.extra.insert("refresh_token".to_owned(), Value::String("rt-b".to_owned()));
        acct_b.extra.insert("id_token".to_owned(), Value::String(mk_jwt("bad plan with spaces!")));
        p.sync_accounts(&[Arc::new(acct_b)]);
        assert!(
            p.cached_account_quota("cx-live").is_none(),
            "原地换绑 RT 后 cached_account_quota 必须立即返回 None"
        );
    }

    #[test]
    fn start_delivery_distinguishes_rejection_connection_and_written_request() {
        for status in [400, 401, 402, 403, 404, 408, 409, 413, 422, 429] {
            assert_eq!(
                delivery_for_start_error(&TransportError::UpstreamStatus {
                    status,
                    headers: Vec::new(),
                    message: String::new(),
                }),
                RequestDelivery::NotSubmitted
            );
            assert_eq!(
                delivery_for_start_error(&TransportError::UpstreamEvent {
                    status: Some(status),
                    body: "{}".to_owned(),
                }),
                RequestDelivery::NotSubmitted
            );
        }
        for error in [
            TransportError::ConnectTimeout,
            TransportError::Tls("tls".to_owned()),
            TransportError::Url("url".to_owned()),
            TransportError::Http("connect".to_owned()),
            TransportError::WebSocket("connect".to_owned()),
            TransportError::Io(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused")),
        ] {
            assert_eq!(delivery_for_start_error(&error), RequestDelivery::NotSubmitted);
        }
        // Post-submit timeout (TTFB/body/WS) must be Unknown so worker does not duplicate inference.
        assert_eq!(
            delivery_for_start_error(&TransportError::Timeout),
            RequestDelivery::Unknown
        );
        assert_eq!(
            delivery_for_start_error(&TransportError::UpstreamStatus {
                status: 500,
                headers: Vec::new(),
                message: String::new(),
            }),
            RequestDelivery::Unknown
        );
        assert_eq!(
            delivery_for_start_error(&TransportError::RequestWritten(Box::new(
                TransportError::Timeout,
            ))),
            RequestDelivery::Unknown
        );
        // Post-send HTTP connection reset wrapped in RequestWritten must be Unknown (no duplicate inference).
        assert_eq!(
            delivery_for_start_error(&TransportError::RequestWritten(Box::new(
                TransportError::Http("connection reset by peer".to_owned()),
            ))),
            RequestDelivery::Unknown
        );
        // Unwrapping RequestWritten(UpstreamEvent) must expose the event body for pre-stream CodexDiag.
        let wrapped = TransportError::RequestWritten(Box::new(TransportError::UpstreamEvent {
            status: Some(500),
            body: r#"{"type":"response.failed","error":{"code":"server_error"}}"#.to_owned(),
        }));
        assert_eq!(
            unwrap_upstream_event_body(&wrapped),
            Some(r#"{"type":"response.failed","error":{"code":"server_error"}}"#)
        );
        assert_eq!(
            delivery_for_start_error(&TransportError::UpstreamEvent {
                status: None,
                body: r#"{"error":{"code":"usage_limit_reached"}}"#.to_owned(),
            }),
            RequestDelivery::NotSubmitted
        );
        // 无状态码且仅带 error.type="usage_limit_reached" 的明确限额拒绝也必须判 NotSubmitted 以允许切号。
        assert_eq!(
            delivery_for_start_error(&TransportError::UpstreamEvent {
                status: None,
                body: r#"{"type":"error","error":{"type":"usage_limit_reached","message":"quota exceeded"}}"#.to_owned(),
            }),
            RequestDelivery::NotSubmitted
        );
        assert_eq!(
            delivery_for_start_error(&TransportError::UpstreamEvent {
                status: None,
                body: r#"{"error":{"message":"token count 1401"}}"#.to_owned(),
            }),
            RequestDelivery::Unknown
        );
    }

    #[test]
    fn reconcile_codex_identity_delta_never_downgrades_or_clobbers_existing_fields() {
        let mut current = BTreeMap::new();
        current.insert("codex_client_version".to_owned(), Value::String("0.180.0".to_owned()));
        current.insert(
            "codex_installation_id".to_owned(),
            Value::String("existing-id".to_owned()),
        );

        let mut stale_delta = BTreeMap::new();
        stale_delta.insert("codex_client_version".to_owned(), Value::String("0.177.3".to_owned()));
        stale_delta.insert(
            "codex_installation_id".to_owned(),
            Value::String("stale-id".to_owned()),
        );
        stale_delta.insert("codex_terminal".to_owned(), Value::String("xterm".to_owned()));

        let reconciled = reconcile_codex_identity_delta(&current, &stale_delta);
        assert!(!reconciled.contains_key("codex_client_version"), "绝不降级版本号");
        assert!(!reconciled.contains_key("codex_installation_id"), "绝不覆盖已有 installation_id");
        assert_eq!(
            reconciled.get("codex_terminal").and_then(Value::as_str),
            Some("xterm"),
            "缺失字段允许补齐"
        );

        let mut upgrade_delta = BTreeMap::new();
        upgrade_delta.insert("codex_client_version".to_owned(), Value::String("0.181.0".to_owned()));
        let upgraded = reconcile_codex_identity_delta(&current, &upgrade_delta);
        assert_eq!(
            upgraded.get("codex_client_version").and_then(Value::as_str),
            Some("0.181.0")
        );

        // 旧水印 home_dir（/Users/codex、/home/codex）允许升级为非水印路径；正常 home_dir 不得覆写。
        let mut legacy_home = BTreeMap::new();
        legacy_home.insert(
            "codex_home_dir".to_owned(),
            Value::String("/Users/codex".to_owned()),
        );
        let mut clean_home_delta = BTreeMap::new();
        clean_home_delta.insert(
            "codex_home_dir".to_owned(),
            Value::String("/home/alex".to_owned()),
        );
        let migrated = reconcile_codex_identity_delta(&legacy_home, &clean_home_delta);
        assert_eq!(
            migrated.get("codex_home_dir").and_then(Value::as_str),
            Some("/home/alex")
        );

        let mut custom_home = BTreeMap::new();
        custom_home.insert(
            "codex_home_dir".to_owned(),
            Value::String("/home/alice".to_owned()),
        );
        assert!(
            !reconcile_codex_identity_delta(&custom_home, &clean_home_delta)
                .contains_key("codex_home_dir"),
            "已有合法非水印 home_dir 不得被覆写"
        );
        let mut watermark_delta = BTreeMap::new();
        watermark_delta.insert(
            "codex_home_dir".to_owned(),
            Value::String("/home/codex".to_owned()),
        );
        assert!(
            !reconcile_codex_identity_delta(&BTreeMap::new(), &watermark_delta)
                .contains_key("codex_home_dir"),
            "不得把水印 home_dir 写入账号 extra"
        );

        // 5 项官方 0.178.0 规范化迁移：
        // 1) Windows 水印 C:\Users\codex -> 非水印路径
        // 2) Windows terminal windows_terminal -> WindowsTerminal
        // 3) macOS arch aarch64 -> arm64
        // 4) originator codex_desktop -> Codex Desktop
        // 5) B15 显式出口地理时区对齐（仅在出口明确声明 geo 时区时覆写旧时区）
        let mut cur = BTreeMap::from([
            ("codex_home_dir".to_owned(), Value::String(r"C:\Users\codex".to_owned())),
            ("codex_os_type".to_owned(), Value::String("Windows".to_owned())),
            ("codex_terminal".to_owned(), Value::String("windows_terminal".to_owned())),
            ("codex_originator".to_owned(), Value::String("codex_desktop".to_owned())),
            (
                "egress_geo".to_owned(),
                serde_json::json!({"iana_timezone": "Asia/Tokyo"}),
            ),
            ("codex_timezone".to_owned(), Value::String("America/New_York".to_owned())),
        ]);
        let delta = BTreeMap::from([
            ("codex_home_dir".to_owned(), Value::String(r"C:\Users\alex".to_owned())),
            ("codex_terminal".to_owned(), Value::String("WindowsTerminal".to_owned())),
            ("codex_originator".to_owned(), Value::String("Codex Desktop".to_owned())),
            ("codex_timezone".to_owned(), Value::String("Asia/Tokyo".to_owned())),
        ]);
        let migrated_all = reconcile_codex_identity_delta(&cur, &delta);
        assert_eq!(migrated_all.get("codex_home_dir").and_then(Value::as_str), Some(r"C:\Users\alex"));
        assert_eq!(migrated_all.get("codex_terminal").and_then(Value::as_str), Some("WindowsTerminal"));
        assert_eq!(migrated_all.get("codex_originator").and_then(Value::as_str), Some("Codex Desktop"));
        assert_eq!(migrated_all.get("codex_timezone").and_then(Value::as_str), Some("Asia/Tokyo"));

        // macOS aarch64 -> arm64 迁移
        cur.insert("codex_os_type".to_owned(), Value::String("Mac OS".to_owned()));
        cur.insert("codex_arch".to_owned(), Value::String("aarch64".to_owned()));
        let mac_delta = BTreeMap::from([("codex_arch".to_owned(), Value::String("arm64".to_owned()))]);
        let mac_migrated = reconcile_codex_identity_delta(&cur, &mac_delta);
        assert_eq!(mac_migrated.get("codex_arch").and_then(Value::as_str), Some("arm64"));
    }

    #[test]
    fn local_schema_error_delivers_not_submitted_and_maps_to_bad_request() {
        let err = TransportError::LocalSchema("forbidden key".to_owned());
        assert_eq!(delivery_for_start_error(&err), RequestDelivery::NotSubmitted);
        let mapped = map_transport_error(err);
        assert_eq!(mapped.kind, UpstreamErrorKind::BadRequest);
        assert_eq!(mapped.delivery, RequestDelivery::NotSubmitted);
    }

    #[test]
    fn hot_lowering_max_ws_immediately_trims_excess_idle_sessions() {
        let p = CodexProvider::new(CodexConfig::default());
        let endpoints = p.config.endpoints();
        let now = Instant::now();
        {
            let mut registry = p.registry.lock().unwrap();
            for (i, thread) in ["t1", "t2", "t3"].into_iter().enumerate() {
                let key = WsSessionKey {
                    account_id: "acct-ws".to_owned(),
                    client_mode: CodexClientMode::Cli,
                    scope_key: "scope".to_owned(),
                    raw_thread_id: thread.to_owned(),
                    wire_thread_id: thread.to_owned(),
                };
                registry.sessions.insert(
                    key,
                    ManagedSession {
                        proxy_url: Some("http://127.0.0.1:8080".to_owned()),
                        proxy_revision: 1,
                        last_used: now + Duration::from_secs(i as u64),
                        last_used_seq: i as u64,
                        in_flight: Arc::new(AtomicUsize::new(0)),
                        manager: Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
                            TransportConfig::default(),
                            endpoints.clone(),
                        ))),
                    },
                );
            }
        }
        assert_eq!(p.registry.lock().unwrap().sessions.len(), 3);

        // 热更新将上限从 3 调低到 1 -> 立即按 LRU 淘汰 t1、t2，仅保留最新 t3
        p.apply_hot_settings(&serde_json::json!({"codex_max_ws_per_account": 1}))
            .unwrap();
        let remaining: Vec<String> = p
            .registry
            .lock()
            .unwrap()
            .sessions
            .keys()
            .map(|k| k.raw_thread_id.clone())
            .collect();
        assert_eq!(remaining, vec!["t3".to_owned()]);
    }

    #[tokio::test]
    async fn cached_session_reuse_enforces_lowered_max_ws_limit() {
        let p = CodexProvider::new(CodexConfig::default());
        let endpoints = p.config.endpoints();
        let proxy = "http://127.0.0.1:18080";
        let mut account = Account {
            account_id: "acct-cached-ws".to_owned(),
            provider: "codex".to_owned(),
            max_concurrency: 4,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::new(),
        };
        account
            .extra
            .insert("access_token".to_owned(), Value::String("tok".to_owned()));
        account
            .extra
            .insert("refresh_token".to_owned(), Value::String("rt".to_owned()));
        account
            .extra
            .insert("id_token".to_owned(), Value::String("id-tok".to_owned()));
        account.extra.insert(
            "chatgpt_account_id".to_owned(),
            Value::String("cgpt-acct".to_owned()),
        );
        account
            .extra
            .insert("proxy".to_owned(), Value::String(proxy.to_owned()));
        let account = Arc::new(account);
        p.sync_accounts(std::slice::from_ref(&account));
        let rev = p.transport_pool.account_revision(&account.account_id);

        // 先构造两个属于同一账号的已缓存会话：t1 正在活跃（in_flight=1），t2 空闲（in_flight=0）
        let t1_uuid = "11111111-1111-4111-8111-111111111111";
        let t2_uuid = "22222222-2222-4222-8222-222222222222";
        let now = Instant::now();
        {
            let mut registry = p.registry.lock().unwrap();
            registry.sessions.insert(
                WsSessionKey {
                    account_id: account.account_id.clone(),
                    client_mode: CodexClientMode::Cli,
                    scope_key: "scope-a\0sess-t1".to_owned(),
                    raw_thread_id: t1_uuid.to_owned(),
                    wire_thread_id: t1_uuid.to_owned(),
                },
                ManagedSession {
                    proxy_url: Some(proxy.to_owned()),
                    proxy_revision: rev,
                    last_used: now,
                    last_used_seq: 1,
                    in_flight: Arc::new(AtomicUsize::new(1)),
                    manager: Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
                        TransportConfig::default(),
                        endpoints.clone(),
                    ))),
                },
            );
            registry.sessions.insert(
                WsSessionKey {
                    account_id: account.account_id.clone(),
                    client_mode: CodexClientMode::Cli,
                    scope_key: "scope-a\0sess-t2".to_owned(),
                    raw_thread_id: t2_uuid.to_owned(),
                    wire_thread_id: t2_uuid.to_owned(),
                },
                ManagedSession {
                    proxy_url: Some(proxy.to_owned()),
                    proxy_revision: rev,
                    last_used: now + Duration::from_secs(1),
                    last_used_seq: 2,
                    in_flight: Arc::new(AtomicUsize::new(0)),
                    manager: Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
                        TransportConfig::default(),
                        endpoints,
                    ))),
                },
            );
        }

        // 将上限直接改为 1（模拟两个会话同时活跃时热更新下调后，t2 刚变空闲又来复用请求）
        {
            let mut reg = p.registry.lock().unwrap();
            reg.max_ws_per_account = 1;
            reg.max_ws_explicit = true;
        }
        let req = NativeRequest::from_responses_body(
            serde_json::json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
            })
            .to_string(),
            vec![("session-id".to_owned(), t2_uuid.to_owned())],
        )
        .unwrap()
        .with_session_scope("scope-a");
        let ctx = CallCtx {
            account: Arc::clone(&account),
            session_id: "sess-t2".to_owned(),
            cache_key: t2_uuid.to_owned(),
        };
        let err = p.chat_native(req, &ctx).await.err().expect("超出新上限的缓存复用必须拒绝");
        assert_eq!(err.kind, UpstreamErrorKind::Overloaded);
        assert!(err.local_capacity, "应标记为 local_capacity 以便 worker 换号");
        assert_eq!(err.delivery, RequestDelivery::NotSubmitted);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn barrier_concurrent_hot_lowering_and_admission_never_exceeds_new_limit() {
        let p = Arc::new(CodexProvider::new(CodexConfig::default()));
        let proxy = "http://127.0.0.1:18081";
        let mut account = Account {
            account_id: "acct-race-ws".to_owned(),
            provider: "codex".to_owned(),
            max_concurrency: 4,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::new(),
        };
        for (k, v) in [
            ("access_token", "tok"),
            ("refresh_token", "rt"),
            ("id_token", "id-tok"),
            ("chatgpt_account_id", "cgpt-acct"),
            ("proxy", proxy),
        ] {
            account.extra.insert(k.to_owned(), Value::String(v.to_owned()));
        }
        let account = Arc::new(account);
        p.sync_accounts(std::slice::from_ref(&account));
        let rev = p.transport_pool.account_revision(&account.account_id);

        // 先放 1 条活跃会话（in_flight=1），初始 max_ws = 3
        let t1_uuid = "11111111-1111-4111-8111-111111111111";
        let t2_uuid = "22222222-2222-4222-8222-222222222222";
        {
            let mut registry = p.registry.lock().unwrap();
            registry.sessions.insert(
                WsSessionKey {
                    account_id: account.account_id.clone(),
                    client_mode: CodexClientMode::Cli,
                    scope_key: "scope-race\0s1".to_owned(),
                    raw_thread_id: t1_uuid.to_owned(),
                    wire_thread_id: t1_uuid.to_owned(),
                },
                ManagedSession {
                    proxy_url: Some(proxy.to_owned()),
                    proxy_revision: rev,
                    last_used: Instant::now(),
                    last_used_seq: 1,
                    in_flight: Arc::new(AtomicUsize::new(1)),
                    manager: Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
                        TransportConfig::default(),
                        p.config.endpoints(),
                    ))),
                },
            );
        }

        // 用 Barrier 严格同步：热更新线程先拿锁并将上限降到 1，在释放锁瞬间准入任务竞争同一把锁，
        // 绝不可能读到过期上限。
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let p_hot = Arc::clone(&p);
        let b_hot = Arc::clone(&barrier);
        let hot_thread = std::thread::spawn(move || {
            let mut guard = p_hot.registry.lock().unwrap();
            b_hot.wait();
            guard.max_ws_per_account = 1;
            guard.max_ws_explicit = true;
            drop(guard);
        });

        let p_req = Arc::clone(&p);
        let acct_req = Arc::clone(&account);
        let b_req = Arc::clone(&barrier);
        let admit_task = tokio::spawn(async move {
            b_req.wait();
            let req = NativeRequest::from_responses_body(
                serde_json::json!({
                    "model": "gpt-6.3-astra",
                    "stream": true,
                    "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
                })
                .to_string(),
                vec![("session-id".to_owned(), t2_uuid.to_owned())],
            )
            .unwrap()
            .with_session_scope("scope-race");
            let ctx = CallCtx {
                account: acct_req,
                session_id: "s2".to_owned(),
                cache_key: t2_uuid.to_owned(),
            };
            p_req.chat_native(req, &ctx).await
        });

        let err = admit_task
            .await
            .unwrap()
            .err()
            .expect("热更新锁内降限额为 1 后，竞争准入必须被拒绝");
        hot_thread.join().unwrap();
        assert_eq!(err.kind, UpstreamErrorKind::Overloaded);
        assert!(err.local_capacity);
        assert_eq!(err.delivery, RequestDelivery::NotSubmitted);
        assert_eq!(p.registry.lock().unwrap().sessions.len(), 1);
    }

    #[tokio::test]
    async fn proxy_revision_eviction_still_counts_active_stream_toward_max_ws_until_drop() {
        let p = CodexProvider::new(CodexConfig::default()).with_max_ws_per_account(1);
        let proxy1 = "http://127.0.0.1:18082";
        let proxy2 = "http://127.0.0.1:18083";
        let mut account = Account {
            account_id: "acct-evict-active".to_owned(),
            provider: "codex".to_owned(),
            max_concurrency: 4,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::new(),
        };
        for (k, v) in [
            ("access_token", "tok"),
            ("refresh_token", "rt"),
            ("id_token", "id-tok"),
            ("chatgpt_account_id", "cgpt-acct"),
            ("proxy", proxy1),
        ] {
            account.extra.insert(k.to_owned(), Value::String(v.to_owned()));
        }
        let acct1 = Arc::new(account.clone());
        p.sync_accounts(std::slice::from_ref(&acct1));
        let rev1 = p.transport_pool.account_revision(&acct1.account_id);

        // 模拟一条正在推流中的活跃 WS 会话持有 SessionInFlightGuard（且同时挂 2 个排队请求，验证按会话数计 1 而非 2）
        let (in_flight_guard, queued_guard) = {
            let mut registry = p.registry.lock().unwrap();
            let session_in_flight = Arc::new(AtomicUsize::new(2));
            registry.sessions.insert(
                WsSessionKey {
                    account_id: acct1.account_id.clone(),
                    client_mode: CodexClientMode::Cli,
                    scope_key: "scope\0s1".to_owned(),
                    raw_thread_id: "11111111-1111-4111-8111-111111111111".to_owned(),
                    wire_thread_id: "11111111-1111-4111-8111-111111111111".to_owned(),
                },
                ManagedSession {
                    proxy_url: Some(proxy1.to_owned()),
                    proxy_revision: rev1,
                    last_used: Instant::now(),
                    last_used_seq: 1,
                    in_flight: Arc::clone(&session_in_flight),
                    manager: Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
                        TransportConfig::default(),
                        p.config.endpoints(),
                    ))),
                },
            );
            (
                SessionInFlightGuard {
                    session_in_flight: Arc::clone(&session_in_flight),
                },
                SessionInFlightGuard { session_in_flight },
            )
        };

        // 代理修订号切换：evict_account_sessions() 移除旧 manager，但旧流仍在推流（guard 未 Drop）
        account
            .extra
            .insert("proxy".to_owned(), Value::String(proxy2.to_owned()));
        let acct2 = Arc::new(account);
        p.sync_accounts(std::slice::from_ref(&acct2));
        assert_eq!(p.registry.lock().unwrap().sessions.len(), 0);
        assert_eq!(
            p.registry.lock().unwrap().evicted_active_count(&acct2.account_id),
            1,
            "已驱逐的在途流必须仍被计入账号活跃上限"
        );

        let make_req = || {
            NativeRequest::from_responses_body(
                serde_json::json!({
                    "model": "gpt-6.3-astra",
                    "stream": true,
                    "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
                })
                .to_string(),
                vec![("session-id".to_owned(), "22222222-2222-4222-8222-222222222222".to_owned())],
            )
            .unwrap()
            .with_session_scope("scope")
        };
        let ctx = CallCtx {
            account: Arc::clone(&acct2),
            session_id: "s2".to_owned(),
            cache_key: "22222222-2222-4222-8222-222222222222".to_owned(),
        };
        let err = p
            .chat_native(make_req(), &ctx)
            .await
            .err()
            .expect("在途旧流未释放前，新请求必须受 max_ws=1 拦截");
        assert_eq!(err.kind, UpstreamErrorKind::Overloaded);
        assert!(err.local_capacity);
        assert_eq!(err.delivery, RequestDelivery::NotSubmitted);

        // 仅释放一个排队请求后，该被驱逐会话仍有 1 条在途流，evicted_active 保持为 1
        drop(queued_guard);
        assert_eq!(
            p.registry.lock().unwrap().evicted_active_count(&acct2.account_id),
            1
        );
        // 旧流全部结束后（guard Drop），evicted_active 归零
        drop(in_flight_guard);
        assert_eq!(
            p.registry.lock().unwrap().evicted_active_count(&acct2.account_id),
            0
        );
    }

    #[tokio::test]
    async fn preflight_local_schema_rejection_emits_zero_companion_or_upstream_requests() {
        use tokio::net::TcpListener;

        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let http_hits = Arc::new(AtomicUsize::new(0));
        let ws_hits = Arc::new(AtomicUsize::new(0));
        let http_hits_srv = Arc::clone(&http_hits);
        let ws_hits_srv = Arc::clone(&ws_hits);

        let http_task = tokio::spawn(async move {
            while http_listener.accept().await.is_ok() {
                http_hits_srv.fetch_add(1, Ordering::SeqCst);
            }
        });
        let ws_task = tokio::spawn(async move {
            while ws_listener.accept().await.is_ok() {
                ws_hits_srv.fetch_add(1, Ordering::SeqCst);
            }
        });

        let provider = CodexProvider::new(CodexConfig {
            chatgpt_base_url: format!("http://{http_addr}/backend-api/"),
            websocket_url: Some(format!("ws://{ws_addr}/backend-api/codex/responses")),
            companion_enabled: true,
            ..CodexConfig::default()
        });
        let mut account = Account {
            account_id: "acct-preflight".to_owned(),
            provider: "codex".to_owned(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::new(),
        };
        for (k, v) in [
            ("access_token", "tok"),
            ("refresh_token", "rt"),
            ("id_token", "id-tok"),
            ("chatgpt_account_id", "cgpt-acct"),
            ("proxy", &format!("http://{http_addr}")),
        ] {
            account.extra.insert(k.to_owned(), Value::String(v.to_owned()));
        }
        let account = Arc::new(account);

        // 构造一个会触发本地 schema guard 拦截的请求（例如非法工具定义 parameters: [42] 或空 function name）
        let req = NativeRequest::from_responses_body(
            serde_json::json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "tools": [{"type": "function", "name": "lookup", "parameters": [42]}],
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
            })
            .to_string(),
            Vec::new(),
        )
        .unwrap();
        let ctx = CallCtx {
            account: Arc::clone(&account),
            session_id: "sess-preflight".to_owned(),
            cache_key: "cache-preflight".to_owned(),
        };

        let err = provider
            .chat_native(req, &ctx)
            .await
            .err()
            .expect("非法工具参数必须被本地 preflight 拦截");
        assert_eq!(err.kind, UpstreamErrorKind::BadRequest);
        assert_eq!(err.delivery, RequestDelivery::NotSubmitted);

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            http_hits.load(Ordering::SeqCst),
            0,
            "本地 schema 拦截前绝不得触发 companion HTTP 请求"
        );
        assert_eq!(
            ws_hits.load(Ordering::SeqCst),
            0,
            "本地 schema 拦截前绝不得发起 WS 建连"
        );

        // 同时验证 preflight_validate_session_request 对未授权 input 条目直接返回 LocalSchema
        let identity = CodexIdentity::generate("preflight-direct");
        let turn_id = "11111111-1111-4111-8111-111111111111";
        let bad_sr = SessionRequest {
            account_id: "acct-preflight".to_owned(),
            thread_id: "22222222-2222-4222-8222-222222222222".to_owned(),
            turn_id: turn_id.to_owned(),
            identity: identity.clone(),
            access_token: "tok".to_owned(),
            client_headers: Vec::new(),
            body: serde_json::json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "input": [{"type": "evil_unknown_item", "role": "user"}],
                "client_metadata": {
                    "turn_id": turn_id,
                    "guardian_credits_requested": "true",
                    "x-codex-turn-metadata": serde_json::json!({"installation_id": identity.installation_id, "turn_id": turn_id, "analytics_enabled": false}).to_string()
                }
            })
            .to_string(),
            wrapped_lite_function_names: Vec::new(),
            rendered_payload: None,
        };
        let preflight_err = preflight_validate_session_request(&bad_sr, false).unwrap_err();
        assert!(matches!(preflight_err, crate::transport::TransportError::LocalSchema(_)));
        let mapped = map_transport_error(preflight_err);
        assert_eq!(mapped.kind, UpstreamErrorKind::BadRequest);
        assert_eq!(mapped.delivery, RequestDelivery::NotSubmitted);

        http_task.abort();
        ws_task.abort();
    }

    #[test]
    fn per_request_rendered_payload_slots_are_isolated() {
        let p = CodexProvider::new(CodexConfig::default());
        let slot_a: RenderedPayload = Arc::new(Mutex::new(Some(r#"{"model":"req-a"}"#.to_owned())));
        let slot_b: RenderedPayload = Arc::new(Mutex::new(Some(r#"{"model":"req-b"}"#.to_owned())));
        {
            let mut payloads = p.rendered_payloads.lock().unwrap();
            payloads.insert(("acct-1".to_owned(), "req-a".to_owned()), (slot_a, Instant::now()));
            payloads.insert(("acct-1".to_owned(), "req-b".to_owned()), (slot_b, Instant::now()));
        }
        // 后到的请求 B 不影响先到的请求 A，两者按 request_id 精确隔离读取
        assert_eq!(
            p.rendered_payload("acct-1", Some("req-a")).as_deref(),
            Some(r#"{"model":"req-a"}"#)
        );
        assert_eq!(
            p.rendered_payload("acct-1", Some("req-b")).as_deref(),
            Some(r#"{"model":"req-b"}"#)
        );
        assert!(p.rendered_payload("acct-1", Some("req-a")).is_none());
    }

    #[tokio::test]
    async fn p1_02_p1_03_inplace_cred_rotation_same_proxy_evicts_ws_and_invalidates_quota() {
        let p = CodexProvider::new(CodexConfig::default());
        let proxy = "http://127.0.0.1:18089";
        let mk = |rt: &str, at: &str| {
            Arc::new(Account {
                account_id: "cx-swap".to_owned(),
                provider: "codex".to_owned(),
                max_concurrency: 2,
                disabled: false,
                created_at: 0,
                extra: BTreeMap::from([
                    ("access_token".to_owned(), Value::String(at.to_owned())),
                    ("refresh_token".to_owned(), Value::String(rt.to_owned())),
                    ("id_token".to_owned(), Value::String("id-tok".to_owned())),
                    ("chatgpt_account_id".to_owned(), Value::String("ws-1".to_owned())),
                    ("proxy".to_owned(), Value::String(proxy.to_owned())),
                ]),
            })
        };
        let acct_a = mk("rt-A", "at-A");
        p.sync_accounts(std::slice::from_ref(&acct_a));
        let rev_a = p.transport_pool.account_revision("cx-swap");
        // 挂载 A 的 WS 会话与配额快照
        {
            let mut reg = p.registry.lock().unwrap();
            reg.sessions.insert(
                WsSessionKey {
                    account_id: "cx-swap".to_owned(),
                    client_mode: CodexClientMode::Cli,
                    scope_key: "scope\0s1".to_owned(),
                    raw_thread_id: "11111111-1111-4111-8111-111111111111".to_owned(),
                    wire_thread_id: "11111111-1111-4111-8111-111111111111".to_owned(),
                },
                ManagedSession {
                    proxy_url: Some(proxy.to_owned()),
                    proxy_revision: rev_a,
                    last_used: Instant::now(),
                    last_used_seq: 1,
                    in_flight: Arc::new(AtomicUsize::new(0)),
                    manager: Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
                        TransportConfig::default(),
                        p.config.endpoints(),
                    ))),
                },
            );
        }
        let gen_a = p.quota_gen("cx-swap");
        let mut qa = AccountQuota::from_windows(Vec::new(), None);
        qa.plan_tier = Some("PRO_A".to_owned());
        qa.reset_credits = Some(3);
        assert!(store_quota_if_current(
            &p.quotas,
            &p.quota_gens,
            "cx-swap",
            gen_a,
            CachedQuota {
                quota: qa,
                fetched_at: Instant::now(),
                observed_at: SystemTime::now(),
                rt_fp: codex_rt_fp(&acct_a),
            },
        ));
        assert!(p.passive_account_quota(&acct_a).await.is_some());

        // 同代理、同 workspace，但管理员原地换成 RT-B
        let acct_b = mk("rt-B", "at-B");
        // 即便尚未 sync_accounts，被动读取按 RT 指纹也不得返回 A 的旧配额
        assert!(
            p.passive_account_quota(&acct_b).await.is_none(),
            "新 RT B 在同步前也不得读到旧 RT A 的缓存配额"
        );
        p.sync_accounts(std::slice::from_ref(&acct_b));
        let rev_b = p.transport_pool.account_revision("cx-swap");
        assert!(rev_b > rev_a, "原地换绑凭据且代理不变也必须推进 revision");
        assert!(
            p.registry.lock().unwrap().sessions.is_empty(),
            "原地换绑凭据必须驱逐旧认证 WS 会话"
        );
        assert!(p.cached_quota("cx-swap").is_none(), "原地换绑必须作废旧配额缓存");
        assert_ne!(p.quota_gen("cx-swap"), gen_a, "原地换绑必须递增 quota_gen");
    }

    #[test]
    fn sync_accounts_and_policy_change_evict_conflicting_ws_sessions_and_active_modes() {
        let p = CodexProvider::new(CodexConfig::default());
        let proxy = "http://127.0.0.1:18082";
        let mk = |mode: Option<&str>| {
            let mut extra = BTreeMap::from([
                ("refresh_token".to_owned(), Value::String("rt-mode".to_owned())),
                ("access_token".to_owned(), Value::String("at-mode".to_owned())),
                ("id_token".to_owned(), Value::String("id-mode".to_owned())),
                ("chatgpt_account_id".to_owned(), Value::String("ws-mode".to_owned())),
                ("codex_os_type".to_owned(), Value::String("Windows".to_owned())),
                ("proxy".to_owned(), Value::String(proxy.to_owned())),
            ]);
            if let Some(m) = mode {
                extra.insert("codex_client_mode".to_owned(), Value::String(m.to_owned()));
            }
            Arc::new(Account {
                account_id: "cx-mode".to_owned(),
                provider: "codex".to_owned(),
                max_concurrency: 1,
                disabled: false,
                created_at: 0,
                extra,
            })
        };

        let acct_cli = mk(Some("cli"));
        p.sync_accounts(std::slice::from_ref(&acct_cli));
        let rev = p.transport_pool.account_revision("cx-mode");
        {
            let mut reg = p.registry.lock().unwrap();
            reg.sessions.insert(
                WsSessionKey {
                    account_id: "cx-mode".to_owned(),
                    client_mode: CodexClientMode::Cli,
                    scope_key: "scope\0s1".to_owned(),
                    raw_thread_id: "22222222-2222-4222-8222-222222222222".to_owned(),
                    wire_thread_id: "22222222-2222-4222-8222-222222222222".to_owned(),
                },
                ManagedSession {
                    proxy_url: Some(proxy.to_owned()),
                    proxy_revision: rev,
                    last_used: Instant::now(),
                    last_used_seq: 1,
                    in_flight: Arc::new(AtomicUsize::new(0)),
                    manager: Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
                        TransportConfig::default(),
                        p.config.endpoints(),
                    ))),
                },
            );
            p.account_active_modes
                .lock()
                .unwrap()
                .insert("cx-mode".to_owned(), CodexClientMode::Cli);
        }

        // 1) 单号覆写 extra.codex_client_mode 从 cli -> desktop，sync_accounts 必须驱逐旧 CLI WS 会话与缓存模式
        let acct_desk = mk(Some("desktop"));
        p.sync_accounts(std::slice::from_ref(&acct_desk));
        {
            let reg = p.registry.lock().unwrap();
            assert!(reg.sessions.is_empty(), "改单号 codex_client_mode 必须驱逐旧 WS 会话");
            assert!(
                !p.account_active_modes
                    .lock()
                    .unwrap()
                    .contains_key("cx-mode"),
                "改单号 codex_client_mode 必须清除旧 account_active_modes 锁存"
            );
        }

        // 2) 先切到 Dynamic 模拟运行态存在 Desktop WS 会话，再热切回 SingleCli 时必须驱逐冲突的空闲 Desktop WS 会话并清空 active_modes
        p.set_client_mode_policy(gw_core::config::CodexClientModePolicy::Dynamic);
        {
            let mut reg = p.registry.lock().unwrap();
            reg.sessions.insert(
                WsSessionKey {
                    account_id: "cx-mode".to_owned(),
                    client_mode: CodexClientMode::Desktop,
                    scope_key: "scope\0s2".to_owned(),
                    raw_thread_id: "33333333-3333-4333-8333-333333333333".to_owned(),
                    wire_thread_id: "33333333-3333-4333-8333-333333333333".to_owned(),
                },
                ManagedSession {
                    proxy_url: Some(proxy.to_owned()),
                    proxy_revision: rev,
                    last_used: Instant::now(),
                    last_used_seq: 2,
                    in_flight: Arc::new(AtomicUsize::new(0)),
                    manager: Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
                        TransportConfig::default(),
                        p.config.endpoints(),
                    ))),
                },
            );
            p.account_active_modes
                .lock()
                .unwrap()
                .insert("cx-mode".to_owned(), CodexClientMode::Desktop);
        }
        p.set_client_mode_policy(gw_core::config::CodexClientModePolicy::SingleCli);
        {
            let reg = p.registry.lock().unwrap();
            assert!(
                reg.sessions.is_empty(),
                "全局热切 SingleCli 必须驱逐冲突的空闲 Desktop WS 会话"
            );
            assert!(p.account_active_modes.lock().unwrap().is_empty());
        }

        // 3) Round 2 P1-5: 即使 Desktop WS 正有在途请求（in_flight == 1），热切 SingleCli 也必须将其移出 sessions 并记入 evicted_sessions
        p.set_client_mode_policy(gw_core::config::CodexClientModePolicy::Dynamic);
        {
            let mut reg = p.registry.lock().unwrap();
            reg.sessions.insert(
                WsSessionKey {
                    account_id: "cx-mode".to_owned(),
                    client_mode: CodexClientMode::Desktop,
                    scope_key: "scope\0s3".to_owned(),
                    raw_thread_id: "44444444-4444-4444-8444-444444444444".to_owned(),
                    wire_thread_id: "44444444-4444-4444-8444-444444444444".to_owned(),
                },
                ManagedSession {
                    proxy_url: Some(proxy.to_owned()),
                    proxy_revision: rev,
                    last_used: Instant::now(),
                    last_used_seq: 3,
                    in_flight: Arc::new(AtomicUsize::new(1)),
                    manager: Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
                        TransportConfig::default(),
                        p.config.endpoints(),
                    ))),
                },
            );
        }
        p.set_client_mode_policy(gw_core::config::CodexClientModePolicy::SingleCli);
        {
            let reg = p.registry.lock().unwrap();
            assert!(
                reg.sessions.is_empty(),
                "在途冲突模式 WS 必须移出连接池，避免结束后与新模式 WS 同号并存"
            );
            assert_eq!(reg.evicted_active_count("cx-mode"), 1);
        }

        // 4) Round 2 P1-5 (identity): record_extra_update_for_account 携带完整 account.extra，同周期内二次更新 B15 地理时区不被丢弃
        let mut acct_geo = (*acct_cli).clone();
        acct_geo.extra.insert(
            "egress_geo".to_owned(),
            serde_json::json!({"iana_timezone": "Asia/Tokyo"}),
        );
        p.record_extra_update_for_account(
            &acct_geo,
            BTreeMap::from([("codex_timezone".to_owned(), Value::String("America/New_York".to_owned()))]),
        );
        p.record_extra_update_for_account(
            &acct_geo,
            BTreeMap::from([("codex_timezone".to_owned(), Value::String("Asia/Tokyo".to_owned()))]),
        );
        let polled = p.poll_token_updates();
        let tz = polled
            .iter()
            .find(|(id, _)| id == "cx-mode")
            .and_then(|(_, d)| d.get("codex_timezone"))
            .and_then(Value::as_str);
        assert_eq!(tz, Some("Asia/Tokyo"), "同周期内 B15 地理时区更新不得被稀疏 entry 拦截丢弃");
    }

    #[tokio::test]
    async fn round3_slice2_per_account_guard_clear_quota_block_unauth_gate_and_semver() {
        let p = CodexProvider::new(CodexConfig::default());
        let mut acct = Account {
            account_id: "cx-r3-s2".to_owned(),
            provider: "codex".to_owned(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::from([
                ("proxy".to_owned(), Value::String("http://127.0.0.1:18080".to_owned())),
                ("refresh_token".to_owned(), Value::String("rt-a".to_owned())),
                ("chatgpt_account_id".to_owned(), Value::String("ws-a".to_owned())),
            ]),
        };
        p.sync_accounts(&[Arc::new(acct.clone())]);

        // 1) P1-4: account_quota 本地缺少 access_token（status_code=None）不得写入 recent_unauthorized
        let missing_err = p.account_quota(&acct).await.unwrap_err();
        assert_eq!(missing_err.kind, UpstreamErrorKind::TokenInvalid);
        assert!(
            !p.recent_unauthorized.lock().unwrap().contains_key("cx-r3-s2"),
            "本地缺少 access_token 不得污染 recent_unauthorized"
        );

        // 2) P1-3 & P1-2: 单号协议守卫隔离后，account_quota 与 consume_reset_credit 均须在入口直接 GuardBlocked，
        //    即使已有新鲜缓存也不得返回；调用 clear_account_protocol_guard 后单号解除隔离
        acct.extra.insert("access_token".to_owned(), Value::String("at-a".to_owned()));
        let gen = p.quota_gen("cx-r3-s2");
        assert!(store_quota_if_current(
            &p.quotas,
            &p.quota_gens,
            "cx-r3-s2",
            gen,
            CachedQuota {
                quota: AccountQuota {
                    percent_used: 10.0,
                    ..AccountQuota::default()
                },
                fetched_at: Instant::now(),
                observed_at: SystemTime::now(),
                rt_fp: codex_rt_fp(&acct),
            },
        ));
        p.guard.block_account("cx-r3-s2", "account_deactivated", "is_deactivated");
        let q_err = p.account_quota(&acct).await.unwrap_err();
        assert_eq!(
            q_err.kind,
            UpstreamErrorKind::GuardBlocked,
            "P1-3: 被隔离账号调用 account_quota 不得返回缓存配额"
        );
        let rc_err = p.consume_reset_credit(&acct, "redeem-1").await.unwrap_err();
        assert_eq!(
            rc_err.kind,
            UpstreamErrorKind::GuardBlocked,
            "P1-3: 被隔离账号调用 consume_reset_credit 必须在失效缓存前拦截"
        );
        p.clear_account_protocol_guard("cx-r3-s2");
        assert!(
            p.guard.check_account_before_send("cx-r3-s2").is_ok(),
            "P1-2: clear_account_protocol_guard 必须解除单号协议守卫隔离"
        );

        // 3) P1-1: sync_accounts 凭据换绑时同步清空旧账号待写 updates 与 recent_unauthorized
        p.record_extra_update(
            "cx-r3-s2",
            BTreeMap::from([("codex_timezone".to_owned(), Value::String("UTC".to_owned()))]),
        );
        p.record_recent_unauthorized("cx-r3-s2");
        let mut acct_rebound = acct.clone();
        acct_rebound.extra.insert("refresh_token".to_owned(), Value::String("rt-b".to_owned()));
        p.sync_accounts(&[Arc::new(acct_rebound)]);
        assert!(
            p.poll_token_updates().is_empty(),
            "凭据换绑后旧待写 updates 必须清空"
        );
        assert!(
            !p.recent_unauthorized.lock().unwrap().contains_key("cx-r3-s2"),
            "凭据换绑后旧 recent_unauthorized 必须清空"
        );

        // 4) P2-4: semver_gt 兼容 v 前缀与 2 段版本
        assert!(semver_gt("v0.179.0", "0.178.0"));
        assert!(semver_gt("0.179", "0.178.9"));
        assert!(!semver_gt("0.178", "v0.178.0"));
    }

    #[tokio::test]
    async fn round4_slice2_stale_quota_does_not_pollute_updates_or_recent_unauthorized() {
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

        // Case A: 200 wham/usage 在途期间账号换绑 -> 旧 plan_type 不得写入 updates
        let srv_ok = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_ok = srv_ok.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = srv_ok.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
                let body = r#"{"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":12,"limit_window_seconds":18000,"reset_at":1900000000}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let proxy_addr = spawn_local_proxy().await;
        let provider = Arc::new(CodexProvider::new(CodexConfig {
            chatgpt_base_url: format!("http://{addr_ok}/backend-api/"),
            companion_enabled: false,
            ..CodexConfig::default()
        }));
        let mk_acct = |rt: &str, ws: &str| {
            let mut a = Account {
                account_id: "cx-r4-quota".to_owned(),
                provider: "codex".to_owned(),
                max_concurrency: 1,
                disabled: false,
                created_at: 0,
                extra: Default::default(),
            };
            a.extra
                .insert("proxy".to_owned(), Value::String(format!("http://{proxy_addr}")));
            a.extra
                .insert("access_token".to_owned(), Value::String("at-1".to_owned()));
            a.extra
                .insert("refresh_token".to_owned(), Value::String(rt.to_owned()));
            a.extra
                .insert("chatgpt_account_id".to_owned(), Value::String(ws.to_owned()));
            a
        };
        let old_acct = mk_acct("rt-old", "ws-old");
        let new_acct = mk_acct("rt-new", "ws-new");
        provider.sync_accounts(&[Arc::new(old_acct.clone())]);

        let p_bg = Arc::clone(&provider);
        let old_bg = old_acct.clone();
        let handle = tokio::spawn(async move { p_bg.account_quota(&old_bg).await });
        tokio::time::sleep(Duration::from_millis(40)).await;
        provider.sync_accounts(&[Arc::new(new_acct.clone())]);
        let _ = handle.await.unwrap().unwrap();
        assert!(
            provider.poll_token_updates().is_empty(),
            "P1-3: 旧代际 wham/usage 延迟返回不得把 plus 写入换绑后的 updates"
        );

        // Case B: 401 wham/usage 在途期间账号换绑 -> 旧 401 不得污染新账号 recent_unauthorized
        let srv_401 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_401 = srv_401.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = srv_401.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                tokio::time::sleep(Duration::from_millis(150)).await;
                let body = r#"{"error":{"code":"token_expired"}}"#;
                let resp = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let provider_401 = Arc::new(CodexProvider::new(CodexConfig {
            chatgpt_base_url: format!("http://{addr_401}/backend-api/"),
            companion_enabled: false,
            ..CodexConfig::default()
        }));
        provider_401.sync_accounts(&[Arc::new(old_acct.clone())]);
        let p_bg2 = Arc::clone(&provider_401);
        let old_bg2 = old_acct.clone();
        let handle2 = tokio::spawn(async move { p_bg2.account_quota(&old_bg2).await });
        tokio::time::sleep(Duration::from_millis(40)).await;
        provider_401.sync_accounts(&[Arc::new(new_acct)]);
        assert!(handle2.await.unwrap().is_err());
        assert!(
            !provider_401
                .recent_unauthorized
                .lock()
                .unwrap()
                .contains_key("cx-r4-quota"),
            "P1-3: 旧代际 401 不得写入换绑后新账号的 recent_unauthorized"
        );
    }

    #[test]
    fn round5_slice2_proxy_only_sync_resets_companion_check_and_fences_recent_unauthorized() {
        let provider = CodexProvider::new(CodexConfig::default());
        let mk = |proxy: &str| {
            let mut extra = BTreeMap::new();
            extra.insert("access_token".to_owned(), Value::String("at-1".to_owned()));
            extra.insert("refresh_token".to_owned(), Value::String("rt-1".to_owned()));
            extra.insert("chatgpt_account_id".to_owned(), Value::String("ws-1".to_owned()));
            extra.insert("proxy".to_owned(), Value::String(proxy.to_owned()));
            Account {
                account_id: "cx-r5-proxy".to_owned(),
                provider: "codex".to_owned(),
                max_concurrency: 1,
                disabled: false,
                created_at: 0,
                extra,
            }
        };

        let a1 = mk("http://127.0.0.1:18081");
        provider.sync_accounts(&[Arc::new(a1.clone())]);
        let ep1 = provider.companion_state.account_epoch("cx-r5-proxy");
        provider
            .companion_state
            .record_account_plan_type_if_epoch(&a1, "team".to_owned(), Some(ep1));

        // 仅切换代理（凭据不变）：推进 companion check epoch 以清除旧代理状态，同时保留 plan_type
        let a2 = mk("http://127.0.0.1:18082");
        provider.sync_accounts(&[Arc::new(a2)]);
        assert!(
            provider.companion_state.account_epoch("cx-r5-proxy") > ep1,
            "P1-1: 仅切换代理必须重置 companion_state 检查代际"
        );
        assert_eq!(
            provider
                .companion_state
                .plan_type_for("cx-r5-proxy", codex_rt_fp(&a1))
                .as_deref(),
            Some("team"),
            "仅切换代理应保留未变更凭据的 plan_type"
        );

        // P2-2: quota_gen 推进后旧代际 401 不得写入 recent_unauthorized
        let old_gen = provider.quota_gen("cx-r5-proxy");
        provider.invalidate_quota("cx-r5-proxy");
        provider.record_recent_unauthorized_if_current("cx-r5-proxy", old_gen);
        assert!(
            !provider
                .recent_unauthorized
                .lock()
                .unwrap()
                .contains_key("cx-r5-proxy"),
            "P2-2: 旧代际 401 不得写入 recent_unauthorized"
        );
        let cur_gen = provider.quota_gen("cx-r5-proxy");
        provider.record_recent_unauthorized_if_current("cx-r5-proxy", cur_gen);
        assert!(provider
            .recent_unauthorized
            .lock()
            .unwrap()
            .contains_key("cx-r5-proxy"));
    }
}
