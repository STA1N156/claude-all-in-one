//! admin 上游账号管理端点(切片④)。
//!
//! - `GET    /accounts`          配置态列表(extra 中含 token 的字段已脱敏)
//! - `GET    /accounts/runtime`  运行态聚合:逐 worker 拉 /health 的调度器快照
//! - `POST   /accounts`          新增(凭据 JSON 进 extra;重复 409)
//! - `POST   /accounts/{id}/export` 按需导出单个 Kiro 账号的 JSON 或 API Key
//! - `PATCH  /accounts/{id}`     部分更新 group/并发/禁用/extra(404 = 不存在)
//! - `DELETE /accounts/{id}`     删除(usage 历史归属保留)
//!
//! 改动经 worker 的 30s 周期 sync 生效,无需重启。DB 是账号事实源;
//! 运行态(冷却/封禁/在途并发)只存在于 worker 内存,经 /health 暴露。

use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use gw_core::config::SystemSettings;
use gw_core::store::{AccountPatch, AccountRow};
use gw_store::{
    AccountExtraEdit, CodexReauthOutcome, CreateAccountOutcome, EgressAdminUpdateOptions,
    ExpectedAccountEgressState, GooglePlanBindOutcome, UpdateAccountOutcome,
};
use serde::Deserialize;

use super::google_plan::{
    effective_google_plan_proxy, extra_agy_channel_disabled, extra_google_plan_rev,
    extra_has_google_plan_binding, has_embedded_gp_extra_keys, parse_google_plan_import,
    poke_workers_reset_google_plan, probe_worker_info, require_agy_group_google_plan_embedded,
    reset_google_plan_account, validate_agy_embedded_gp_fields, validate_gp_dpop_key,
    validate_standalone_google_plan_extra, GP_BINDING_CHANGED_CONFLICT_MSG,
};
use super::{ct_eq, internal_error, redact_proxy_url, validate_proxy_url, AdminState};

/// 从设置 overlay 读 `egress_pool`(trim、去空、按原顺序去重);解析失败/未配置 → 空 Vec。
pub(crate) fn read_egress_pool(store: &gw_store::SqliteStore) -> Vec<String> {
    let overlay: SystemSettings = match store.get_settings() {
        Ok(Some(j)) => serde_json::from_str(&j).unwrap_or_default(),
        _ => SystemSettings::default(),
    };
    let mut seen = std::collections::HashSet::new();
    overlay
        .egress_pool
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .filter(|s| seen.insert(s.clone()))
        .collect()
}

/// 取账号 extra JSON 里非空的 `proxy`;无/空 → None。
pub(crate) fn account_proxy(extra_json: &str) -> Option<String> {
    let extra: serde_json::Map<String, serde_json::Value> = serde_json::from_str(extra_json).ok()?;
    extra
        .get("proxy")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// 取账号 extra JSON 里非空的 `google_plan_proxy`;无/空 → None。
pub(crate) fn account_google_plan_proxy(extra_json: &str) -> Option<String> {
    let extra: serde_json::Map<String, serde_json::Value> = serde_json::from_str(extra_json).ok()?;
    extra
        .get("google_plan_proxy")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// 账号是否已绑定任一出口代理（`extra.proxy` 或 `extra.google_plan_proxy`）。
fn account_any_proxy(extra_json: &str) -> Option<String> {
    account_proxy(extra_json).or_else(|| account_google_plan_proxy(extra_json))
}

/// 从 `yaml_config` 启动基线叠加 DB 设置 overlay 读取有效的 `codex_default_max_concurrency`（缺省 1），
/// 保证创建/导入 Codex 账号省略并发时尊重 `system.yaml` 与热配置，而非从 `SystemConfig::default()` 起算。
pub(crate) fn effective_codex_default_max_concurrency(st: &AdminState) -> i64 {
    let mut sys = (*st.yaml_config).clone();
    if let Ok(Some(j)) = st.store.get_settings() {
        if let Ok(overlay) = serde_json::from_str::<SystemSettings>(&j) {
            overlay.apply_to(&mut sys);
        }
    }
    sys.scheduler.codex_default_max_concurrency.max(1) as i64
}

/// 代理 URL 归一化为 `host:port`（委托 `gw_store::normalize_codex_proxy_key`，与库层唯一索引完全同口径）。
pub(crate) fn proxy_host_port_key(raw: &str) -> Option<String> {
    gw_store::normalize_codex_proxy_key(raw)
}

const KIRO_PROXY_IN_USE: &str = "该代理已绑定到其他 Kiro 账号，请选择未绑定的代理";
const KIRO_PROXY_POOL_EXHAUSTED: &str = "代理池没有未绑定的 Kiro 代理，请先补充代理";

fn account_write_error(error: anyhow::Error) -> axum::response::Response {
    if gw_store::is_kiro_proxy_conflict(&error) {
        api_error(StatusCode::CONFLICT, KIRO_PROXY_IN_USE)
    } else {
        internal_error(error)
    }
}

/// Codex 账号代理校验：除基础合法性外，要求 `http://` 或 `https://`（对齐 `gw-codex` 传输层）。
fn validate_codex_proxy_url(raw: &str) -> Result<String, &'static str> {
    let valid = validate_proxy_url(raw)?;
    let lower = valid.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err("Codex 账号代理仅支持 http:// 或 https://");
    }
    Ok(valid)
}

/// 校验并归一化 Codex 账号单号模式覆写 `extra.codex_client_mode`：
/// 接受 `cli` / `codex-tui` / `single_cli`、`desktop` / `codex_desktop` / `codex desktop`、
/// `dynamic` / `auto`，空串或 `null` 表示清除覆写（回落全局策略）；非法拼写立即 400 拒绝，避免静默失效。
fn validate_and_normalize_codex_client_mode(
    extra: &mut serde_json::Map<String, serde_json::Value>,
    remove_when_cleared: bool,
) -> Result<(), String> {
    let Some(val) = extra.get("codex_client_mode").cloned() else {
        return Ok(());
    };
    if val.is_null() {
        if remove_when_cleared {
            extra.remove("codex_client_mode");
        }
        return Ok(());
    }
    let Some(raw) = val.as_str() else {
        return Err("Codex 账号 extra.codex_client_mode 必须为字符串或 null".to_string());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        if remove_when_cleared {
            extra.remove("codex_client_mode");
        } else {
            extra.insert("codex_client_mode".into(), serde_json::Value::Null);
        }
        return Ok(());
    }
    let normalized = match trimmed.to_ascii_lowercase().as_str() {
        "cli" | "codex-tui" | "single_cli" => "cli",
        "desktop" | "codex_desktop" | "codex desktop" => "desktop",
        "dynamic" | "auto" => "dynamic",
        _ => {
            return Err(format!(
                "Codex 账号 extra.codex_client_mode 取值无效: {trimmed:?}（仅支持 cli / desktop / dynamic 或空值清除）"
            ));
        }
    };
    extra.insert("codex_client_mode".into(), serde_json::json!(normalized));
    Ok(())
}

/// 收集所有**启用中** Codex 账号占用的归一化代理 `host:port` → `account_id`。
fn enabled_codex_proxy_owners(
    rows: &[gw_core::store::AccountRow],
    exclude_account_id: Option<&str>,
) -> std::collections::HashMap<String, String> {
    let mut owners = std::collections::HashMap::new();
    for row in rows {
        if row.disabled || row.provider != "codex" {
            continue;
        }
        if exclude_account_id == Some(row.account_id.as_str()) {
            continue;
        }
        if let Some(key) = account_proxy(&row.extra).and_then(|p| proxy_host_port_key(&p)) {
            owners.entry(key).or_insert_with(|| row.account_id.clone());
        }
    }
    owners
}

/// 校验目标代理 `host:port` 是否已被另一启用中的 Codex 账号占用（防止两只 Codex 共 IP 连坐）。
fn check_codex_proxy_unique(
    store: &gw_store::SqliteStore,
    candidate_proxy: &str,
    exclude_account_id: Option<&str>,
) -> Result<(), String> {
    let Some(key) = proxy_host_port_key(candidate_proxy) else {
        return Err("Codex 账号代理缺少合法的 host:port".to_string());
    };
    let rows = store
        .list_accounts()
        .map_err(|e| format!("读取账号列表校验代理唯一性失败: {e}"))?;
    let owners = enabled_codex_proxy_owners(&rows, exclude_account_id);
    if let Some(owner) = owners.get(&key) {
        return Err(format!(
            "出口代理 {key} 已被启用中的 Codex 账号 `{owner}` 占用，禁止多个启用中的 Codex 账号共享同一出口"
        ));
    }
    Ok(())
}

/// 出口池随机分配器。每轮先打乱整个池,再依次发出;一轮用完后重新打乱。
/// 单个号因此等价于均匀随机抽一个,同批号在一轮内不会重复出口。
/// 不读存量账号的负载/启用状态(12-18 起不再做最少使用均衡,避免统计口径出错把新号挤到同一出口)。
pub(crate) struct EgressAssigner {
    pool: Vec<String>,
    cursor: usize,
    rng: rand::rngs::StdRng,
    assigned_by_url: Vec<(String, u32)>,
    /// 已被启用中 Codex 账号占用的代理 `host:port` 集合(Codex 选 `auto` 时禁止复用)。
    codex_occupied: std::collections::HashSet<String>,
    kiro_occupied: std::collections::HashSet<String>,
}

impl EgressAssigner {
    fn from_pool(pool: Vec<String>) -> Option<Self> {
        use rand::SeedableRng;
        Self::from_rng(pool, rand::rngs::StdRng::from_os_rng())
    }

    #[cfg(test)]
    fn from_pool_with_seed(pool: Vec<String>, seed: u64) -> Option<Self> {
        use rand::SeedableRng;
        Self::from_rng(pool, rand::rngs::StdRng::seed_from_u64(seed))
    }

    fn from_rng(pool: Vec<String>, rng: rand::rngs::StdRng) -> Option<Self> {
        use rand::seq::SliceRandom;
        if pool.is_empty() {
            return None;
        }
        let assigned_by_url = pool.iter().map(|url| (url.clone(), 0)).collect();
        let mut assigner = Self {
            pool,
            cursor: 0,
            rng,
            assigned_by_url,
            codex_occupied: std::collections::HashSet::new(),
            kiro_occupied: std::collections::HashSet::new(),
        };
        assigner.pool.shuffle(&mut assigner.rng);
        Some(assigner)
    }

    /// 带上已被启用中 Codex 账号占用的出口(只影响 [`Self::next_for_codex`])。
    fn with_codex_occupied(mut self, occupied: std::collections::HashSet<String>) -> Self {
        self.codex_occupied = occupied;
        self
    }

    fn next(&mut self) -> Option<String> {
        use rand::seq::SliceRandom;
        if self.cursor == self.pool.len() {
            self.pool.shuffle(&mut self.rng);
            self.cursor = 0;
        }
        let url = self.pool.get(self.cursor)?.clone();
        self.cursor += 1;
        self.note_assigned(&url);
        Some(url)
    }

    fn note_assigned(&mut self, url: &str) {
        if let Some((_, count)) = self.assigned_by_url.iter_mut().find(|(u, _)| u == url) {
            *count += 1;
        }
    }

    /// 在满足条件的池出口里随机挑一个并计数;没有满足条件的出口 → None。
    fn next_matching(&mut self, accept: impl Fn(&str) -> bool) -> Option<String> {
        use rand::seq::IndexedRandom;
        let url = self
            .pool
            .iter()
            .filter(|u| accept(u.as_str()))
            .collect::<Vec<_>>()
            .choose(&mut self.rng)
            .map(|u| (*u).clone())?;
        self.note_assigned(&url);
        Some(url)
    }

    /// Codex 专用自动分配:只在**未被其他启用中 Codex 账号占用**的 HTTP(S) 池出口里随机挑一个;
    /// 全部池出口均被 Codex 占用时返回 Err,绝不把两只 Codex 挤到同一出口。
    fn next_for_codex(&mut self) -> Result<String, String> {
        let occupied = std::mem::take(&mut self.codex_occupied);
        let picked = self.next_matching(|u| {
            validate_codex_proxy_url(u).is_ok()
                && proxy_host_port_key(u).is_some_and(|k| !occupied.contains(&k))
        });
        self.codex_occupied = occupied;
        let url = picked.ok_or_else(|| {
            "egress_pool 中已无未被其他启用中 Codex 账号占用的 HTTP(S) 出口，请补充独立出口或停用旧号"
                .to_string()
        })?;
        if let Some(key) = proxy_host_port_key(&url) {
            self.codex_occupied.insert(key);
        }
        Ok(url)
    }

    fn next_for_kiro(&mut self) -> Result<String, String> {
        let occupied = std::mem::take(&mut self.kiro_occupied);
        let picked = self.next_matching(|url| {
            validate_proxy_url(url).is_ok()
                && proxy_host_port_key(url).is_some_and(|key| !occupied.contains(&key))
        });
        self.kiro_occupied = occupied;
        let url = picked.ok_or_else(|| KIRO_PROXY_POOL_EXHAUSTED.to_owned())?;
        if let Some(key) = proxy_host_port_key(&url) {
            self.kiro_occupied.insert(key);
        }
        Ok(url)
    }

    fn assigned(&self) -> u32 {
        self.assigned_by_url.iter().map(|(_, count)| *count).sum()
    }

    fn distribution_text(&self) -> String {
        self.assigned_by_url
            .iter()
            .map(|(url, count)| format!("{}={count}", redact_proxy_url(url)))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

impl Drop for EgressAssigner {
    fn drop(&mut self) {
        tracing::info!(
            "出口随机分配结束:本次分配 {} 个号;各出口 {}",
            self.assigned(),
            self.distribution_text()
        );
    }
}

fn kiro_occupied_hosts(rows: &[AccountRow]) -> std::collections::HashSet<String> {
    rows.iter()
        .filter(|row| row.provider.eq_ignore_ascii_case("kiro"))
        .filter_map(|row| account_proxy(&row.extra).and_then(|url| proxy_host_port_key(&url)))
        .collect()
}

/// 上号(导入/新建)时选择的出口网关解析。前端下拉回传 `egress`:
/// - `None`/`""`/`"direct"` → 直连(不设 proxy);
/// - `"auto"` → 从 `egress_pool` 随机分配,同一批按轮洗牌(Codex 另避开已被 Codex 占用的出口);
/// - 数字索引 → `egress_pool[i]`(选定网关,本批所有新号都用它);越界则拒绝请求。
pub(crate) enum EgressPicker {
    Direct,
    Fixed(String),
    Auto(EgressAssigner),
}

impl EgressPicker {
    /// Fail-closed 出口解析:`egress:"auto"` 遇到空池、数字索引越界、非法取值都直接返回 `Err`
    /// 拒绝上号,绝不静默退回 `Direct` 暴露服务器本机 IP。
    ///
    /// 2026-08-06 的代价:42 个自动补货的号从服务器主 IP 出去,被 AWS 按出口 IP 关联,
    /// **59.5% 被 TEMPORARILY_SUSPENDED**(同期走代理池的 11 个号一个没封)。
    pub(crate) fn build(store: &gw_store::SqliteStore, sel: Option<&str>) -> Result<Self, String> {
        let pool = read_egress_pool(store);
        match sel.map(str::trim) {
            None | Some("") | Some("direct") => Ok(EgressPicker::Direct),
            Some("auto") => match EgressAssigner::from_pool(pool) {
                Some(a) => {
                    let rows = store.list_accounts().map_err(|e| format!("读取已绑定代理失败: {e}"))?;
                    let codex_occupied = enabled_codex_proxy_owners(&rows, None).into_keys().collect();
                    let mut assigner = a.with_codex_occupied(codex_occupied);
                    assigner.kiro_occupied = kiro_occupied_hosts(&rows);
                    Ok(EgressPicker::Auto(assigner))
                }
                None => {
                    const MSG: &str =
                        "请求 egress=auto 但 egress_pool 为空/不可读,请先在设置里配置 egress_pool";
                    tracing::error!(
                        "出口分配失败:{MSG};本次请求已拒绝,不会把账号静默改成直连(服务器主 IP)"
                    );
                    Err(MSG.to_string())
                }
            },
            Some(s) => {
                let index = s.parse::<usize>().ok();
                if let Some(i) = index.filter(|i| *i < pool.len()) {
                    Ok(EgressPicker::Fixed(pool[i].clone()))
                } else if index.is_some() || s.bytes().all(|b| b.is_ascii_digit()) {
                    const MSG: &str =
                        "egress 数字索引超出 egress_pool 范围,请重新选择有效出口";
                    tracing::error!(
                        egress = s,
                        pool_len = pool.len(),
                        "出口分配失败:{MSG};本次请求已拒绝,不会把账号静默改成直连(服务器主 IP)"
                    );
                    Err(MSG.to_string())
                } else {
                    // 非数字的非法选择(拼错的 "autoo" 等)同样拒绝:任何请求方明确要了出口却拿到直连,
                    // 都是 2026-08-06 那类配置事故,不能静默降级。
                    const MSG: &str =
                        "egress 取值非法:只接受 auto、direct 或 egress_pool 的数字索引";
                    tracing::error!(
                        egress = s,
                        pool_len = pool.len(),
                        "出口分配失败:{MSG};本次请求已拒绝,不会把账号静默改成直连(服务器主 IP)"
                    );
                    Err(MSG.to_string())
                }
            }
        }
    }

    /// 取本账号应写入 `extra.proxy` 的 URL(直连=None;选定=固定;自动=随机)。
    pub(crate) fn next(&mut self) -> Option<String> {
        match self {
            EgressPicker::Direct => None,
            EgressPicker::Fixed(u) => Some(u.clone()),
            EgressPicker::Auto(a) => a.next(),
        }
    }

    /// 自动分配时，Kiro 和 Codex 分别避开各自已绑定的出口。
    pub(crate) fn next_for_provider(&mut self, provider: &str) -> Result<Option<String>, String> {
        match (self, provider) {
            (EgressPicker::Auto(a), "codex") => a.next_for_codex().map(Some),
            (EgressPicker::Auto(a), "kiro") => a.next_for_kiro().map(Some),
            (picker, _) => Ok(picker.next()),
        }
    }

    /// 当用户显式选择了固定出口网关（非直连、非 `auto`）时返回该网关 URL。
    pub(crate) fn fixed_url(&self) -> Option<&str> {
        match self {
            EgressPicker::Fixed(u) => Some(u.as_str()),
            EgressPicker::Direct | EgressPicker::Auto(_) => None,
        }
    }
}

/// 拒绝调用方在 `extra` 中直接伪造或篡改由服务端 `gw-egress` 独占维护的租约元数据键。
fn reject_server_managed_egress_keys(
    map: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), axum::response::Response> {
    for key in gw_core::account::SERVER_MANAGED_EGRESS_EXTRA_KEYS {
        if map.contains_key(*key) {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                &format!("extra.{key} 由外部代理池服务端独占维护，禁止外部请求直接写入"),
            ));
        }
    }
    Ok(())
}

/// 账号是否已绑定外部 `gw-egress` 永久租约（用于保护其不被旧版 `rebalance-egress` 覆盖）。
fn row_has_managed_egress_lease(extra: &str) -> bool {
    super::egress_pool::extract_extra_str(extra, super::egress_pool::EXTRA_EGRESS_LEASE_ID)
        .is_some()
        || super::egress_pool::extract_extra_str(
            extra,
            super::egress_pool::EXTRA_GP_EGRESS_LEASE_ID,
        )
        .is_some()
}

/// 从外部 `gw-egress` 签发永久直连租约，并按 provider 代理协议能力校验（不合法时自动回滚入 outbox）。
async fn acquire_from_pool_selection_err(
    st: &AdminState,
    sel: &super::egress_pool::PoolSelection,
    provider: &str,
    account_id: Option<&str>,
) -> Result<super::egress_pool::AcquiredLease, super::egress_pool::EgressPoolError> {
    let Some(client) = st.egress_pool.as_ref() else {
        return Err(super::egress_pool::EgressPoolError::NotConfigured);
    };
    let preferred_proxy_id = match sel {
        super::egress_pool::PoolSelection::Specific(id) => Some(id.as_str()),
        super::egress_pool::PoolSelection::Auto => None,
    };
    let protocol = super::egress_pool::required_proxy_protocol(provider);
    client
        .acquire_permanent_direct(
            provider,
            account_id,
            preferred_proxy_id,
            protocol,
            Some(&st.store),
        )
        .await
}

pub(super) async fn acquire_from_pool_selection(
    st: &AdminState,
    sel: &super::egress_pool::PoolSelection,
    provider: &str,
    account_id: Option<&str>,
) -> Result<super::egress_pool::AcquiredLease, axum::response::Response> {
    acquire_from_pool_selection_err(st, sel, provider, account_id)
        .await
        .map_err(|e| e.into_api_response())
}

pub(super) async fn release_acquired_opt(
    st: &AdminState,
    acq: Option<&super::egress_pool::AcquiredLease>,
    context: &str,
) {
    if let Some(a) = acq {
        super::egress_pool::release_lease_durable(st, &a.lease_id, context).await;
    }
}

pub(super) async fn release_lease_id_opt(st: &AdminState, lease_id: Option<&str>, context: &str) {
    if let Some(lid) = lease_id.map(str::trim).filter(|s| !s.is_empty()) {
        super::egress_pool::release_lease_durable(st, lid, context).await;
    }
}

pub(super) fn spawn_release_abandoned_leases(st: &AdminState, lease_ids: Vec<String>, context: &'static str) {
    if lease_ids.is_empty() {
        return;
    }
    let st_owned = st.clone();
    tokio::spawn(async move {
        for lid in lease_ids {
            super::egress_pool::release_lease_durable(&st_owned, &lid, context).await;
        }
    });
}

/// 主动清扫进程内存中已过期的 OAuth 待授权、OAuth 预览待确认与 Cursor 登录会话，
/// 返回需要释放的暂持租约 ID。
pub(crate) fn sweep_all_expired_pending_leases() -> Vec<String> {
    let mut abandoned = {
        let mut m = oauth_pending().lock().unwrap_or_else(|e| e.into_inner());
        sweep_expired(&mut m)
    };
    let mut commit_abandoned = {
        let mut m = oauth_pending_commits().lock().unwrap_or_else(|e| e.into_inner());
        sweep_expired_commits(&mut m)
    };
    abandoned.append(&mut commit_abandoned);
    let mut cursor_abandoned = {
        let mut m = cursor_pending().lock().unwrap_or_else(|e| e.into_inner());
        cursor_sweep_with_evicted(&mut m)
    };
    abandoned.append(&mut cursor_abandoned);
    abandoned
}

fn looks_like_kilo_import_object(val: &serde_json::Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    let obj_has_kilo_marker = |m: &serde_json::Map<String, serde_json::Value>| -> bool {
        m.get("provider")
            .and_then(|v| v.as_str())
            .is_some_and(|p| p.eq_ignore_ascii_case("kilo"))
            || m.get("type")
                .and_then(|v| v.as_str())
                .is_some_and(|t| t.eq_ignore_ascii_case("kilo"))
            || m.contains_key("kilo_sub")
            || m.get("refresh_token")
                .and_then(|v| v.as_str())
                .is_some_and(|rt| rt.trim().starts_with("kilo_rt_"))
    };
    if obj_has_kilo_marker(obj) {
        return true;
    }
    if let Some(auth_json) = obj.get("auth_json") {
        if looks_like_kilo_import_object(auth_json) {
            return true;
        }
    }
    if let Some(creds) = obj.get("credentials") {
        if looks_like_kilo_import_object(creds) {
            return true;
        }
    }
    if let Some(accounts) = obj.get("accounts").and_then(|v| v.as_array()) {
        if accounts.iter().any(looks_like_kilo_import_object) {
            return true;
        }
    }
    false
}

fn looks_like_kilo_import_payload(raw: &str) -> bool {
    // 复用下游 gw_kiro::import::parse_import_json（兼容 NBSP / BOM / 末尾多括号），
    // 避免脏输入绕过严格 serde_json::from_str 而落入 Kiro 导入器。
    let Ok(val) = gw_kiro::import::parse_import_json(raw) else {
        return false;
    };
    match &val {
        serde_json::Value::Object(_) => looks_like_kilo_import_object(&val),
        serde_json::Value::Array(arr) => arr.iter().any(looks_like_kilo_import_object),
        _ => false,
    }
}

/// account_id 规则:1–64 个 URL-safe 字符(进路径段)。
pub(super) fn validate_account_id(id: &str) -> Result<(), &'static str> {
    if id.is_empty() || id.len() > 64 {
        return Err("account_id 长度须在 1–64 字符之间");
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
    {
        return Err("account_id 只能含字母、数字及 - _ . ~");
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct CreateAccountBody {
    account_id: String,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    max_concurrency: Option<i64>,
    /// 调度优先级:写入 extra.priority(数值越小越优先,缺省 100);缺省不写(scheduler 视作 100)。
    #[serde(default)]
    priority: Option<i64>,
    /// provider 专属凭据字段(refresh_token 等),原样存为 extra JSON。
    #[serde(default)]
    extra: Option<serde_json::Map<String, serde_json::Value>>,
    /// 上号选择的出口网关:""/缺省/"direct"=直连;"auto"=自动随机分配;数字=egress_pool 索引。
    /// 仅在 extra 未显式带 proxy 时生效。
    #[serde(default)]
    egress: Option<String>,
    /// claude-dario 专用:粘贴 CC .credentials.json 全文。
    /// 后端调 `gw_dario::parse_cc_credentials` 解析后并入 extra(不覆盖显式传的同名字段)。
    #[serde(default)]
    credentials_json: Option<String>,
    /// claude-dario 专用:把号放到哪台子机(`extra.dario_node`)。只能在建号时指定,之后不可改;
    /// 子机号不设出口代理(用子机本机 IP 直连)。
    #[serde(default)]
    node: Option<String>,
    /// kilo 专用:显式确认允许服务器直连(无独立出口代理)上号；缺省 false (fail-closed)。
    #[serde(default)]
    allow_direct: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateAccountBody {
    #[serde(default)]
    group_name: Option<String>,
    #[serde(default)]
    max_concurrency: Option<i64>,
    #[serde(default)]
    disabled: Option<bool>,
    /// 整体替换 extra(凭据轮换);缺省不动。
    ///
    /// ⚠️ 替换语义受**凭据丢失守卫**约束:新 extra 若会丢掉 DB 里现有的
    /// access_token / refresh_token(未传、或传空串),一律 400 —— 2026-09-08
    /// 事故:运维只想补一个 `pool` 字段,PATCH `{"extra":{"pool":"bot"}}` 把
    /// 整份凭据静默抹掉,账号当场判死。只想定点改个别字段请用 `extra_merge`
    /// 或专用定点字段(`proxy_url`/`priority`/`pool`/`driver`/…);确要清空
    /// 凭据须同时传 `allow_credential_drop: true`。
    #[serde(default)]
    extra: Option<serde_json::Map<String, serde_json::Value>>,
    /// extra 合并模式:`true` = 传入的键逐条并入现有 extra(未传的字段原样保留,
    /// `***` 哨兵照旧解析为 DB 原值);缺省/false = 整体替换(见 `extra` 的守卫)。
    #[serde(default)]
    extra_merge: Option<bool>,
    /// 显式确认丢弃凭据:仅替换模式下新 extra 会丢掉已有的
    /// access_token / refresh_token 时才需要传 `true`,否则守卫 400。
    #[serde(default)]
    allow_credential_drop: Option<bool>,
    /// kilo 专用:显式确认允许启用无独立出口代理(直连)的 Kilo 账号;缺省 false (fail-closed)。
    #[serde(default)]
    allow_direct: Option<bool>,
    /// 定点更新出口代理(走 merge_account_extra,**绝不**碰其它凭据字段)。
    /// 字段缺省=不动 proxy;`""`(空串)=清除;非空串=设代理 URL。
    /// (用 `Option<String>` 而非 `Option<Value>`:serde 会把 JSON `null` 折叠成 `None`,
    /// 无法区分"清除"与"不动";故清除约定为传空串。)
    #[serde(default)]
    proxy_url: Option<String>,
    /// 定点更新调度优先级(写 extra.priority,数值越小越优先,缺省 100)。
    /// 缺省=不动;走 merge_account_extra 绝不碰凭据(仿 proxy_url)。
    #[serde(default)]
    priority: Option<i64>,
    /// 定点开关「排队等冷却」(写 `extra.queue_enabled`)。缺省=不动。
    ///
    /// 逐账号而非全局:企业号的上游并发跨租户共享,429 是跟别人抢、等一下就有;
    /// 社交号的 429 常伴随额度见底,等待只会把客户多挂几秒后照样报错。
    /// 见 `worker/scheduler.rs::queue_enabled`。
    #[serde(default)]
    queue_enabled: Option<bool>,
    /// 定点更新模型白名单(写 `extra.model_allowlist`,走 merge_account_extra
    /// 绝不碰凭据,仿 proxy_url)。缺省=不动;`""`(空串/纯分隔符)=清除(写 null,
    /// 读侧把 null 与缺失同义为「不限」);非空=逗号/分号/空白分隔的条目列表,
    /// 写侧校验后规范化成 **JSON 字符串数组**落库(交接规格第 3 条:CSV 只当
    /// UI 输入形态)。非法条目(裸 `*`、通配符不在末尾、非法字符)直接 400 ——
    /// fail-closed,绝不静默收下一个语义存疑的白名单(规格第 4/5 条)。
    #[serde(default)]
    model_allowlist: Option<String>,
    /// 定点切换上游驱动形态(写 `extra.driver`,走 merge_account_extra 绝不碰凭据)。
    ///
    /// **2026-09-03 起 InferenceService 直连是默认**(理由见 `gw-cursor` lib.rs 驱动
    /// 选择处的注释:该面无进程校验、真实服务端缓存、全模型记 auto 池,本地 Ultra
    /// 实测 16 并发零 429)。所以:缺省=不动;`""` = 清除(回**默认**,即 inference);
    /// `"cli"` = 该号退回 CLI 子进程驱动;`"wire"` = 退回线协议;`"inference"` =
    /// 显式写默认值。其余值直接 400 —— fail-closed,不静默收下一个认不出的驱动名
    ///(收下了读侧会当默认处理,与 UI 显示不符)。
    ///
    /// 只对 cursor 家族有意义:别的 provider 读不到这个键,写了也是死字段。
    #[serde(default)]
    driver: Option<String>,
    /// 定点切换池钉(写 `extra.pool`,走 merge_account_extra 绝不碰凭据,仿 `driver`)。
    ///
    /// 一个 cursor 号有两个池能服务第三方模型:sand 身份(sandchat/GrokBotService
    /// 面;旧 InferenceService 面 2026-09-09 已死)烧 Bot 周池;cli 身份
    /// (clidrv/wire)烧月池(auto/api)。**缺省不钉 = 只走月池**(缺省混合
    /// 2026-09-11 取消:死面兜底只剩把 401 回显给客户的纯损耗)。
    /// `""` = 清除(回缺省 = 月池);`"bot"` = 只走 sand 面,绝不跨池月池;
    /// `"api"` = 只走 cli 身份(与缺省同义,显式标记)。其余值 400 ——
    /// fail-closed,与 `driver` 同一纪律(收下一个认不出的池名,读侧会当
    /// 缺省(月池)处理,与 UI 显示不符)。
    #[serde(default)]
    pool: Option<String>,
    /// 定点切换 Kiro 上游端点(写 `extra.kiro_endpoint`,走 merge_account_extra 绝不碰凭据)。
    ///
    /// `""` = 清除(写 null,回默认 = 跟随全局开关,现状是新端点 runtime);`"q"` = 老端点
    /// (q 域名 + RPC 形态,降级 FREE 号靠它跑 opus);`"q-rest"` / `"runtime"` 留给排查。
    /// 取值表与读侧共用 [`gw_kiro::ENDPOINT_CHOICES`];其余值 400。
    /// 只对 kiro 号有意义,别的 provider 读不到这个键。
    #[serde(default)]
    kiro_endpoint: Option<String>,
    /// 定点设置「中档优先」目标负载(写 `extra.preferred_load`,单位 = 同时在跑的请求数)。
    ///
    /// `0` = 关闭(写 null,读侧与缺失同义);`(0, 64]` 内的数 = 开启;负数、超上限一律 400。
    /// 语义见 `worker/scheduler.rs::preferred_load`:只抬新会话,号忙了就退回组内优先级。
    #[serde(default)]
    preferred_load: Option<f64>,
    /// 定点开关「FREE 号也派付费模型」(写 `extra.allow_paid_models`,语义见
    /// [`gw_kiro::ALLOW_PAID_MODELS_KEY`])。缺省=不动。
    ///
    /// 和 `kiro_endpoint` 配套:降级 FREE 号换到老端点后能跑 opus,但调度器的 FREE 档过滤
    /// 默认不给它派 opus,两个开关都打开才会真正接到 opus(2026-11-06 审查发现)。
    #[serde(default)]
    allow_paid_models: Option<bool>,
    /// 从外部 `gw-egress` 手动选定/更换主出口代理节点（传目标 `proxy_id`）；与 `proxy_url` 互斥。
    #[serde(default)]
    egress_proxy_id: Option<String>,
    /// 定点开关 AGY 内置第三方(google-plan)通道(写 `extra.google_plan_enabled`)。缺省=不动。
    #[serde(default)]
    google_plan_enabled: Option<bool>,
    /// 定点设置 AGY 内置第三方通道优先级(`"inherit" | "third_party_first" | "agy_first"`)。缺省=不动。
    #[serde(default)]
    google_plan_priority: Option<String>,
    /// 定点禁用 AGY 自身通道(写 `extra.agy_disabled`,让 AGY 封禁号仅靠 3P 通道继续服务)。缺省=不动。
    #[serde(default)]
    agy_disabled: Option<bool>,
    /// 定点更新 AGY 内置第三方(3P)通道独立代理(写 `extra.google_plan_proxy`,绝不碰凭据与宿主 proxy)。
    /// 缺省=不动;`""`=清除;掩码哨兵(`***` 或含 `:***@`)=保留原值;非空合法 URL=设置。
    #[serde(default)]
    google_plan_proxy_url: Option<String>,
    /// 解绑 AGY 账号上的内置第三方通道:为 `true` 时原子移除全部 `google_plan_*` 字段并清理 worker 3P 运行态。
    #[serde(default)]
    unbind_google_plan: Option<bool>,
    /// 从外部 `gw-egress` 手动选定/更换 AGY 内置 3P 独立出口代理节点（传目标 `proxy_id`）；与 `google_plan_proxy_url` 互斥。
    #[serde(default)]
    google_plan_egress_proxy_id: Option<String>,
}

/// 中档优先目标负载的写侧上限。真实号的并发不过个位数,目标负载再大就等于永远不忙,
/// 号会把所有新会话吸走 —— 那是高优先级的效果,应该用组内优先级去设。
const PREFERRED_LOAD_MAX: f64 = 64.0;

/// `kiro_endpoint` 的写侧校验:空 → null(回默认);认得的取值 → 小写规范形;其余拒绝。
/// 读侧大小写不敏感,所以这里收下大写再规范成小写,库里只存规范形。
fn normalize_kiro_endpoint(raw: &str) -> Result<serde_json::Value, String> {
    let v = raw.trim().to_ascii_lowercase();
    if v.is_empty() {
        return Ok(serde_json::Value::Null);
    }
    if gw_kiro::ENDPOINT_CHOICES.contains(&v.as_str()) {
        return Ok(serde_json::json!(v));
    }
    Err(format!(
        "未知 Kiro 端点 {raw:?};只接受 {} 或 \"\"(清除,回默认;普通号一律按 responses 处理)",
        gw_kiro::ENDPOINT_CHOICES.map(|c| format!("{c:?}")).join("、")
    ))
}

fn validate_kiro_cli39_extra(
    account_id: &str,
    provider: &str,
    extra: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), String> {
    if provider != "kiro" {
        return Ok(());
    }
    let account = gw_core::account::Account {
        account_id: account_id.to_string(),
        provider: provider.to_string(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: extra.clone().into_iter().collect(),
    };
    gw_kiro::validate_cli_api_key_config(&account)
}

/// `preferred_load` 的写侧校验:0 → null(关闭);(0, 上限] → 原值;其余拒绝。
fn normalize_preferred_load(n: f64) -> Result<serde_json::Value, String> {
    if n == 0.0 {
        return Ok(serde_json::Value::Null);
    }
    if n.is_finite() && n > 0.0 && n <= PREFERRED_LOAD_MAX {
        return Ok(serde_json::json!(n));
    }
    Err(format!(
        "中档优先目标负载 {n} 不合法;0 = 关闭,开启时取 (0, {PREFERRED_LOAD_MAX}] 之间的数"
    ))
}

/// `driver` 的写侧校验:`""` → `null`(清除 = 回默认 = InferenceService 直连);
/// `"cli"` → `"cli"`(退回 CLI 子进程);`"wire"` → `"wire"`(退回线协议);
/// `"inference"` → `"inference"`(显式默认)。
/// 其余一律拒绝(fail-closed,理由见 [`UpdateAccountBody::driver`])。
fn normalize_driver(raw: &str) -> Result<serde_json::Value, String> {
    match raw.trim() {
        "" => Ok(serde_json::Value::Null),
        "cli" => Ok(serde_json::json!("cli")),
        "wire" => Ok(serde_json::json!("wire")),
        "inference" => Ok(serde_json::json!("inference")),
        other => Err(format!(
            "未知驱动形态 {other:?};只接受 \"inference\"(默认,InferenceService 直连)、\
             \"cli\"(退回 CLI 子进程)、\"wire\"(退回线协议)或 \"\"(清除,回默认)"
        )),
    }
}

/// `pool` 的写侧校验:`""` → `null`(清除 = 回缺省,即只走月池);`"bot"` → 只烧
/// Bot 周池;`"api"` → 只烧月池(auto/api,与缺省同义)。其余一律拒绝(fail-closed,
/// 理由见 [`UpdateAccountBody::pool`])。
fn normalize_pool(raw: &str) -> Result<serde_json::Value, String> {
    match raw.trim() {
        "" => Ok(serde_json::Value::Null),
        "bot" => Ok(serde_json::json!("bot")),
        "api" => Ok(serde_json::json!("api")),
        other => Err(format!(
            "未知池钉 {other:?};只接受 \"bot\"(只走 Bot 周池)、\"api\"(只走月池 auto/api)\
             或 \"\"(清除,回缺省 = 月池)"
        )),
    }
}

pub fn router() -> Router<AdminState> {
    Router::new()
        .route("/accounts", get(list_accounts).post(create_account))
        .route("/accounts/oauth/start", post(oauth_start))
        .route("/accounts/oauth/complete", post(oauth_complete))
        .route("/accounts/oauth/commit", post(oauth_commit))
        .route("/accounts/oauth/discard", post(oauth_discard))
        // Cursor 官方登录流(PKCE + 轮询):start 拿链接,poll 由前端按秒级重复调用。
        .route("/accounts/cursor/login/start", post(cursor_login_start))
        .route("/accounts/cursor/login/poll", post(cursor_login_poll))
        .route("/accounts/import", post(import_accounts))
        .route("/accounts/import-apikeys", post(import_apikeys))
        .route("/accounts/rebalance-egress", post(rebalance_egress))
        .route("/accounts/runtime", get(runtime))
        .route("/accounts/{id}", patch(update_account).delete(delete_account))
        .route("/accounts/{id}/export", post(export_account))
        .route("/accounts/{id}/reset", post(reset_account))
        .route("/accounts/{id}/reset-google-plan", post(reset_google_plan_account))
        .route("/accounts/{id}/refresh", post(refresh_account))
        .route("/accounts/{id}/quota", post(quota_account))
        .route("/accounts/{id}/reset-card", post(reset_card_account))
        .route("/accounts/{id}/on-demand", post(on_demand_account))
        .route("/accounts/{id}/models", post(models_account))
        .route("/accounts/{id}/models/local", get(models_local_account))
        .route("/accounts/{id}/probe", post(probe_account))
        .route("/accounts/{id}/reset-credit", post(super::account_ops::reset_credit_account))
        .route("/accounts/{id}/test-chat", post(super::account_ops::test_chat_account))
        .route("/models/catalog", get(model_catalog))
}

pub(super) fn api_error(status: StatusCode, msg: &str) -> axum::response::Response {
    (
        status,
        Json(serde_json::json!({"type":"error","error":{"message": msg}})),
    )
        .into_response()
}

/// `model_allowlist` 的写侧校验与归一(交接规格第 3/4/5 条)。
///
/// 输入是逗号/分号/空白分隔的条目串(UI 的自然输入形态);
/// - 空 / 纯分隔符 → `Ok(null)` = 清除(读侧把 null 与缺失同义为「不限」);
/// - 非空 → 逐条校验后规范化为**小写 JSON 字符串数组**(规范存储形态);
/// - 非法条目 → `Err(400 文案)`,整单拒绝不做部分应用 —— fail-closed,
///   绝不静默收下一个语义存疑的白名单。
///
/// 逐条规则:
/// - 裸 `*` 拒绝:「不限」用清空表达,「全禁」用账号 disabled 表达(规格第 4 条表尾);
/// - `*` 只许出现在末尾(`grok*` 合法、`gr*k`/`*grok` 拒绝,规格第 5 条);
/// - 字符集只允许字母/数字/`-`/`.`/`_`(Run 侧目录名的实际字符集)。
fn normalize_model_allowlist(raw: &str) -> Result<serde_json::Value, String> {
    let mut items: Vec<serde_json::Value> = Vec::new();
    for tok in raw.split([',', ';']).flat_map(str::split_whitespace) {
        let t = tok.trim().to_ascii_lowercase();
        if t.is_empty() {
            continue;
        }
        if t == "*" {
            return Err(
                "model_allowlist 不接受裸 `*`:不限就把该字段清空,全禁请直接停用账号".into(),
            );
        }
        let body = t.strip_suffix('*').unwrap_or(&t);
        if body.contains('*') {
            return Err(format!(
                "model_allowlist 条目 {t:?} 非法:通配符 `*` 只允许出现在末尾(如 grok*)"
            ));
        }
        if body.is_empty()
            || !body
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'/' | b'~'))
        {
            return Err(format!(
                "model_allowlist 条目 {t:?} 非法:只允许字母/数字/`-`/`.`/`_`/`/`/`~`(可选末尾 `*`)"
            ));
        }
        items.push(serde_json::Value::String(t));
    }
    if items.is_empty() {
        return Ok(serde_json::Value::Null);
    }
    Ok(serde_json::Value::Array(items))
}

/// 控制面扇出专用 http client(30s 超时)。
///
/// ⚠️ **不能用 `st.http`**:那是 2s 超时的管理面聚合客户端,为的是 worker 离线时快速
/// 跳过。而配额/模型目录这类扇出,worker 侧要真打一次上游控制面,>2s 是常态 —— 2s
/// 超时在扇出循环里等价于「该 worker 离线」,所有 worker 轮一遍后误报 404「没有
/// worker 持有该账号」,直连同一 worker 却是 200(2026-08-10 线上确诊)。
/// probe 端点早就踩过同款(见其注释,用 120s)。quota/models 两个扇出共用 30s:
/// 控制面 GET 正常秒级,30s 足以兜住上游抖动,又不至于把管理页面挂死。
/// 纯本地的 models/local 扇出不在此列 —— 它用 st.http(见 models_local_account 注释)。
fn control_plane_http() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
}

/// 判定 `extra` JSON 键名是否属敏感凭据字段（S6）：
/// 除显式非敏感元数据（`auth_method` / `auth_issued_at` / `google_plan_auth_issued_at` / `auth_type` / `oauth_provider`）外，
/// 命中 `jwk` / `cookie` / `session` / `secret` / `token` / `key` / `password` / `passwd` / `auth` / `dpop` 一律脱敏。
fn is_sensitive_extra_key(key: &str) -> bool {
    let lk = key.to_ascii_lowercase();
    if matches!(
        lk.as_str(),
        "auth_method"
            | "auth_issued_at"
            | "google_plan_auth_issued_at"
            | "auth_type"
            | "oauth_provider"
    ) {
        return false;
    }
    lk.contains("token")
        || lk.contains("secret")
        || lk.contains("password")
        || lk.contains("passwd")
        || lk.contains("key")
        || lk.contains("jwk")
        || lk.contains("cookie")
        || lk.contains("session")
        || lk.contains("auth")
        || lk.contains("dpop")
}

/// 脱敏单个敏感字段值：长度 > 6 字符的字符串保留尾 4 字符（按字符切片防非 ASCII panic），
/// 短串与非字符串值（如嵌套 JWK 对象）统一替换为 `"***"`。
fn redact_secret_value(v: serde_json::Value) -> serde_json::Value {
    match v.as_str() {
        Some(s) if s.chars().count() > 6 => {
            let tail: String = s.chars().skip(s.chars().count() - 4).collect();
            serde_json::json!(format!("***{tail}"))
        }
        _ => serde_json::json!("***"),
    }
}

/// 递归脱敏 `extra` JSON 任意层级的对象与数组（S6）：代理字段走 `redact_proxy_url`，
/// 敏感键走 `redact_secret_value`，普通对象/数组继续向下递归。
fn redact_extra_value(val: serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::Object(map) => {
            let redacted: serde_json::Map<String, serde_json::Value> = map
                .into_iter()
                .map(|(k, v)| {
                    let lk = k.to_ascii_lowercase();
                    if matches!(
                        lk.as_str(),
                        "proxy" | "google_plan_proxy" | "proxy_url" | "google_plan_proxy_url"
                    ) {
                        if let Some(s) = v.as_str() {
                            return (k, serde_json::json!(redact_proxy_url(s)));
                        }
                        return (k, redact_extra_value(v));
                    }
                    if is_sensitive_extra_key(&k) {
                        (k, redact_secret_value(v))
                    } else {
                        (k, redact_extra_value(v))
                    }
                })
                .collect();
            serde_json::Value::Object(redacted)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.into_iter().map(redact_extra_value).collect())
        }
        other => other,
    }
}

/// 把 AccountRow 转为对外视图:extra 解析成对象并把含 token/secret/password
/// 的字段脱敏(保尾 4 位)。凭据只进不出——admin 页展示概要即可,完整值
/// 留在库里供 worker 用。
///
/// `memberships` = 该账号的成员边 `[(组名, 组内优先级)]`,`None` 则不吐 `groups` 字段
/// (单条增删改的响应不带,前端那边这些 mutation 只做 invalidate、不回写缓存)。
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AccountExportFormat {
    Json,
    Key,
}

#[derive(Deserialize)]
struct ExportAccountBody {
    format: AccountExportFormat,
}

async fn export_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
    Json(body): Json<ExportAccountBody>,
) -> axum::response::Response {
    let row = match st.store.get_account(&id) {
        Ok(Some(row)) => row,
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "账号不存在"),
        Err(e) => return internal_error(e),
    };
    if row.provider != "kiro" {
        return api_error(StatusCode::BAD_REQUEST, "此账号类型暂不支持导出");
    }
    let extra: serde_json::Map<String, serde_json::Value> = match serde_json::from_str(&row.extra) {
        Ok(extra) => extra,
        Err(e) => return internal_error(e),
    };
    let key = extra
        .get("kiro_api_key")
        .and_then(|value| value.as_str())
        .filter(|key| gw_kiro::import::is_valid_api_key(key));
    let data = match body.format {
        AccountExportFormat::Key => match key {
            Some(key) => key.to_owned(),
            None => return api_error(StatusCode::BAD_REQUEST, "该账号没有 API Key"),
        },
        AccountExportFormat::Json => {
            let mut entry = serde_json::Map::new();
            for field in [
                "email", "user_id", "region", "auth_region", "api_region", "machine_id",
                "subscription_title", "nickname",
            ] {
                if let Some(value) = extra.get(field) {
                    entry.insert(field.into(), value.clone());
                }
            }
            if let Some(key) = key {
                entry.insert("kiro_api_key".into(), key.into());
            } else {
                if !extra
                    .get("refresh_token")
                    .and_then(|value| value.as_str())
                    .is_some_and(|token| !token.trim().is_empty())
                {
                    return api_error(StatusCode::BAD_REQUEST, "该账号没有可导出的凭据");
                }
                entry.insert("id".into(), row.account_id.into());
                for field in [
                    "refresh_token", "access_token", "client_id", "client_secret", "auth_method",
                    "profile_arn", "expires_at", "kiro_provider", "token_endpoint", "scope",
                ] {
                    if let Some(value) = extra.get(field) {
                        entry.insert(field.into(), value.clone());
                    }
                }
            }
            match serde_json::to_string_pretty(&[entry]) {
                Ok(json) => json,
                Err(e) => return internal_error(e),
            }
        }
    };
    // 单号导出应由管理员主动发起，明文响应禁止缓存。
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "data": data })),
    )
        .into_response()
}

pub(super) fn redacted_view(row: AccountRow, memberships: Option<&[(String, i64)]>) -> serde_json::Value {
    let raw_extra: serde_json::Value =
        serde_json::from_str(&row.extra).unwrap_or(serde_json::Value::Null);
    // 在脱敏前计算内置 3P 绑定状态与顶层便捷字段(脱敏后空串/null 敏感键也会变成 "***")。
    let google_plan_bound = raw_extra
        .get("google_plan_refresh_token")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
        && raw_extra
            .get("google_plan_dpop_key")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
    let google_plan_enabled = raw_extra
        .get("google_plan_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let google_plan_priority = raw_extra
        .get("google_plan_priority")
        .and_then(|v| v.as_str())
        .and_then(|s| gw_core::account::ThirdPartyPriority::parse(s).ok())
        .unwrap_or(gw_core::account::ThirdPartyPriority::Inherit)
        .as_str();
    let google_plan_email = raw_extra
        .get("google_plan_email")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| serde_json::json!(s))
        .unwrap_or(serde_json::Value::Null);
    let google_plan_auth_issued_at = raw_extra
        .get("google_plan_auth_issued_at")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| serde_json::json!(s))
        .unwrap_or(serde_json::Value::Null);
    let agy_has_credentials = row.provider == "agy"
        && raw_extra
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
    let agy_disabled = raw_extra
        .get("agy_disabled")
        .and_then(|v| v.as_bool())
        == Some(true)
        || (row.provider == "agy" && !agy_has_credentials);
    let cli39_account = gw_core::account::Account {
        account_id: row.account_id.clone(),
        provider: row.provider.clone(),
        max_concurrency: row.max_concurrency as u32,
        disabled: row.disabled,
        created_at: row.created_at,
        extra: raw_extra
            .as_object()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect(),
    };
    let cli39_api_key = gw_kiro::machine_id::is_api_key_credential(&cli39_account);

    let extra = redact_extra_value(raw_extra);
    // 调度优先级顶层吐出(数值越小越优先,缺省 100;与 worker/scheduler.rs 分层 LRU 口径一致)。
    // priority 是普通数值、键名不含 token/secret/password/key,不被上面的脱敏改写,读脱敏后的
    // extra 与读原始值等价。
    let priority = extra.get("priority").and_then(|v| v.as_i64()).unwrap_or(100);
    let mut view = serde_json::json!({
        "account_id": row.account_id,
        "group_name": row.group_name,
        "provider": row.provider,
        "max_concurrency": row.max_concurrency,
        "priority": priority,
        // 排队开关:extra 里没有即视作关闭(与 scheduler::queue_enabled 同口径)。
        "queue_enabled": extra.get("queue_enabled").and_then(|v| v.as_bool()).unwrap_or(false),
        // 模型白名单顶层回显(前端编辑框要能读到现值)。缺失/null = 不限,统一吐 null;
        // 键名不含 token/secret/password/key,不会被上面的脱敏改写。
        "model_allowlist": extra.get("model_allowlist").cloned().unwrap_or(serde_json::Value::Null),
        // 上游驱动形态顶层回显(前端要能显示某号走的哪条驱动)。缺失/null = 默认
        //(2026-09-03 起 = InferenceService 直连),统一吐 null;
        // 与 `gw-cursor` 读侧 `opt_str("driver")` 同口径。
        "driver": extra.get("driver").filter(|v| !v.is_null()).cloned().unwrap_or(serde_json::Value::Null),
        // 池钉顶层回显(前端要能显示某号钉了哪个池、并高亮对应额度窗口)。
        // 缺失/null = 缺省(只走月池),统一吐 null;与 `gw-cursor` 读侧 `opt_str("pool")` 同口径。
        "pool": extra.get("pool").filter(|v| !v.is_null()).cloned().unwrap_or(serde_json::Value::Null),
        // Kiro 上游端点顶层回显(前端下拉框和列表徽章用)。缺失/null = 默认(跟随全局),吐 null。
        "kiro_effective_profile": cli39_api_key.then_some(gw_kiro::CLI_API_KEY_EFFECTIVE_PROFILE),
        "kiro_endpoint": extra
            .get(gw_kiro::ENDPOINT_KEY)
            .and_then(|v| v.as_str())
            .map(|v| serde_json::json!(v.trim().to_ascii_lowercase()))
            .filter(|v| v.as_str() != Some(""))
            .unwrap_or(serde_json::Value::Null),
        // 中档优先目标负载顶层回显。与 scheduler 读侧同口径:非正数/非有限数 = 没开,吐 null。
        "preferred_load": extra
            .get(crate::worker::PREFERRED_LOAD_KEY)
            .and_then(|v| v.as_f64())
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|n| serde_json::json!(n))
            .unwrap_or(serde_json::Value::Null),
        // FREE 号付费模型开关顶层回显。与读侧同口径:只有 JSON 布尔 true 才算开。
        "allow_paid_models": extra.get(gw_kiro::ALLOW_PAID_MODELS_KEY).and_then(|v| v.as_bool()) == Some(true),
        // 外部 gw-egress 代理池绑定的非敏感租约与地理快照（UI 展示出口地区/IP类型/风险分与租约状态）。
        "egress_lease_id": extra.get(super::egress_pool::EXTRA_EGRESS_LEASE_ID).cloned().unwrap_or(serde_json::Value::Null),
        "egress_proxy_id": extra.get(super::egress_pool::EXTRA_EGRESS_PROXY_ID).cloned().unwrap_or(serde_json::Value::Null),
        "egress_geo": extra.get(super::egress_pool::EXTRA_EGRESS_GEO).cloned().unwrap_or(serde_json::Value::Null),
        "google_plan_egress_lease_id": extra.get(super::egress_pool::EXTRA_GP_EGRESS_LEASE_ID).cloned().unwrap_or(serde_json::Value::Null),
        "google_plan_egress_proxy_id": extra.get(super::egress_pool::EXTRA_GP_EGRESS_PROXY_ID).cloned().unwrap_or(serde_json::Value::Null),
        "google_plan_egress_geo": extra.get(super::egress_pool::EXTRA_GP_EGRESS_GEO).cloned().unwrap_or(serde_json::Value::Null),
        // AGY 内置第三方(google-plan)通道的非敏感便捷字段(UI 折叠子面板用)。
        "google_plan_bound": google_plan_bound,
        "google_plan_enabled": google_plan_enabled,
        "google_plan_priority": google_plan_priority,
        "google_plan_email": google_plan_email,
        "google_plan_auth_issued_at": google_plan_auth_issued_at,
        "agy_has_credentials": agy_has_credentials,
        "agy_disabled": agy_disabled,
        "disabled": row.disabled,
        "extra": extra,
        "created_at": row.created_at,
        // 累计成功/失败请求计数(监控用,非计费)。前端账号页展示"累计成功/失败"列。
        "success_count": row.success_count,
        "failure_count": row.failure_count,
    });
    // Kilo 独立渠道的非敏感便捷字段（30 天 RT 到期倒计时、BYOK 核验快照、关联 GPT / Codex 元数据）。
    // 独立插入以避免单个 `serde_json::json!` 宏触发默认 128 层递归上限。
    if let Some(obj) = view.as_object_mut() {
        let is_kilo = row.provider == "kilo";
        let extra_ref = obj.get("extra").cloned().unwrap_or(serde_json::Value::Null);
        let kilo_str = |key: &str| -> serde_json::Value {
            if !is_kilo {
                return serde_json::Value::Null;
            }
            extra_ref
                .get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| serde_json::json!(s))
                .unwrap_or(serde_json::Value::Null)
        };
        obj.insert("kilo_email".into(), kilo_str("email"));
        obj.insert("kilo_auth_issued_at".into(), kilo_str("auth_issued_at"));
        obj.insert("kilo_organization_id".into(), kilo_str("organization_id"));
        obj.insert(
            "kilo_byok_verified_at".into(),
            kilo_str(super::kilo::KILO_BYOK_VERIFIED_AT),
        );
        obj.insert(
            "kilo_byok_model_count".into(),
            if is_kilo {
                extra_ref
                    .get(super::kilo::KILO_BYOK_MODEL_COUNT)
                    .and_then(|v| v.as_u64())
                    .map(|n| serde_json::json!(n))
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            },
        );
        obj.insert(
            "kilo_has_gpt_6_3_astra".into(),
            if is_kilo {
                extra_ref
                    .get(super::kilo::KILO_HAS_GPT_6_3_ASTRA)
                    .and_then(|v| v.as_bool())
                    .map(|b| serde_json::json!(b))
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            },
        );
        obj.insert(
            "kilo_byok_models_preview".into(),
            if is_kilo {
                extra_ref
                    .get(super::kilo::KILO_BYOK_MODELS_PREVIEW)
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| item.as_str().map(str::trim).filter(|s| !s.is_empty()))
                            .map(|s| serde_json::Value::String(s.to_owned()))
                            .collect::<Vec<_>>()
                    })
                    .filter(|items| !items.is_empty())
                    .map(serde_json::Value::Array)
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            },
        );
        obj.insert(
            "kilo_linked_codex_account_id".into(),
            kilo_str(super::kilo::KILO_LINKED_CODEX_ACCOUNT_ID),
        );
        obj.insert(
            "kilo_linked_gpt_email".into(),
            kilo_str(super::kilo::KILO_LINKED_GPT_EMAIL),
        );
        obj.insert(
            "kilo_linked_gpt_plan".into(),
            kilo_str(super::kilo::KILO_LINKED_GPT_PLAN),
        );
        obj.insert(
            "kilo_linked_gpt_note".into(),
            kilo_str(super::kilo::KILO_LINKED_GPT_NOTE),
        );
    }
    // 成员边:决定"谁能用这个号 + 在那个组里排第几"。顶层 `priority`(=extra.priority)
    // 重构后只是导入种子,**调度不读**,别拿它当排序依据。
    if let Some(memberships) = memberships {
        let groups: Vec<serde_json::Value> = memberships
            .iter()
            .map(|(name, priority)| serde_json::json!({ "name": name, "priority": priority }))
            .collect();
        view["groups"] = serde_json::Value::Array(groups);
    }
    view
}

/// 账号的**归属**组必须存在(防"幽灵分组":typo 的组名会让账号不被任何 worker 加载,
/// groups 页也看不见它)。
///
/// 注意这里校验的是归属(`accounts.group_name` = 哪个 worker 独占管它的运行态),
/// 不是可见性 —— 后者由成员边决定,一个号可以同时是多个组的成员。
///
/// `Ok(())` = 放行(含空组名 = 未分组);`Err(resp)` = 已构造好的 400/500 响应。
pub(super) fn require_real_group(st: &AdminState, group: &str) -> Result<(), axum::response::Response> {
    if group.is_empty() {
        return Ok(());
    }
    match st.store.list_groups() {
        Ok(rows) if rows.iter().any(|g| g.name == group) => Ok(()),
        Ok(_) => Err(api_error(StatusCode::BAD_REQUEST, "分组不存在")),
        Err(e) => Err(internal_error(e)),
    }
}

async fn list_accounts(State(st): State<AdminState>) -> axum::response::Response {
    // 账号与成员边必须同一快照:分两次查会返回"账号已建、边还没有"这种从未存在过的组合
    // (create_account 是原子建号+建边),而前端拿它当"无分组"告警和差集基线。
    match st.store.list_accounts_with_memberships() {
        Ok(rows) => Json(
            rows.into_iter()
                .map(|(row, edges)| redacted_view(row, Some(&edges)))
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => internal_error(e),
    }
}

async fn create_account(
    State(st): State<AdminState>,
    Json(body): Json<CreateAccountBody>,
) -> axum::response::Response {
    if let Err(msg) = validate_account_id(&body.account_id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    // provider 提前确定，用于按渠道执行完整边界校验（H5 + H2 + M6.6）。
    let provider = body.provider.as_deref().filter(|p| !p.is_empty()).unwrap_or("kiro");
    // extra.proxy / extra.google_plan_proxy(若有,非空)写入边界校验 + 归一为 trim 后的值(fail-closed)。
    let mut extra_map = body.extra.clone().unwrap_or_default();
    if let Err(resp) = reject_server_managed_egress_keys(&extra_map) {
        return resp;
    }
    // 新建普通 Kiro 号默认走 responses 端点:输入显式给了 kiro_endpoint 就原样保留,
    // ksk_ API Key 号不写(它恒走 CLI 3.9.0 画像,不看这个字段)。
    if provider == "kiro" {
        gw_kiro::import::ensure_new_account_endpoint(&mut extra_map);
    }
    if provider != "agy" && has_embedded_gp_extra_keys(&extra_map) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "仅 agy 账号支持内置第三方(google_plan_* / agy_disabled)字段",
        );
    }
    for key in ["proxy", "google_plan_proxy"] {
        if let Some(val) = extra_map.get(key).cloned() {
            if val.is_null() {
                extra_map.remove(key);
            } else if let Some(p) = val.as_str() {
                let trimmed = p.trim();
                if trimmed.is_empty() {
                    extra_map.remove(key);
                } else {
                    match validate_proxy_url(trimmed) {
                        Ok(valid) => {
                            if provider == "claude-dario" && key == "proxy" {
                                if let Err(msg) = gw_dario::normalize_dario_proxy(&valid) {
                                    return api_error(
                                        StatusCode::BAD_REQUEST,
                                        &format!("claude-dario 代理无效（仅支持带 http:// 或 https:// 协议的代理）: {msg}"),
                                    );
                                }
                            }
                            extra_map.insert(key.into(), serde_json::json!(valid));
                        }
                        Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
                    }
                }
            } else {
                return api_error(StatusCode::BAD_REQUEST, "代理 URL 必须为字符串或 null");
            }
        }
    }
    // 无显式 proxy 时按 egress 选择出口;auto 从池里随机分配(粘性)。
    let has_proxy = extra_map
        .get("proxy")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    // 子机号:用子机本机 IP 直连,不分配出口;分别规范化顶层 node 与 extra.dario_node，拒绝冲突或空串残影。
    let body_node = body
        .node
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let extra_node = extra_map
        .get(gw_core::node::NODE_EXTRA_KEY)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let (Some(bn), Some(en)) = (&body_node, &extra_node) {
        if bn != en {
            return api_error(
                StatusCode::BAD_REQUEST,
                "顶层 node 与 extra.dario_node 不一致，请只保留一个目标子机",
            );
        }
    }
    let node = body_node.or(extra_node);
    if node.is_none() {
        extra_map.remove(gw_core::node::NODE_EXTRA_KEY);
    }
    let explicit_pool_sel = super::egress_pool::parse_pool_selection(body.egress.as_deref());
    if let Some(node) = &node {
        if provider != "claude-dario" {
            return api_error(StatusCode::BAD_REQUEST, "只有 claude-dario 号能放到子机上");
        }
        if has_proxy || explicit_pool_sel.is_some() {
            return api_error(StatusCode::BAD_REQUEST, "子机上的号用子机本机 IP 直连,不能再设出口代理");
        }
        if let Err(resp) = super::nodes::check_node_target(&st, node, body.group.as_deref().unwrap_or("")).await {
            return resp;
        }
        extra_map.insert(gw_core::node::NODE_EXTRA_KEY.into(), serde_json::json!(node));
    }
    if has_proxy && explicit_pool_sel.is_some() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "extra.proxy 与 pool: 代理池选择不能同时提供",
        );
    }
    let mut acquired_lease: Option<super::egress_pool::AcquiredLease> = None;
    if !has_proxy && node.is_none() {
        if let Some(pool_sel_res) = explicit_pool_sel {
            let pool_sel = match pool_sel_res {
                Ok(sel) => sel,
                Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
            };
            let acq = match acquire_from_pool_selection(&st, &pool_sel, provider, Some(&body.account_id)).await {
                Ok(a) => a,
                Err(resp) => return resp,
            };
            acq.apply_to_extra(&mut extra_map, false, false);
            if provider == "codex"
                && !extra_map
                    .get("codex_timezone")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
            {
                if let Some(tz) = acq
                    .geo
                    .iana_timezone
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| gw_core::envnorm::valid_timezone(t))
                {
                    extra_map.insert("codex_timezone".into(), serde_json::json!(tz));
                }
            }
            acquired_lease = Some(acq);
        } else {
            let mut picker = match EgressPicker::build(&st.store, body.egress.as_deref()) {
                Ok(p) => p,
                Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
            };
            match picker.next_for_provider(provider) {
                Ok(Some(url)) => {
                    extra_map.insert("proxy".into(), serde_json::json!(url));
                }
                Ok(None) => {}
                Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
            }
        }
    }
    let commit_result: Result<axum::response::Response, axum::response::Response> = async {
        // 服务端独占内部字段禁止管理面新建时伪造注入。
        extra_map.remove(gw_core::account::RT_DEAD_FP_KEY);
        if provider == "codex" {
            if let Err(msg) = validate_and_normalize_codex_client_mode(&mut extra_map, true) {
                return Err(api_error(StatusCode::BAD_REQUEST, &msg));
            }
            let proxy = match extra_map
                .get("proxy")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(p) => match validate_codex_proxy_url(p) {
                    Ok(valid) => {
                        extra_map.insert("proxy".into(), serde_json::json!(valid));
                        valid
                    }
                    Err(msg) => return Err(api_error(StatusCode::BAD_REQUEST, msg)),
                },
                None => {
                    return Err(api_error(
                        StatusCode::BAD_REQUEST,
                        "Codex 账号必须配置独立 HTTP(S) 出口代理",
                    ));
                }
            };
            if let Err(msg) = check_codex_proxy_unique(&st.store, &proxy, None) {
                return Err(api_error(StatusCode::BAD_REQUEST, &msg));
            }
        } else if provider == "agy" {
            // H5 + H2 + M6.6: 校验 3P 凭据、dpop_key、client_profile 与双轨出口对齐。
            if let Err(msg) = validate_agy_embedded_gp_fields(&extra_map, Some(&extra_map), None, true) {
                return Err(api_error(StatusCode::BAD_REQUEST, &msg));
            }
            if let Some(raw_pri) = extra_map
                .get("google_plan_priority")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            {
                if let Ok(p) = gw_core::account::ThirdPartyPriority::parse(&raw_pri) {
                    extra_map.insert("google_plan_priority".into(), serde_json::json!(p.as_str()));
                }
            }
            if extra_has_google_plan_binding(&serde_json::Value::Object(extra_map.clone())) {
                extra_map
                    .entry("google_plan_enabled".to_string())
                    .or_insert_with(|| serde_json::json!(true));
                extra_map.insert(
                    gw_core::account::GOOGLE_PLAN_REV_KEY.to_string(),
                    serde_json::json!(uuid::Uuid::new_v4().to_string()),
                );
            }
        } else if provider == "google-plan" {
            if let Err(msg) =
                validate_standalone_google_plan_extra(&extra_map, Some(&extra_map), None, true, false)
            {
                return Err(api_error(StatusCode::BAD_REQUEST, &msg));
            }
            extra_map.insert(
                gw_core::account::GOOGLE_PLAN_REV_KEY.to_string(),
                serde_json::json!(uuid::Uuid::new_v4().to_string()),
            );
        } else if provider == "kilo" {
            let has_effective_proxy = extra_map
                .get("proxy")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
            if !has_effective_proxy && body.allow_direct != Some(true) {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "Kilo 账号默认必须绑定独立出口代理（extra.proxy 或 egress=pool:<id>）；确需服务器直连请显式传入 allow_direct: true",
                ));
            }
            if let Err(msg) = super::kilo::validate_and_normalize_kilo_gpt_link_fields(
                Some(&mut extra_map),
                Some(&st.store),
                true,
            ) {
                return Err(api_error(StatusCode::BAD_REQUEST, &msg));
            }
            if let Err(msg) =
                super::kilo::validate_kilo_extra(&extra_map, Some(&extra_map), None, true, false)
            {
                return Err(api_error(StatusCode::BAD_REQUEST, &msg));
            }
        }
        // claude-dario:若带了 .credentials.json 全文,解析后并入 extra(不覆盖操作者已填的同名字段),
        // 并补生成稳定身份 device_id / account_uuid(凭证文件里没有)。
        if provider == "claude-dario" {
            if let Some(cred) = body.credentials_json.as_deref().filter(|s| !s.trim().is_empty()) {
                match gw_dario::parse_cc_credentials(cred) {
                    Ok(parsed) => {
                        for (k, v) in parsed {
                            extra_map.entry(k).or_insert(v);
                        }
                    }
                    Err(e) => {
                        return Err(api_error(
                            StatusCode::BAD_REQUEST,
                            &format!("解析 .credentials.json 失败: {e}"),
                        ))
                    }
                }
            }
            extra_map
                .entry("device_id".to_string())
                .or_insert_with(|| serde_json::json!(uuid::Uuid::new_v4().to_string()));
            extra_map
                .entry("account_uuid".to_string())
                .or_insert_with(|| serde_json::json!(uuid::Uuid::new_v4().to_string()));
        }
        // 调度优先级:显式传了才写 extra.priority(不传 → scheduler 缺省 100)。
        if let Some(pri) = body.priority {
            extra_map.insert("priority".into(), serde_json::json!(pri));
        }
        let group = body.group.as_deref().unwrap_or("");
        // 非空组名必须真实存在,防"幽灵分组"(typo 的账号永远不被任何 worker 服务,
        // groups 页也看不见;审查 Minimalist#2)。
        if let Err(resp) = require_real_group(&st, group) {
            return Err(resp);
        }
        // H5: 创建带内置 3P 凭据或 agy_disabled=true 的 AGY 账号必须通过能力闸门。
        if provider == "agy" {
            let extra_val = serde_json::Value::Object(extra_map.clone());
            let needs_embedded_gate = extra_map
                .get("agy_disabled")
                .and_then(|v| v.as_bool())
                == Some(true)
                || extra_has_google_plan_binding(&extra_val)
                || has_embedded_gp_extra_keys(&extra_map);
            if needs_embedded_gate {
                require_agy_group_google_plan_embedded(&st, group, true).await?;
            }
        }
        if let Err(error) = validate_kiro_cli39_extra(&body.account_id, provider, &extra_map) {
            return Err(api_error(StatusCode::BAD_REQUEST, &error));
        }
        let extra_json = match serde_json::to_string(&extra_map) {
            Ok(s) => s,
            Err(e) => return Err(internal_error(e)),
        };
        let default_conc = if provider == "codex" {
            effective_codex_default_max_concurrency(&st)
        } else {
            2
        };
        let conc = body.max_concurrency.unwrap_or(default_conc);
        if provider == "kilo" && !(1..=64).contains(&conc) {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "Kilo 账号的 max_concurrency 须在 1–64 之间",
            ));
        }
        match st.store.create_account_atomic(
            &body.account_id,
            group,
            provider,
            conc,
            false,
            &extra_json,
        ) {
            Ok(CreateAccountOutcome::Created) => {
                if provider == "kilo" {
                    poke_workers_sync(&st).await;
                }
                match st.store.get_account(&body.account_id) {
                    Ok(Some(row)) => Ok((StatusCode::CREATED, Json(redacted_view(row, None))).into_response()),
                    Ok(None) => Ok(internal_error("创建后读取不到账号")),
                    Err(e) => Ok(internal_error(e)),
                }
            }
            Ok(CreateAccountOutcome::AlreadyExists) => {
                Err(api_error(StatusCode::CONFLICT, "account_id 已存在"))
            }
            Ok(CreateAccountOutcome::CodexProxyConflict { owner, proxy_key }) => Err(api_error(
                StatusCode::BAD_REQUEST,
                &format!(
                    "出口代理 {proxy_key} 已被启用中的 Codex 账号 `{owner}` 占用，禁止多个启用中的 Codex 账号共享同一出口"
                ),
            )),
            Ok(CreateAccountOutcome::DuplicateRefreshToken { owner }) => Err(api_error(
                StatusCode::BAD_REQUEST,
                &format!("该 Codex refresh_token 已被启用中的账号 `{owner}` 持有，禁止重复上号"),
            )),
            Err(e) => Err(account_write_error(e)),
        }
    }
    .await;

    match commit_result {
        Ok(resp) => resp,
        Err(resp) => {
            release_acquired_opt(&st, acquired_lease.as_ref(), "create_account_rollback").await;
            resp
        }
    }
}

// ── claude-dario OAuth 上号(铸 token 走 per-account 出口,与 refresh/chat 同 IP)─────────
//
// 两步:start 生成 PKCE+authorize URL(纯本地,不发网络),操作员浏览器人肉登录同意拿 code →
// complete 把 code 扇给**目标组的 worker** 换码(走该组 egress=该号将来 refresh/chat 同出口),
// 成功后落库 + /sync。consent 浏览器那跳 IP 不纳入保证(code 数秒失效),铸/刷/发三步同 IP。

/// 待完成的上号/续签会话(进程内存,**绝不落库、绝不进日志**;TTL 到期即弃)。
struct PendingOAuth {
    /// 所属 provider（`"claude-dario"`、`"google-plan"` 或 `"codex"`）。
    provider: String,
    /// PKCE code_verifier(敏感:单次、短时、仅本会话可用)。
    verifier: String,
    /// OIDC nonce（`google-plan` 校验 id_token 用；dario/codex 为 None）。
    nonce: Option<String>,
    /// 回调 URI（`google-plan` / `codex` 换码需与 authorize 一致）。
    redirect_uri: Option<String>,
    /// 客户端身份 profile 名（`google-plan` 默认 `"opencode"`）。
    client_profile: Option<String>,
    /// Phase 3.3: 7 天原位续签时复用的既有 ES256 DPoP 私钥（PKCS#8 base64），避免"每 7 天换设备"。
    existing_dpop_key: Option<String>,
    /// Codex 预先冻结（或原位续签沿用）的 `codex_*` 设备画像，保证换码与落库后的刷新/推理使用同一份 UA 与 TLS 指纹。
    codex_identity: Option<serde_json::Map<String, serde_json::Value>>,
    /// Codex 新建会话是否在操作员显式确认下以「直连仅刷 RT（不可直接上号）」模式运行。
    direct_mint_only: bool,
    /// 是否为已有账号原位续签（true 时更新原账号凭据并清运行时封禁，不新建账号）。
    reauth: bool,
    /// 是否把 `google-plan` 凭据作为内置 3P 通道绑定/续签至已有 `agy` 账号的 `google_plan_*` 前缀键。
    embed_on_agy: bool,
    /// `embed_on_agy == true` 时在 `oauth_start` 时刻快照的 `extra.google_plan_rev`，
    /// 用于阻断在解绑或并发更新之前发起的旧会话复活旧凭据。
    expected_gp_rev: Option<String>,
    /// `embed_on_agy == true` 时在 `oauth_start` 时刻快照的 3P 绑定状态。
    was_gp_bound: bool,
    /// `reauth == true` 时在 `oauth_start` 时刻快照的账号 `created_at`，
    /// 防止续签窗口内账号被删除并同名重建（ABA）后把旧会话凭据写到新账号上。
    expected_created_at: Option<i64>,
    /// 解析后的出口代理(None=组默认出口/直连);换码与落库用同一值 → 铸=刷=发同 IP。
    proxy: Option<String>,
    /// 若本次新建上号从外部 `gw-egress` 签发了永久租约，则暂存于会话中，落库写入并在失败/放弃/过期时释放。
    egress_lease: Option<super::egress_pool::AcquiredLease>,
    /// 子机号:换码经 hub 交给这台子机,用它自己的 IP 发出;此时 `proxy` 恒为 `None`。
    node: Option<String>,
    /// 账号 ID（新建预览模式允许留空，待确认上号时再填写/确认）。
    account_id: String,
    group: String,
    max_concurrency: i64,
    created_at: std::time::Instant,
}

/// 换码后等待管理员「确认上号」或「放弃关闭」的预览会话（进程内存，**绝不落库、绝不进日志**）。
struct PendingOAuthCommit {
    pending: PendingOAuth,
    /// 已做完 H4 键清洗的换码凭据映射（待 commit 时写入 `account.extra`）。
    extra_map: serde_json::Map<String, serde_json::Value>,
    workers: Vec<gw_core::config::WorkerConfig>,
    can_commit: bool,
    commit_block_reason: Option<String>,
    created_at: std::time::Instant,
}

const OAUTH_PENDING_TTL_SECS: u64 = 600; // 10 分钟:够人肉登录,过期即弃(防内存累积 + 限攻击窗口)
const OAUTH_PENDING_MAX: usize = 256; // 硬上限:即便 TTL 内被狂发 start 也不无界增长(admin 已鉴权,够宽松)

// 进程内待完成会话。⚠️ 单 admin 进程局部:`/start` 与 `/complete` 必须命中同一 router 进程
// (admin UI 单一来源天然满足);router 重启会丢失 10 分钟窗口内的待完成会话(操作员重发即可)。
fn oauth_pending() -> &'static std::sync::Mutex<std::collections::HashMap<String, PendingOAuth>> {
    static S: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, PendingOAuth>>> =
        std::sync::OnceLock::new();
    S.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 清过期项(无后台清扫线程,读写时回收以绑定内存)，并返回被淘汰会话持有的 `gw-egress` 租约 ID。
fn sweep_expired(m: &mut std::collections::HashMap<String, PendingOAuth>) -> Vec<String> {
    let mut abandoned = Vec::new();
    m.retain(|_, v| {
        let keep = v.created_at.elapsed().as_secs() < OAUTH_PENDING_TTL_SECS;
        if !keep {
            if let Some(lease) = &v.egress_lease {
                abandoned.push(lease.lease_id.clone());
            }
        }
        keep
    });
    abandoned
}

fn insert_pending_with_evicted(state: String, p: PendingOAuth) -> Vec<String> {
    let mut m = oauth_pending().lock().unwrap_or_else(|e| e.into_inner());
    let mut abandoned = sweep_expired(&mut m);
    // 清完仍达上限(极端突发)→ 丢最旧待完成会话,硬绑内存。
    while m.len() >= OAUTH_PENDING_MAX {
        let Some(oldest) = m.iter().min_by_key(|(_, v)| v.created_at).map(|(k, _)| k.clone()) else {
            break;
        };
        if let Some(evicted) = m.remove(&oldest) {
            if let Some(lease) = evicted.egress_lease {
                abandoned.push(lease.lease_id);
            }
        }
    }
    if let Some(replaced) = m.insert(state, p) {
        if let Some(lease) = replaced.egress_lease {
            abandoned.push(lease.lease_id);
        }
    }
    abandoned
}

/// 测试用:直接登记待完成会话(被挤出/过期会话的租约在测试里不涉及)。
#[cfg(test)]
fn insert_pending(state: String, p: PendingOAuth) {
    let _ = insert_pending_with_evicted(state, p);
}

/// 放回待完成会话(code 仍有效、可重试),并异步释放被挤出/过期会话暂持的 `gw-egress` 租约。
fn reinsert_pending(st: &AdminState, state: String, p: PendingOAuth) {
    let evicted = insert_pending_with_evicted(state, p);
    spawn_release_abandoned_leases(st, evicted, "oauth_pending_evicted");
}

/// 单锁原子消费待完成会话：在同一次互斥锁内先校验 `google-plan` 回调是否携带 `state`
/// （未带则保留会话并返回 `MissingStateForGooglePlan`，消除 `peek` + `take` TOCTOU 竞态），
/// 否则取出并移除（单次消费）。
enum TakePendingOutcome {
    Taken(PendingOAuth),
    Missing,
    MissingStateForGooglePlan,
}

/// 同时返回顺手清掉的过期会话暂持的 `gw-egress` 租约 ID(调用方负责释放)。
fn take_pending_for_complete(state: &str, has_pasted_state: bool) -> (TakePendingOutcome, Vec<String>) {
    let mut m = oauth_pending().lock().unwrap_or_else(|e| e.into_inner());
    let abandoned = sweep_expired(&mut m);
    let Some(p) = m.get(state) else {
        return (TakePendingOutcome::Missing, abandoned);
    };
    if p.provider == "google-plan" && !has_pasted_state {
        return (TakePendingOutcome::MissingStateForGooglePlan, abandoned);
    }
    let outcome = match m.remove(state) {
        Some(p) => TakePendingOutcome::Taken(p),
        None => TakePendingOutcome::Missing,
    };
    (outcome, abandoned)
}

/// 取出并**移除**(单次);取用时也清过期(不滞留到下次 insert)。
#[cfg(test)]
fn take_pending_with_evicted(state: &str) -> (Option<PendingOAuth>, Vec<String>) {
    let mut m = oauth_pending().lock().unwrap_or_else(|e| e.into_inner());
    let abandoned = sweep_expired(&mut m);
    (m.remove(state), abandoned)
}

/// 取出并**移除**(单次,供测试断言会话已被消费)。
#[cfg(test)]
fn take_pending(state: &str) -> Option<PendingOAuth> {
    take_pending_with_evicted(state).0
}

/// 主动放弃未换码的待授权会话，并返回需要释放的暂持租约 ID（含顺手清扫出的过期租约）。
fn discard_pending_with_evicted(state: &str) -> (bool, Vec<String>) {
    let mut m = oauth_pending().lock().unwrap_or_else(|e| e.into_inner());
    let mut abandoned = sweep_expired(&mut m);
    let removed = m.remove(state);
    let found = removed.is_some();
    if let Some(p) = removed {
        if let Some(lease) = p.egress_lease {
            abandoned.push(lease.lease_id);
        }
    }
    (found, abandoned)
}

// 进程内待确认上号预览会话（两段式：换码先展示 RT → 用户选「确认上号」或「不上号关闭」）。
fn oauth_pending_commits(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, PendingOAuthCommit>> {
    static S: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, PendingOAuthCommit>>,
    > = std::sync::OnceLock::new();
    S.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn sweep_expired_commits(
    m: &mut std::collections::HashMap<String, PendingOAuthCommit>,
) -> Vec<String> {
    let mut abandoned = Vec::new();
    m.retain(|_, v| {
        let keep = v.created_at.elapsed().as_secs() < OAUTH_PENDING_TTL_SECS;
        if !keep {
            if let Some(lease) = &v.pending.egress_lease {
                abandoned.push(lease.lease_id.clone());
            }
        }
        keep
    });
    abandoned
}

fn insert_commit_with_evicted(token: String, c: PendingOAuthCommit) -> Vec<String> {
    let mut m = oauth_pending_commits().lock().unwrap_or_else(|e| e.into_inner());
    let mut abandoned = sweep_expired_commits(&mut m);
    while m.len() >= OAUTH_PENDING_MAX {
        let Some(oldest) = m
            .iter()
            .min_by_key(|(_, v)| v.created_at)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        if let Some(evicted) = m.remove(&oldest) {
            if let Some(lease) = evicted.pending.egress_lease {
                abandoned.push(lease.lease_id);
            }
        }
    }
    if let Some(replaced) = m.insert(token, c) {
        if let Some(lease) = replaced.pending.egress_lease {
            abandoned.push(lease.lease_id);
        }
    }
    abandoned
}

fn reinsert_commit(st: &AdminState, token: String, c: PendingOAuthCommit) {
    let evicted = insert_commit_with_evicted(token, c);
    spawn_release_abandoned_leases(st, evicted, "oauth_commit_evicted");
}

fn take_commit_with_evicted(token: &str) -> (Option<PendingOAuthCommit>, Vec<String>) {
    let mut m = oauth_pending_commits().lock().unwrap_or_else(|e| e.into_inner());
    let abandoned = sweep_expired_commits(&mut m);
    (m.remove(token), abandoned)
}

fn discard_commit_with_evicted(token: &str) -> (bool, Vec<String>) {
    let mut m = oauth_pending_commits().lock().unwrap_or_else(|e| e.into_inner());
    let mut abandoned = sweep_expired_commits(&mut m);
    let removed = m.remove(token);
    let found = removed.is_some();
    if let Some(c) = removed {
        if let Some(lease) = c.pending.egress_lease {
            abandoned.push(lease.lease_id);
        }
    }
    (found, abandoned)
}

fn gen_oauth_commit_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

#[cfg(feature = "codex")]
fn codex_start_oauth() -> Result<(String, String, String, String), String> {
    let (verifier, challenge) = gw_codex::oauth::gen_pkce();
    let state = gw_codex::oauth::gen_state();
    let redirect_uri = gw_codex::oauth::DEFAULT_REDIRECT_URI.to_string();
    let url = gw_codex::oauth::build_authorize_url(
        gw_codex::oauth::DEFAULT_AUTH_BASE_URL,
        &redirect_uri,
        &challenge,
        &state,
        None,
    )?;
    Ok((verifier, state, redirect_uri, url))
}

#[cfg(not(feature = "codex"))]
fn codex_start_oauth() -> Result<(String, String, String, String), String> {
    Err("当前服务端未启用 codex 编译特性，无法发起 Codex OAuth".to_string())
}

fn sanitize_suggested_account_id(raw: &str) -> Option<String> {
    let slug: String = raw
        .trim()
        .chars()
        .map(|c| match c {
            '@' => '.',
            c if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') => {
                c.to_ascii_lowercase()
            }
            _ => '-',
        })
        .collect();
    let trimmed = slug.trim_matches(|c| c == '-' || c == '.');
    let capped: String = trimmed.chars().take(64).collect();
    if capped.is_empty() || validate_account_id(&capped).is_err() {
        None
    } else {
        Some(capped)
    }
}

fn suggest_account_id_for_oauth(
    provider: &str,
    extra: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    let email = extra
        .get("email")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if provider == "codex" {
        let workspace = extra
            .get("chatgpt_account_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("");
        #[cfg(feature = "codex")]
        {
            if let Some(mail) = email {
                let candidate = gw_codex::import::stable_account_id(mail, workspace);
                if validate_account_id(&candidate).is_ok() {
                    return Some(candidate);
                }
            }
        }
        if let Some(mail) = email {
            return sanitize_suggested_account_id(&format!("codex-{mail}"));
        }
        if !workspace.is_empty() {
            return sanitize_suggested_account_id(&format!("codex-{workspace}"));
        }
        return None;
    }
    if let Some(mail) = email {
        let prefix = match provider {
            "google-plan" => "gp",
            "claude-dario" => "dario",
            other => other,
        };
        return sanitize_suggested_account_id(&format!("{prefix}-{mail}"));
    }
    None
}

fn build_preview_auth_json(
    provider: &str,
    extra: &serde_json::Map<String, serde_json::Value>,
    client_profile: Option<&str>,
    now: i64,
) -> serde_json::Value {
    let get_str = |key: &str| {
        extra
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    if provider == "codex" {
        let id_token = get_str("id_token").unwrap_or("");
        let access_token = get_str("access_token").unwrap_or("");
        let refresh_token = get_str("refresh_token").unwrap_or("");
        let account_id = get_str("chatgpt_account_id");
        let last_refresh_owned;
        let last_refresh = match get_str("last_refresh") {
            Some(lr) => lr,
            None => {
                last_refresh_owned = gw_dario::format_rfc3339_z(now);
                &last_refresh_owned
            }
        };
        #[cfg(feature = "codex")]
        {
            return gw_codex::oauth::build_codex_auth_json(
                id_token,
                access_token,
                refresh_token,
                account_id,
                last_refresh,
            );
        }
        #[cfg(not(feature = "codex"))]
        {
            let mut tokens = serde_json::Map::new();
            tokens.insert("id_token".into(), serde_json::json!(id_token));
            tokens.insert("access_token".into(), serde_json::json!(access_token));
            tokens.insert("refresh_token".into(), serde_json::json!(refresh_token));
            if let Some(aid) = account_id {
                tokens.insert("account_id".into(), serde_json::json!(aid));
            }
            return serde_json::json!({
                "auth_mode": "chatgpt",
                "OPENAI_API_KEY": serde_json::Value::Null,
                "tokens": serde_json::Value::Object(tokens),
                "last_refresh": last_refresh,
            });
        }
    }
    if provider == "claude-dario" {
        let mut oauth = serde_json::Map::new();
        if let Some(v) = get_str("access_token") {
            oauth.insert("accessToken".into(), serde_json::json!(v));
        }
        if let Some(v) = get_str("refresh_token") {
            oauth.insert("refreshToken".into(), serde_json::json!(v));
        }
        if let Some(v) = extra.get("expires_at").filter(|v| !v.is_null()) {
            // Claude `.credentials.json` 规范要求 `claudeAiOauth.expiresAt` 为 Unix 毫秒整数，
            // 与 `gw_dario::parse_cc_credentials` 回环兼容。
            let exp_ms = if let Some(n) = v.as_i64() {
                if n > 10_000_000_000 { Some(n) } else { Some(n.saturating_mul(1000)) }
            } else if let Some(s) = v.as_str() {
                crate::worker::parse_rfc3339_unix(s).map(|secs| secs.saturating_mul(1000))
            } else {
                None
            };
            if let Some(ms) = exp_ms {
                oauth.insert("expiresAt".into(), serde_json::json!(ms));
            }
        }
        return serde_json::json!({
            "claudeAiOauth": serde_json::Value::Object(oauth)
        });
    }
    let mut doc = serde_json::Map::new();
    for key in [
        "access_token",
        "refresh_token",
        "expires_at",
        "auth_issued_at",
        "dpop_key",
        "email",
        "sub",
        "client_profile",
    ] {
        if let Some(val) = extra.get(key).filter(|v| !v.is_null()) {
            doc.insert(key.to_string(), val.clone());
        }
    }
    if provider == "google-plan" && !doc.contains_key("auth_issued_at") {
        doc.insert(
            "auth_issued_at".into(),
            serde_json::json!(gw_google_plan::auth::format_rfc3339_z(now)),
        );
    }
    if !doc.contains_key("client_profile") {
        if let Some(cp) = client_profile {
            doc.insert("client_profile".into(), serde_json::json!(cp));
        }
    }
    serde_json::Value::Object(doc)
}

#[cfg(feature = "codex")]
fn codex_prepare_identity(
    seed: &str,
    existing_extra: Option<&serde_json::Map<String, serde_json::Value>>,
    proxy: Option<&str>,
    geo_tz: Option<&str>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let mut identity = match existing_extra {
        Some(existing) => gw_codex::CodexIdentity::resolve_preserving_with_proxy(existing, seed, proxy)
            .0
            .for_client_mode(gw_codex::CodexClientMode::Cli),
        None => gw_codex::CodexIdentity::generate_for_proxy(seed, proxy)
            .for_client_mode(gw_codex::CodexClientMode::Cli),
    };
    if existing_extra.is_none() {
        if let Some(tz) = geo_tz.map(str::trim).filter(|s| !s.is_empty()) {
            identity.timezone = tz.to_owned();
        }
    }
    Some(identity.to_extra())
}

#[cfg(not(feature = "codex"))]
fn codex_prepare_identity(
    _seed: &str,
    _existing_extra: Option<&serde_json::Map<String, serde_json::Value>>,
    _proxy: Option<&str>,
    _geo_tz: Option<&str>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    None
}

#[cfg(feature = "codex")]
fn codex_freeze_new_identity(
    account_id: &str,
    extra: &mut serde_json::Map<String, serde_json::Value>,
    proxy: Option<&str>,
    geo_tz: Option<&str>,
) {
    let mut identity = gw_codex::CodexIdentity::generate_for_proxy(account_id, proxy)
        .for_client_mode(gw_codex::CodexClientMode::Cli);
    if let Some(tz) = geo_tz.map(str::trim).filter(|s| !s.is_empty()) {
        identity.timezone = tz.to_owned();
    }
    for (k, v) in identity.to_extra() {
        extra.entry(k).or_insert(v);
    }
}

#[cfg(not(feature = "codex"))]
fn codex_freeze_new_identity(
    _account_id: &str,
    _extra: &mut serde_json::Map<String, serde_json::Value>,
    _proxy: Option<&str>,
    _geo_tz: Option<&str>,
) {
}

#[derive(Debug, Deserialize)]
pub struct StartOAuthBody {
    /// 新建预览模式允许留空（刷出凭据后按邮箱自动推荐，确认上号时再提交）；原位续签必填。
    #[serde(default)]
    account_id: String,
    #[serde(default)]
    group: Option<String>,
    /// 出口网关选择:""/缺省/"direct"=直连;"auto"=自动随机分配;数字=egress_pool 索引;"pool:<id|auto>"=外部代理池。
    #[serde(default)]
    egress: Option<String>,
    /// 可选显式手动代理 URL（与 `node` 及非 direct `egress` 互斥；Codex 仅接受 http:// 或 https://）。
    #[serde(default)]
    proxy: Option<String>,
    #[serde(default)]
    max_concurrency: Option<i64>,
    /// 把号上到哪台子机。给了就不选出口:换码由子机用它自己的 IP 发出。
    #[serde(default)]
    node: Option<String>,
    /// 是否对已有账号执行原位续签（沿用原组与原 proxy 出口）。
    #[serde(default)]
    reauth: Option<bool>,
    /// 可选目标 OAuth 渠道（如 `"google-plan"` 搭配 `reauth: true` 对 `agy` 账号绑定/续签内置 3P 通道）。
    #[serde(default)]
    provider: Option<String>,
    /// `google-plan` 客户端身份 profile（默认 `"opencode"`）。
    #[serde(default)]
    client_profile: Option<String>,
    /// H1 fail-closed 显式直连确认：对 `google-plan` 与 `codex` 解析出无专属代理时默认 400 拒绝，
    /// 仅当操作员在确认直连风险后显式传 `allow_direct: true` 才放行（Codex 直连仅可刷 RT，不可直接上号）。
    #[serde(default)]
    allow_direct: Option<bool>,
}

/// `POST /accounts/oauth/start` —— 生成 PKCE + authorize URL,登记待完成会话。
/// 支持 `claude-dario`、`google-plan` 与 `codex` 三组；`reauth: true` 时对已有账号做原位续签，
/// 当 `existing.provider == "agy"` 且 `provider == "google-plan"` 时绑定/续签内置 3P 通道。
/// 仅探一次目标组 worker 的 /settings-sync(/health)做预检,不发任何外网请求。
async fn oauth_start(
    State(st): State<AdminState>,
    Json(body): Json<StartOAuthBody>,
) -> axum::response::Response {
    let reauth = body.reauth == Some(true);
    let account_id = body.account_id.trim().to_string();
    if reauth || !account_id.is_empty() {
        if let Err(msg) = validate_account_id(&account_id) {
            return api_error(StatusCode::BAD_REQUEST, msg);
        }
    }
    let req_provider = body
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // 1. 查重 / 续签基线
    let (
        group,
        existing_provider,
        existing_proxy,
        existing_node,
        existing_max_concurrency,
        existing_profile,
        existing_dpop_key,
        existing_codex_extra,
        embed_on_agy,
        expected_gp_rev,
        was_gp_bound,
        expected_created_at,
    ) = if reauth {
        let existing = match st.store.get_account(&account_id) {
            Ok(Some(row)) => row,
            Ok(None) => return api_error(StatusCode::NOT_FOUND, "待续签账号不存在"),
            Err(e) => return internal_error(e),
        };
        let embed_on_agy = existing.provider == "agy" && req_provider == Some("google-plan");
        if !embed_on_agy
            && !matches!(
                existing.provider.as_str(),
                "claude-dario" | "google-plan" | "codex"
            )
        {
            return api_error(
                StatusCode::BAD_REQUEST,
                "该账号所属渠道不支持网页 OAuth 续签",
            );
        }
        if !embed_on_agy && req_provider.is_some_and(|p| p != existing.provider) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "请求指定的渠道与原账号渠道不一致，拒绝续签",
            );
        }
        let extra: serde_json::Value =
            serde_json::from_str(&existing.extra).unwrap_or(serde_json::Value::Null);
        let (
            prev_proxy,
            prev_node,
            prev_profile,
            prev_dpop_key,
            prev_codex_extra,
            expected_gp_rev,
            was_gp_bound,
        ) = if embed_on_agy {
            // H2: AGY 主通道未关闭时，禁止 google_plan_proxy 偏离宿主 proxy（防同号双 IP 分裂）。
            let agy_channel_disabled = extra
                .get("agy_disabled")
                .and_then(|v| v.as_bool())
                == Some(true)
                || extra
                    .get("refresh_token")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty();
            let host_proxy = extra.get("proxy").and_then(|v| v.as_str());
            let gp_proxy = extra.get("google_plan_proxy").and_then(|v| v.as_str());
            if let Err(msg) = gw_core::account::validate_google_plan_proxy_alignment(
                agy_channel_disabled,
                host_proxy,
                gp_proxy,
            ) {
                return api_error(StatusCode::BAD_REQUEST, msg);
            }
            let p_proxy = effective_google_plan_proxy(&extra);
            let p_profile = extra
                .get("google_plan_client_profile")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let p_dpop = extra
                .get("google_plan_dpop_key")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && gw_google_plan::dpop::DpopKey::from_pkcs8_b64(s).is_ok())
                .map(str::to_string);
            (
                p_proxy,
                None,
                p_profile,
                p_dpop,
                None,
                extra_google_plan_rev(&extra),
                extra_has_google_plan_binding(&extra),
            )
        } else {
            let p_proxy = extra
                .get("proxy")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let p_node = extra
                .get(gw_core::node::NODE_EXTRA_KEY)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let p_profile = extra
                .get("client_profile")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let p_codex_extra = if existing.provider == "codex" {
                extra.as_object().cloned()
            } else {
                None
            };
            let (p_dpop, gp_rev) = if existing.provider == "google-plan" {
                let dk = extra
                    .get("dpop_key")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| {
                        !s.is_empty() && gw_google_plan::dpop::DpopKey::from_pkcs8_b64(s).is_ok()
                    })
                    .map(str::to_string);
                (dk, extra_google_plan_rev(&extra))
            } else {
                (None, None)
            };
            (p_proxy, p_node, p_profile, p_dpop, p_codex_extra, gp_rev, false)
        };
        if existing.provider == "codex" {
            match prev_proxy.as_deref() {
                Some(p) => {
                    if let Err(msg) = validate_codex_proxy_url(p) {
                        return api_error(
                            StatusCode::BAD_REQUEST,
                            &format!("待续签 Codex 账号代理无效，拒绝续签: {msg}"),
                        );
                    }
                }
                None => {
                    return api_error(
                        StatusCode::BAD_REQUEST,
                        "待续签 Codex 账号未绑定独立 HTTP(S) 出口代理，拒绝无代理续签",
                    );
                }
            }
        }
        let expected_oauth_provider = if embed_on_agy {
            "google-plan".to_string()
        } else {
            existing.provider
        };
        (
            existing.group_name,
            Some(expected_oauth_provider),
            prev_proxy,
            prev_node,
            Some(existing.max_concurrency),
            prev_profile,
            prev_dpop_key,
            prev_codex_extra,
            embed_on_agy,
            expected_gp_rev,
            was_gp_bound,
            Some(existing.created_at),
        )
    } else {
        if !account_id.is_empty() {
            match st.store.get_account(&account_id) {
                Ok(Some(_)) => return api_error(StatusCode::CONFLICT, "account_id 已存在"),
                Ok(None) => {}
                Err(e) => return internal_error(e),
            }
        }
        let g = body.group.as_deref().unwrap_or("").to_string();
        if let Err(resp) = require_real_group(&st, &g) {
            return resp;
        }
        (
            g, None, None, None, None, None, None, None, false, None, false, None,
        )
    };

    // 2. 探一次目标组 worker 的轻量 /settings-sync（缺失字段时回落 /health），识别 provider 与内置 3P 能力。
    let group_workers: Vec<&gw_core::config::WorkerConfig> =
        st.workers.iter().filter(|w| w.account_group == group).collect();
    if group_workers.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "该组没有 worker(无法保证铸 token 出口 IP);请先为该组配置 worker",
        );
    }
    let mut detected_provider: Option<String> = None;
    let mut saw_control_disabled = false;
    for w in &group_workers {
        if let Some(info) = probe_worker_info(&st, w).await {
            if let Some(p) = info.provider.as_deref() {
                if embed_on_agy {
                    let agy_has_embedded =
                        p == "agy" && info.has_capability("google_plan_embedded");
                    if agy_has_embedded || p == "google-plan" {
                        if info.google_plan_control == Some(false) {
                            saw_control_disabled = true;
                            continue;
                        }
                        detected_provider = Some("google-plan".to_string());
                        break;
                    }
                } else if p == "google-plan" {
                    if info.google_plan_control == Some(false) {
                        saw_control_disabled = true;
                        continue;
                    }
                    detected_provider = Some(p.to_string());
                    break;
                } else if p == "claude-dario" || p == "codex" {
                    detected_provider = Some(p.to_string());
                    break;
                }
            }
        }
    }
    let Some(provider) = detected_provider else {
        let msg = if saw_control_disabled {
            "目标组 worker 未挂载 3P OAuth 控制面路由(google_plan_control=false);请确认 worker 监听在 loopback 或已开启 GW_TRUST_INTERNAL_CONTROL=1"
        } else if embed_on_agy {
            "该组 AGY worker 未启用内置第三方 OAuth 能力(google_plan_embedded);请确认 worker 镜像版本及在线状态"
        } else {
            "该组不是 claude-dario、google-plan 或 codex 组(OAuth 上号仅支持这三个渠道);请选对应组,或确认其 worker 在线"
        };
        return api_error(StatusCode::BAD_REQUEST, msg);
    };
    if let Some(expected_provider) = existing_provider.as_deref() {
        if provider != expected_provider {
            return api_error(
                StatusCode::BAD_REQUEST,
                &format!(
                    "目标组 worker 渠道({provider})与原账号渠道({expected_provider})不一致，拒绝续签"
                ),
            );
        }
    }
    if !reauth && req_provider.is_some_and(|p| p != provider) {
        return api_error(
            StatusCode::BAD_REQUEST,
            &format!("目标组 worker 渠道({provider})与请求的渠道不一致"),
        );
    }
    // 新建账号：Codex 沿用 codex_default_max_concurrency（默认 1），其余渠道默认 2；续签沿用原值。
    let max_concurrency = existing_max_concurrency.unwrap_or_else(|| {
        body.max_concurrency.unwrap_or_else(|| {
            if provider == "codex" {
                effective_codex_default_max_concurrency(&st)
            } else {
                2
            }
        })
    });
    if max_concurrency < 1 {
        return api_error(StatusCode::BAD_REQUEST, "max_concurrency 必须 >= 1");
    }

    // 3. 出口解析：续签时严格沿用原账号 proxy/node（铸=刷=发同 IP）；新建时按 proxy/egress/node 解析（H1 fail-closed）。
    let mut pool_sel: Option<super::egress_pool::PoolSelection> = None;
    let (proxy, node) = if reauth {
        if let Some(n) = &existing_node {
            if provider != "claude-dario" {
                return api_error(StatusCode::BAD_REQUEST, "仅 claude-dario 支持子机 OAuth 续签");
            }
            if let Err(resp) = super::nodes::check_node_target(&st, n, &group).await {
                return resp;
            }
        }
        (existing_proxy, existing_node)
    } else {
        let node = body
            .node
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let manual_proxy = body
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let explicit_pool_sel = super::egress_pool::parse_pool_selection(body.egress.as_deref());
        let egress_trimmed = body.egress.as_deref().map(str::trim).unwrap_or("");
        if let Some(n) = &node {
            if explicit_pool_sel.is_some() || manual_proxy.is_some() {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "子机上的号用子机本机 IP 直连,不能再设出口代理",
                );
            }
            if provider != "claude-dario" {
                return api_error(StatusCode::BAD_REQUEST, "仅 claude-dario 支持子机 OAuth 上号");
            }
            if let Err(resp) = super::nodes::check_node_target(&st, n, &group).await {
                return resp;
            }
        }
        if manual_proxy.is_some()
            && !egress_trimmed.is_empty()
            && !egress_trimmed.eq_ignore_ascii_case("direct")
        {
            return api_error(
                StatusCode::BAD_REQUEST,
                "手动填写代理与出口池选择不能同时使用",
            );
        }
        let proxy = if node.is_some() {
            None
        } else if let Some(raw_proxy) = manual_proxy {
            let valid = if provider == "codex" {
                match validate_codex_proxy_url(&raw_proxy) {
                    Ok(v) => v,
                    Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
                }
            } else if provider == "claude-dario" {
                match validate_proxy_url(&raw_proxy) {
                    Ok(v) => match gw_dario::normalize_dario_proxy(&v) {
                        Ok(_) => v,
                        Err(msg) => {
                            return api_error(
                                StatusCode::BAD_REQUEST,
                                &format!("claude-dario 代理无效（仅支持带 http:// 或 https:// 协议的代理）: {msg}"),
                            );
                        }
                    },
                    Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
                }
            } else {
                match validate_proxy_url(&raw_proxy) {
                    Ok(v) => v,
                    Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
                }
            };
            if provider == "codex" {
                if let Err(msg) = check_codex_proxy_unique(&st.store, &valid, None) {
                    return api_error(StatusCode::BAD_REQUEST, &msg);
                }
            }
            Some(valid)
        } else if let Some(pool_sel_res) = explicit_pool_sel {
            // 外部 gw-egress 代理池:先只校验选择串,租约在生成 authorize URL 之后才签发
            // (其后不再有会失败的步骤,避免中途 400 泄漏永久租约)。
            match pool_sel_res {
                Ok(sel) => pool_sel = Some(sel),
                Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
            }
            None
        } else {
            let mut picker = match EgressPicker::build(&st.store, body.egress.as_deref()) {
                Ok(p) => p,
                Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
            };
            match picker.next_for_provider(&provider) {
                Ok(Some(p)) => {
                    if provider == "codex" {
                        let valid = match validate_codex_proxy_url(&p) {
                            Ok(v) => v,
                            Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
                        };
                        if let Err(msg) = check_codex_proxy_unique(&st.store, &valid, None) {
                            return api_error(StatusCode::BAD_REQUEST, &msg);
                        }
                        Some(valid)
                    } else {
                        Some(p)
                    }
                }
                Ok(None) => None,
                Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
            }
        };
        (proxy, node)
    };

    // H1 fail-closed: google-plan（新建、独立续签、AGY 内置 3P 绑定/续签）解析出无专属代理时，
    // 绝不静默走宿主机/worker 直连，除非调用方显式传 allow_direct: true 确认风险。
    if provider == "google-plan"
        && proxy.is_none()
        && pool_sel.is_none()
        && body.allow_direct != Some(true)
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "Google Ultra 3P 未绑定出口代理（将走直连出口），已 fail-closed 拦截；请先配置专属代理/选择 egress_pool，或在明确知晓风险后传 allow_direct: true",
        );
    }

    // Codex fail-closed: 未绑定 HTTP(S) 代理时默认拒绝；仅在非续签且显式 allow_direct: true 时放行
    // 「直连仅刷 RT」模式（该模式换码后只能预览复制 RT，严禁直接上号落库）。
    let direct_mint_only = if provider == "codex" && proxy.is_none() && pool_sel.is_none() {
        if reauth || body.allow_direct != Some(true) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "Codex OAuth 未绑定 HTTP(S) 出口代理；请从代理池选择或填写 HTTP(S) 代理，或在明确知晓风险后勾选「直连仅刷 RT」（直连模式无法直接上号）",
            );
        }
        true
    } else {
        false
    };

    // 4. 按 provider 生成 PKCE + authorize URL
    let (verifier, state, nonce, redirect_uri, client_profile, authorize_url) =
        if provider == "google-plan" {
            let (verifier, challenge) = gw_google_plan::auth::gen_pkce();
            let state = gw_google_plan::auth::gen_state();
            let nonce = gw_google_plan::auth::gen_nonce();
            // S4: 随机临时 loopback 端口（RFC 8252 §7.3），消除静态 18472 端口聚类特征。
            let redirect_uri = gw_google_plan::auth::gen_random_redirect_uri();
            let profile_name = body
                .client_profile
                .as_deref()
                .or(existing_profile.as_deref());
            // M6.6: fail-closed 解析 client_profile，拒绝未知 profile 静默回退默认。
            let profile = match gw_google_plan::profile::ClientProfile::try_by_name(profile_name) {
                Ok(p) => p,
                Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
            };
            let force_consent = reauth || embed_on_agy;
            let url = gw_google_plan::auth::build_authorize_url(
                &profile,
                &challenge,
                &state,
                &nonce,
                &redirect_uri,
                force_consent,
            );
            (
                verifier,
                state,
                Some(nonce),
                Some(redirect_uri),
                Some(profile.id),
                url,
            )
        } else if provider == "codex" {
            let (verifier, state, redirect_uri, url) = match codex_start_oauth() {
                Ok(tuple) => tuple,
                Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
            };
            (verifier, state, None, Some(redirect_uri), None, url)
        } else {
            let (verifier, challenge) = gw_dario::oauth::gen_pkce();
            let state = gw_dario::oauth::gen_state();
            let url = gw_dario::oauth::build_authorize_url(&challenge, &state);
            (verifier, state, None, None, None, url)
        };

    // 外部 gw-egress 代理池:最后一步签发永久租约,换码与落库都用租约给的直连 URL(铸=刷=发同 IP)。
    let (proxy, egress_lease) = match pool_sel {
        Some(sel) => {
            let lease_aid = (!account_id.is_empty()).then_some(account_id.as_str());
            let acq = match acquire_from_pool_selection(&st, &sel, &provider, lease_aid).await {
                Ok(a) => a,
                Err(resp) => return resp,
            };
            if provider == "codex" {
                let check_res = validate_codex_proxy_url(&acq.proxy_url)
                    .map_err(|m| m.to_string())
                    .and_then(|valid| check_codex_proxy_unique(&st.store, &valid, None));
                if let Err(msg) = check_res {
                    release_acquired_opt(&st, Some(&acq), "oauth_codex_proxy_conflict").await;
                    return api_error(StatusCode::BAD_REQUEST, &msg);
                }
            }
            (Some(acq.proxy_url.clone()), Some(acq))
        }
        None => (proxy, None),
    };
    let codex_identity = if provider == "codex" {
        let seed_owned;
        let seed = if !account_id.is_empty() {
            account_id.as_str()
        } else {
            seed_owned = format!("codex-oauth-{state}");
            seed_owned.as_str()
        };
        let geo_tz = egress_lease
            .as_ref()
            .and_then(|l| l.geo.iana_timezone.as_deref());
        codex_prepare_identity(
            seed,
            existing_codex_extra.as_ref(),
            proxy.as_deref(),
            geo_tz,
        )
    } else {
        None
    };
    let redacted_proxy = proxy.as_deref().map(redact_proxy_url);
    let evicted = insert_pending_with_evicted(
        state.clone(),
        PendingOAuth {
            provider: provider.clone(),
            verifier,
            nonce,
            redirect_uri,
            client_profile,
            existing_dpop_key,
            codex_identity,
            direct_mint_only,
            reauth,
            embed_on_agy,
            expected_gp_rev,
            was_gp_bound,
            expected_created_at,
            proxy,
            egress_lease,
            node,
            account_id,
            group,
            max_concurrency,
            created_at: std::time::Instant::now(),
        },
    );
    spawn_release_abandoned_leases(&st, evicted, "oauth_pending_evicted");
    Json(serde_json::json!({
        "provider": provider,
        "authorize_url": authorize_url,
        "state": state,
        "expires_in_sec": OAUTH_PENDING_TTL_SECS,
        "reauth": reauth,
        "embed_on_agy": embed_on_agy,
        "direct_mint_only": direct_mint_only,
        "max_concurrency": max_concurrency,
        "proxy": redacted_proxy,
        "resolved_proxy": redacted_proxy,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct CompleteOAuthBody {
    /// start 返回的 state(会话键 + CSRF 绑定)。
    state: String,
    /// 回调页显示的串（`code`、`code#state` 或完整回调 URL `http://127.0.0.1:.../auth/callback?code=...&state=...`）。
    code: String,
    /// 为 true 时仅换码并返回 RT/凭据预览（暂存内存等 `/accounts/oauth/commit` 或 `/accounts/oauth/discard`），
    /// 不立即写入数据库；仅对新建上号生效，原位续签（`reauth`）始终直接回写。
    #[serde(default)]
    preview: Option<bool>,
}

/// `POST /accounts/oauth/complete` —— 用 code 换 token(扇给目标组 worker,走该组 egress)。
/// `preview: true`（新建）时先返回 RT 与凭据预览，由操作员决定上号或放弃；否则直接落库/原位续签 + /sync。
async fn oauth_complete(
    State(st): State<AdminState>,
    Json(body): Json<CompleteOAuthBody>,
) -> axum::response::Response {
    if body.state.trim().is_empty() || body.state.chars().any(|c| c.is_control()) {
        return api_error(StatusCode::BAD_REQUEST, "state 为空或包含非法控制字符");
    }
    let (code, pasted_state) = match gw_google_plan::auth::parse_pasted_callback(&body.code) {
        Ok(pair) => pair,
        Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
    };
    if code.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "code 为空");
    }
    // M6.7: 回调 URL 缺少 state 参数一律拒绝；google-plan 禁止用裸 code 跳过 state 核对（防 CSRF/串号），
    // 且在参数校验失败时不消费待完成会话，允许操作员粘贴完整回调 URL 重试。
    let pasted_is_url = {
        let t = body.code.trim();
        t.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))
            || t.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    };
    if pasted_is_url && pasted_state.is_none() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "回调 URL 缺少 state 参数，请粘贴浏览器地址栏中的完整回调 URL",
        );
    }
    // 回调串若自带 state（URL query 或 #state）,必须与会话 state 常量时间相等(CSRF/串号防护)。
    if let Some(ps) = &pasted_state {
        if !ct_eq(ps.as_bytes(), body.state.as_bytes()) {
            return api_error(StatusCode::BAD_REQUEST, "state 不匹配(请勿混用不同上号会话的 code)");
        }
    }
    let (taken, swept) = take_pending_for_complete(&body.state, pasted_state.is_some());
    spawn_release_abandoned_leases(&st, swept, "oauth_pending_expired");
    let pending = match taken {
        TakePendingOutcome::Taken(p) => p,
        TakePendingOutcome::MissingStateForGooglePlan => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "Google Plan 回调必须携带 state（请粘贴完整回调 URL 或 code#state，禁止使用裸 code 跳过 state 核对）",
            );
        }
        TakePendingOutcome::Missing => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "上号会话已过期或无效(超过 10 分钟或已用过),请重新发起",
            );
        }
    };
    let preview_mode = !pending.reauth && body.preview == Some(true);
    // 非预览直落模式：在发往上游前前置校验 account_id 与直连限制，绝不浪费一次性 code。
    if !pending.reauth && !preview_mode {
        if pending.direct_mint_only {
            reinsert_pending(&st, body.state.clone(), pending);
            return api_error(
                StatusCode::BAD_REQUEST,
                "直连仅刷 RT 模式不支持直接落库，请开启 preview: true 预览并复制 RT",
            );
        }
        if pending.account_id.is_empty() {
            reinsert_pending(&st, body.state.clone(), pending);
            return api_error(
                StatusCode::BAD_REQUEST,
                "未预先填写 account_id，请开启 preview: true 并在确认上号时提供 account_id",
            );
        }
    }
    // 换码前再核一次目标账号存在性与续签基线（新建且已填 account_id 须不存在，续签须存在且未漂移）。
    if pending.reauth || !pending.account_id.is_empty() {
        match (pending.reauth, st.store.get_account(&pending.account_id)) {
            (false, Ok(Some(_))) if pending.provider != "google-plan" => {
                // 非 3P 保持 main 口径(审查 Skeptic A1):code 还没换、仍然有效,
                // 保留会话(连同暂持的出口租约),绝不 destructive 销毁。
                reinsert_pending(&st, body.state.clone(), pending);
                return api_error(StatusCode::CONFLICT, "account_id 已存在(上号会话已保留,请改用其他 ID 重试)");
            }
            (false, Ok(Some(_))) => {
                release_acquired_opt(&st, pending.egress_lease.as_ref(), "oauth_account_conflict").await;
                return api_error(
                    StatusCode::CONFLICT,
                    "account_id 已存在，本次上号会话已失效，请更换 account_id 重新发起授权",
                );
            }
            (true, Ok(None)) => {
                return api_error(StatusCode::NOT_FOUND, "待续签账号已被删除");
            }
            (true, Ok(Some(row))) => {
                if pending
                    .expected_created_at
                    .is_some_and(|exp| exp != row.created_at)
                {
                    return api_error(
                        StatusCode::CONFLICT,
                        "待续签账号在续签期间已被删除重建，请重新发起授权",
                    );
                }
                let cur_extra: serde_json::Value =
                    serde_json::from_str(&row.extra).unwrap_or(serde_json::Value::Null);
                if pending.embed_on_agy {
                    let cur_gp_rev = extra_google_plan_rev(&cur_extra);
                    let cur_gp_bound = extra_has_google_plan_binding(&cur_extra);
                    if cur_gp_rev != pending.expected_gp_rev || cur_gp_bound != pending.was_gp_bound {
                        return api_error(StatusCode::CONFLICT, GP_BINDING_CHANGED_CONFLICT_MSG);
                    }
                } else if pending.provider == "google-plan" {
                    let cur_gp_rev = extra_google_plan_rev(&cur_extra);
                    if cur_gp_rev != pending.expected_gp_rev {
                        return api_error(StatusCode::CONFLICT, GP_BINDING_CHANGED_CONFLICT_MSG);
                    }
                }
                let drifted = if pending.embed_on_agy {
                    let cur_proxy = effective_google_plan_proxy(&cur_extra);
                    row.provider != "agy"
                        || row.group_name != pending.group
                        || cur_proxy != pending.proxy
                } else {
                    let cur_proxy = cur_extra
                        .get("proxy")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let cur_node = cur_extra
                        .get(gw_core::node::NODE_EXTRA_KEY)
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    row.provider != pending.provider
                        || row.group_name != pending.group
                        || cur_proxy != pending.proxy
                        || cur_node != pending.node
                };
                if drifted {
                    return api_error(
                        StatusCode::CONFLICT,
                        "待续签账号的渠道、分组或出口在续签期间已变更，本次续签会话已失效，请核对后重新发起续签",
                    );
                }
            }
            (_, Err(e)) => {
                reinsert_pending(&st, body.state.clone(), pending);
                return internal_error(e);
            }
            _ => {}
        }
    }
    // 子机号:经 hub 交给那台子机换码(子机本机 IP),不扇给 worker。
    if let Some(node) = pending.node.clone() {
        let tokens = match super::nodes::node_oauth_exchange(&st, &node, &code, &pending.verifier, &body.state).await {
            Ok(t) => t,
            Err(super::nodes::NodeExchangeError::NotDelivered(msg)) => {
                // code 没送到子机、仍然有效:保留会话,子机恢复后可直接重试。
                reinsert_pending(&st, body.state.clone(), pending);
                return api_error(StatusCode::BAD_GATEWAY, &format!("子机暂不可达,上号会话已保留,请稍后重试({msg})"));
            }
            Err(super::nodes::NodeExchangeError::Failed(status, msg)) => {
                release_acquired_opt(&st, pending.egress_lease.as_ref(), "oauth_exchange_failed").await;
                let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
                return api_error(code, &msg);
            }
        };
        let workers: Vec<gw_core::config::WorkerConfig> = if pending.reauth {
            st.workers
                .iter()
                .filter(|w| w.account_group == pending.group)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        if preview_mode {
            return build_oauth_preview_response(&st, pending, tokens, workers).await;
        }
        return finish_oauth_account(&st, pending, tokens, &workers).await;
    }
    // 扇给**目标组**的 worker(account_group 匹配)——该 worker 的 egress = 该号将来 refresh/chat
    // 同一出口 IP。绝不扇给其它组(出口会错)。
    let group_workers: Vec<&gw_core::config::WorkerConfig> =
        st.workers.iter().filter(|w| w.account_group == pending.group).collect();
    if group_workers.is_empty() {
        // 组在 start 之后丢了 worker(罕见)→ code 未递交上游,保留会话供重试(审查 Skeptic#3)。
        reinsert_pending(&st, body.state.clone(), pending);
        return api_error(
            StatusCode::BAD_GATEWAY,
            "目标组暂无 worker,上号会话已保留,请稍后重试",
        );
    }
    // 换码可能经代理 + 上游往返（google-plan 含 DPoP nonce 重试与首刷验活，worker 侧上限约 72s），用 80s 专用 client。
    let client = match reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(80))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            release_acquired_opt(&st, pending.egress_lease.as_ref(), "oauth_client_build_err").await;
            return internal_error(e);
        }
    };
    let exchange_state = if pending.provider == "google-plan" {
        let mut st_obj = serde_json::json!({
            "nonce": pending.nonce,
            "redirect_uri": pending.redirect_uri,
            "profile": pending.client_profile,
            "account_id": pending.account_id,
        });
        if pending.reauth || pending.embed_on_agy {
            if let Some(ref dk) = pending.existing_dpop_key {
                st_obj["existing_dpop_key"] = serde_json::json!(dk);
            }
        }
        st_obj.to_string()
    } else if pending.provider == "codex" {
        let mut st_obj = serde_json::json!({
            "redirect_uri": pending.redirect_uri,
            "allow_direct": pending.direct_mint_only,
        });
        if !pending.account_id.is_empty() {
            st_obj["account_id"] = serde_json::json!(pending.account_id);
        }
        if let Some(ref ident) = pending.codex_identity {
            if let Some(os) = ident.get("codex_os_type").and_then(|v| v.as_str()) {
                st_obj["codex_os_type"] = serde_json::json!(os);
            }
            st_obj["codex_identity"] = serde_json::Value::Object(ident.clone());
        }
        st_obj.to_string()
    } else {
        body.state.clone()
    };
    let payload = serde_json::json!({
        "proxy": pending.proxy,
        "code": code,
        "verifier": pending.verifier,
        "state": exchange_state,
    });
    let mut tokens: Option<serde_json::Value> = None;
    let mut first_error: Option<(u16, String)> = None;
    let mut any_responded = false; // 任一有效 worker 给了非 404 应答
    let mut any_delivered_to_upstream = false;
    let mut guard_blocked = false;
    let mut saw_404 = false;
    for w in &group_workers {
        let url = format!("http://{}/oauth/exchange", w.listen);
        let resp = match client.post(&url).json(&payload).send().await {
            Ok(r) => r,
            Err(e) => {
                if e.is_connect() {
                    tracing::debug!(listen = %w.listen, "oauth/exchange 扇出连接失败(worker 离线?): {e}");
                    continue;
                }
                tracing::warn!(listen = %w.listen, "oauth/exchange 扇出在投递后超时或中断，视为结果未决不再保留会话: {e}");
                any_delivered_to_upstream = true;
                if first_error.is_none() {
                    first_error = Some((
                        StatusCode::GATEWAY_TIMEOUT.as_u16(),
                        format!("换码请求超时或连接中断，授权码可能已被上游消费，请重新发起授权: {e}"),
                    ));
                }
                break;
            }
        };
        let status = resp.status().as_u16();
        if status == StatusCode::NOT_FOUND.as_u16() {
            saw_404 = true;
            tracing::debug!(listen = %w.listen, "oauth/exchange 返回 404，跳过并尝试下一个 worker");
            continue;
        }
        any_responded = true;
        let raw_text = match resp.text().await {
            Ok(t) => t,
            Err(e) => {
                if (200..300).contains(&status) {
                    tracing::warn!(
                        listen = %w.listen,
                        account_id = %pending.account_id,
                        provider = %pending.provider,
                        group = %pending.group,
                        reauth = pending.reauth,
                        embed_on_agy = pending.embed_on_agy,
                        status,
                        error = %e,
                        "worker /oauth/exchange 返回 2xx 但读取响应体失败，上游可能已铸造新 refresh_token"
                    );
                    any_delivered_to_upstream = true;
                    first_error = Some((
                        StatusCode::BAD_GATEWAY.as_u16(),
                        "worker 换码已返回成功状态但读取响应体失败（上游可能已签发新凭据），请核对日志后重新发起授权".to_string(),
                    ));
                    break;
                }
                String::new()
            }
        };
        let rbody = match serde_json::from_str::<serde_json::Value>(&raw_text) {
            Ok(v) => Some(v),
            Err(e) => {
                if (200..300).contains(&status) {
                    tracing::warn!(
                        listen = %w.listen,
                        account_id = %pending.account_id,
                        provider = %pending.provider,
                        group = %pending.group,
                        reauth = pending.reauth,
                        embed_on_agy = pending.embed_on_agy,
                        status,
                        body_len = raw_text.len(),
                        error = %e,
                        "worker /oauth/exchange 返回 2xx 但响应体 JSON 解析失败，上游可能已铸造新 refresh_token"
                    );
                    any_delivered_to_upstream = true;
                    first_error = Some((
                        StatusCode::BAD_GATEWAY.as_u16(),
                        "worker 换码已返回成功状态但响应体 JSON 解析失败（上游可能已签发新凭据），请核对日志后重新发起授权".to_string(),
                    ));
                    break;
                }
                None
            }
        };
        if (200..300).contains(&status) {
            tokens = rbody;
            break;
        }
        let not_submitted = rbody
            .as_ref()
            .and_then(|b| {
                b.pointer("/error/not_submitted")
                    .or_else(|| b.get("not_submitted"))
                    .and_then(|v| v.as_bool())
            })
            .unwrap_or(false);
        let is_guard_blocked = status == StatusCode::SERVICE_UNAVAILABLE.as_u16()
            && is_guard_blocked_response(rbody.as_ref(), &raw_text)
            && not_submitted;
        if first_error.is_none() {
            let msg = rbody
                .as_ref()
                .and_then(|b| b.pointer("/error/message"))
                .and_then(|m| m.as_str())
                .unwrap_or("换码失败")
                .to_string();
            first_error = Some((status, msg));
        }
        if is_guard_blocked {
            guard_blocked = true;
            break;
        } else {
            any_delivered_to_upstream = true;
            break;
        }
    }
    if tokens.is_none() && !any_responded && !any_delivered_to_upstream {
        reinsert_pending(&st, body.state.clone(), pending);
        let msg = if saw_404 {
            "目标组 worker 未挂载 OAuth 换码端点(HTTP 404),上号会话已保留,请确认 worker 配置后重试"
        } else {
            "目标组 worker 当前不可达,上号会话已保留,请稍后重试"
        };
        return api_error(StatusCode::BAD_GATEWAY, msg);
    }
    let Some(tokens) = tokens else {
        if guard_blocked && !any_delivered_to_upstream {
            reinsert_pending(&st, body.state.clone(), pending);
            if let Some((status, msg)) = first_error {
                let code = StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
                return api_error(code, &msg);
            }
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "协议守卫已拦截本次换码，上号会话已保留，请先重置守卫后重试",
            );
        }
        release_acquired_opt(&st, pending.egress_lease.as_ref(), "oauth_exchange_failed").await;
        if let Some((status, msg)) = first_error {
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            return api_error(code, &msg);
        }
        return api_error(StatusCode::BAD_GATEWAY, "换码失败");
    };
    let workers: Vec<gw_core::config::WorkerConfig> = group_workers.into_iter().cloned().collect();
    if preview_mode {
        return build_oauth_preview_response(&st, pending, tokens, workers).await;
    }
    finish_oauth_account(&st, pending, tokens, &workers).await
}

/// 将换码结果做 H4 清洗后暂存内存并返回 RT/凭据预览，等待管理员决定「确认上号」或「放弃关闭」。
async fn build_oauth_preview_response(
    st: &AdminState,
    pending: PendingOAuth,
    tokens: serde_json::Value,
    workers: Vec<gw_core::config::WorkerConfig>,
) -> axum::response::Response {
    let mut extra_map = match tokens {
        serde_json::Value::Object(m) => m,
        _ => {
            release_acquired_opt(st, pending.egress_lease.as_ref(), "oauth_preview_non_object").await;
            return internal_error("换码返回非对象");
        }
    };
    let Some(refresh_token) = extra_map
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        release_acquired_opt(st, pending.egress_lease.as_ref(), "oauth_preview_missing_rt").await;
        return internal_error("换码结果缺 refresh_token");
    };
    // H4: 剥离换码响应中任何非授权的出口代理、服务端独占租约与子机归属键。
    extra_map.retain(|k, _| {
        k.as_str() != "proxy"
            && k.as_str() != gw_core::node::NODE_EXTRA_KEY
            && !k.starts_with("egress_")
            && !gw_core::account::SERVER_MANAGED_EGRESS_EXTRA_KEYS.contains(&k.as_str())
    });

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let (can_commit, commit_block_reason) = if pending.provider == "codex" {
        if pending.direct_mint_only || pending.proxy.is_none() {
            (
                false,
                Some(
                    "直连模式仅用于刷取 RT，不可直接上号（Codex 账号必须绑定独立 HTTP(S) 代理）"
                        .to_string(),
                ),
            )
        } else if extra_map
            .get("chatgpt_account_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            (
                false,
                Some("换码结果缺少 chatgpt_account_id，无法直接上号，但仍可复制 Refresh Token".to_string()),
            )
        } else {
            (true, None)
        }
    } else {
        (true, None)
    };

    let suggested_account_id = if !pending.account_id.is_empty() {
        Some(pending.account_id.clone())
    } else {
        suggest_account_id_for_oauth(&pending.provider, &extra_map)
    };
    let auth_json = build_preview_auth_json(
        &pending.provider,
        &extra_map,
        pending.client_profile.as_deref(),
        now,
    );
    let redacted_proxy = pending.proxy.as_deref().map(redact_proxy_url);
    let egress_from_pool = pending.egress_lease.is_some();
    let credentials = serde_json::json!({
        "refresh_token": refresh_token,
        "access_token": extra_map.get("access_token").and_then(|v| v.as_str()),
        "id_token": extra_map.get("id_token").and_then(|v| v.as_str()),
        "expires_at": extra_map.get("expires_at"),
        "last_refresh": extra_map.get("last_refresh").and_then(|v| v.as_str()),
        "chatgpt_account_id": extra_map.get("chatgpt_account_id").and_then(|v| v.as_str()),
        "email": extra_map.get("email").and_then(|v| v.as_str()),
        "plan_type": extra_map.get("plan_type").and_then(|v| v.as_str()),
        "subscription_title": extra_map.get("subscription_title").and_then(|v| v.as_str()),
        "sub": extra_map.get("sub").and_then(|v| v.as_str()),
        "auth_json": auth_json,
    });

    let commit_token = gen_oauth_commit_token();
    let resp_provider = pending.provider.clone();
    let resp_group = pending.group.clone();
    let resp_account_id = pending.account_id.clone();
    let resp_max_concurrency = pending.max_concurrency;
    let resp_node = pending.node.clone();
    let resp_direct_mint_only = pending.direct_mint_only;

    let evicted = insert_commit_with_evicted(
        commit_token.clone(),
        PendingOAuthCommit {
            pending,
            extra_map,
            workers,
            can_commit,
            commit_block_reason: commit_block_reason.clone(),
            created_at: std::time::Instant::now(),
        },
    );
    spawn_release_abandoned_leases(st, evicted, "oauth_commit_evicted");

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "preview": true,
            "commit_token": commit_token,
            "expires_in_sec": OAUTH_PENDING_TTL_SECS,
            "provider": resp_provider,
            "group": resp_group,
            "account_id": resp_account_id,
            "suggested_account_id": suggested_account_id,
            "max_concurrency": resp_max_concurrency,
            "can_commit": can_commit,
            "commit_block_reason": commit_block_reason,
            "direct_mint_only": resp_direct_mint_only,
            "proxy": redacted_proxy,
            "node": resp_node,
            "egress_from_pool": egress_from_pool,
            "credentials": credentials,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub struct CommitOAuthBody {
    commit_token: String,
    /// 可在预览阶段填写或修改的最终账号 ID（留空时沿用 start 阶段填写的值）。
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    max_concurrency: Option<i64>,
}

/// `POST /accounts/oauth/commit` —— 确认将预览中的 OAuth 凭据正式上号落库 + `/sync`。
/// 参数校验或账号 ID 冲突时保留预览会话（连同暂持代理租约）供修改重试，不丢失刚刷出的 RT。
async fn oauth_commit(
    State(st): State<AdminState>,
    Json(body): Json<CommitOAuthBody>,
) -> axum::response::Response {
    let token = body.commit_token.trim().to_string();
    if token.is_empty() || token.chars().any(|c| c.is_control()) {
        return api_error(StatusCode::BAD_REQUEST, "commit_token 为空或包含非法控制字符");
    }
    let (taken, swept) = take_commit_with_evicted(&token);
    spawn_release_abandoned_leases(&st, swept, "oauth_commit_expired");
    let mut commit = match taken {
        Some(c) => c,
        None => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "预览会话已过期或已处理（超过 10 分钟或已提交/放弃），请重新发起授权",
            );
        }
    };
    if !commit.can_commit {
        let reason = commit
            .commit_block_reason
            .clone()
            .unwrap_or_else(|| "当前预览会话不支持直接上号".to_string());
        reinsert_commit(&st, token, commit);
        return api_error(StatusCode::BAD_REQUEST, &reason);
    }
    let final_account_id = body
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| commit.pending.account_id.clone());
    if let Err(msg) = validate_account_id(&final_account_id) {
        reinsert_commit(&st, token, commit);
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    let final_concurrency = body
        .max_concurrency
        .unwrap_or(commit.pending.max_concurrency);
    if final_concurrency < 1 {
        reinsert_commit(&st, token, commit);
        return api_error(StatusCode::BAD_REQUEST, "max_concurrency 必须 >= 1");
    }
    match st.store.get_account(&final_account_id) {
        Ok(Some(_)) => {
            reinsert_commit(&st, token, commit);
            return api_error(
                StatusCode::CONFLICT,
                "account_id 已存在，请修改账号 ID 后重试（凭据预览已保留）",
            );
        }
        Ok(None) => {}
        Err(e) => {
            reinsert_commit(&st, token, commit);
            return internal_error(e);
        }
    }
    if let Err(resp) = require_real_group(&st, &commit.pending.group) {
        reinsert_commit(&st, token, commit);
        return resp;
    }
    if let Some(ref n) = commit.pending.node {
        if let Err(resp) = super::nodes::check_node_target(&st, n, &commit.pending.group).await {
            reinsert_commit(&st, token, commit);
            return resp;
        }
    }
    if commit.pending.provider == "codex" {
        if let Some(ref p) = commit.pending.proxy {
            if let Err(msg) = check_codex_proxy_unique(&st.store, p, None) {
                reinsert_commit(&st, token, commit);
                return api_error(StatusCode::BAD_REQUEST, &msg);
            }
        }
    }
    // 代理池租约归属对齐：若 start 时留空 account_id 或冲突改名，使远端租约 account_id 与最终
    // account_id 不一致，则在同一 proxy_id 上原位重绑租约（校验 proxy_id 与 host:port 完全不变），
    // 确保 sync_existing 后续能正确认领且铸=刷=发同 IP。
    let needs_lease_rebind = commit
        .pending
        .egress_lease
        .as_ref()
        .is_some_and(|acq| acq.account_id.as_deref() != Some(final_account_id.as_str()));
    if needs_lease_rebind {
        let Some(client) = st.egress_pool.as_ref() else {
            reinsert_commit(&st, token, commit);
            return api_error(
                StatusCode::BAD_GATEWAY,
                "外部代理池客户端不可用，无法同步租约账号归属，请稍后重试",
            );
        };
        let old_acq = commit.pending.egress_lease.as_ref().unwrap().clone();
        if let Err(err) = client.release_lease(&old_acq.lease_id).await {
            reinsert_commit(&st, token, commit);
            return err.into_api_response();
        }
        let protocol = super::egress_pool::required_proxy_protocol(&commit.pending.provider);
        match client
            .acquire_permanent_direct(
                &commit.pending.provider,
                Some(&final_account_id),
                Some(&old_acq.proxy_id),
                protocol,
                Some(&st.store),
            )
            .await
        {
            Ok(new_acq) => {
                let same_node = new_acq.proxy_id == old_acq.proxy_id
                    && super::egress_pool::proxy_url_host_port(&new_acq.proxy_url)
                        == super::egress_pool::proxy_url_host_port(&old_acq.proxy_url);
                if !same_node {
                    release_acquired_opt(&st, Some(&new_acq), "oauth_commit_rebind_mismatch").await;
                    commit.pending.egress_lease = None;
                    commit.can_commit = false;
                    commit.commit_block_reason = Some(
                        "原代理池节点重绑账号 ID 后出口发生变化，已拒绝上号以保证同 IP 约束；您仍可复制上方 RT"
                            .to_string(),
                    );
                    reinsert_commit(&st, token, commit);
                    return api_error(
                        StatusCode::CONFLICT,
                        "原代理池节点重绑账号 ID 后出口发生变化，已拒绝上号（RT 预览已保留）",
                    );
                }
                commit.pending.proxy = Some(new_acq.proxy_url.clone());
                commit.pending.egress_lease = Some(new_acq);
            }
            Err(err) => {
                commit.pending.egress_lease = None;
                commit.can_commit = false;
                commit.commit_block_reason = Some(format!(
                    "原代理池节点重绑账号 ID 失败（{}），无法保证与换码同一出口；您仍可复制上方 RT，如需上号请重新发起授权",
                    err.message()
                ));
                reinsert_commit(&st, token, commit);
                return api_error(
                    StatusCode::CONFLICT,
                    &format!(
                        "原代理池节点重绑账号 ID 失败（{}），无法保证同出口上号（RT 预览已保留）",
                        err.message()
                    ),
                );
            }
        }
    }
    let orig_account_id = commit.pending.account_id.clone();
    let orig_concurrency = commit.pending.max_concurrency;
    commit.pending.account_id = final_account_id;
    commit.pending.max_concurrency = final_concurrency;

    let tokens_val = serde_json::Value::Object(commit.extra_map.clone());
    let mut created_in_db = false;
    let resp = finish_oauth_account_inner(
        &st,
        &commit.pending,
        commit.pending.egress_lease.as_ref(),
        tokens_val,
        &commit.workers,
        &mut created_in_db,
    )
    .await;
    if created_in_db {
        // 账号已成功落库：即便后续回读返回 500，租约也已正式归新账号所有，绝不能释放。
        return resp;
    }
    // 409 / 400 等业务冲突时保留预览与租约，让用户改 ID 或手动放弃关闭；5xx 则释放租约。
    if resp.status().is_client_error() {
        commit.pending.account_id = orig_account_id;
        commit.pending.max_concurrency = orig_concurrency;
        reinsert_commit(&st, token, commit);
    } else {
        release_acquired_opt(&st, commit.pending.egress_lease.as_ref(), "oauth_commit_failed")
            .await;
    }
    resp
}

#[derive(Debug, Deserialize)]
pub struct DiscardOAuthBody {
    #[serde(default)]
    commit_token: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

/// `POST /accounts/oauth/discard` —— 放弃待授权或待确认预览会话，立即清空内存凭据并释放暂持代理池租约。
async fn oauth_discard(
    State(st): State<AdminState>,
    Json(body): Json<DiscardOAuthBody>,
) -> axum::response::Response {
    let mut discarded = false;
    let mut to_release: Vec<String> = Vec::new();
    if let Some(token) = body
        .commit_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (found, leases) = discard_commit_with_evicted(token);
        discarded |= found;
        to_release.extend(leases);
    }
    if let Some(state) = body
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (found, leases) = discard_pending_with_evicted(state);
        discarded |= found;
        to_release.extend(leases);
    }
    for lease_id in to_release {
        super::egress_pool::release_lease_durable(&st, &lease_id, "oauth_discarded").await;
    }
    Json(serde_json::json!({ "discarded": discarded })).into_response()
}

fn is_guard_blocked_response(body: Option<&serde_json::Value>, raw_text: &str) -> bool {
    let field_matches = |ptr: &str| {
        body.and_then(|b| b.pointer(ptr))
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("guard_blocked"))
    };
    field_matches("/error/code")
        || field_matches("/error/type")
        || raw_text.to_ascii_lowercase().contains("guard_blocked")
}

/// 换码成功后的落库/原位续签:token 字段 + 出口 proxy(与换码同值)或所属子机 + 稳定身份,写库并捅 worker 同步。
async fn finish_oauth_account(
    st: &AdminState,
    mut pending: PendingOAuth,
    tokens: serde_json::Value,
    group_workers: &[gw_core::config::WorkerConfig],
) -> axum::response::Response {
    // 新建上号暂持的 gw-egress 永久租约:以账号是否实际写入 DB 为准（而非最终 HTTP 状态码），
    // 已落库即归账号所有，未落库则释放。
    let lease = pending.egress_lease.take();
    let mut created_in_db = false;
    let resp = finish_oauth_account_inner(
        st,
        &pending,
        lease.as_ref(),
        tokens,
        group_workers,
        &mut created_in_db,
    )
    .await;
    if lease.is_some() && !created_in_db {
        release_acquired_opt(st, lease.as_ref(), "oauth_finish_failed").await;
    }
    resp
}

async fn finish_oauth_account_inner(
    st: &AdminState,
    pending: &PendingOAuth,
    egress_lease: Option<&super::egress_pool::AcquiredLease>,
    tokens: serde_json::Value,
    group_workers: &[gw_core::config::WorkerConfig],
    created_in_db: &mut bool,
) -> axum::response::Response {
    let mut extra_map = match tokens {
        serde_json::Value::Object(m) => m,
        _ => return internal_error("换码返回非对象"),
    };
    if extra_map
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .is_none()
    {
        return internal_error("换码结果缺 refresh_token,拒绝落库");
    }
    // 剥离换码响应中任何非授权的出口代理、服务端独占租约与子机归属键，
    // 确保仅由主机侧 pending 会话权威写入（H4）。
    extra_map.retain(|k, _| {
        k.as_str() != "proxy"
            && k.as_str() != gw_core::node::NODE_EXTRA_KEY
            && !k.starts_with("egress_")
            && !gw_core::account::SERVER_MANAGED_EGRESS_EXTRA_KEYS.contains(&k.as_str())
    });
    extra_map.remove(gw_core::account::RT_DEAD_FP_KEY);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    // 绑定/续签 AGY 内置 3P 通道：写入 `google_plan_*` 前缀键、保留原有 AGY 凭据与
    // 已有 `google_plan_enabled` 开关，并且只重置 3P 运行态（绝不调用 AGY `/reset`）。
    if pending.embed_on_agy {
        let dk_raw = extra_map
            .get("dpop_key")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Err(msg) = validate_gp_dpop_key(dk_raw) {
            return internal_error(format!("换码结果 dpop_key 无效,拒绝写入第三方通道: {msg}"));
        }
        if extra_map
            .get("auth_issued_at")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            extra_map.insert(
                "auth_issued_at".to_string(),
                serde_json::json!(gw_google_plan::auth::format_rfc3339_z(now)),
            );
        }
        if extra_map
            .get("client_profile")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            if let Some(cp) = &pending.client_profile {
                extra_map.insert("client_profile".to_string(), serde_json::json!(cp));
            }
        }
        const EMBED_TOKEN_FIELDS: &[&str] = &[
            "access_token",
            "refresh_token",
            "expires_at",
            "dpop_key",
            "auth_issued_at",
            "client_profile",
            "email",
            "sub",
        ];
        let mut prefixed = serde_json::Map::new();
        for key in EMBED_TOKEN_FIELDS {
            if let Some(val) = extra_map.get(*key).filter(|v| !v.is_null()) {
                prefixed.insert(
                    format!("{}{key}", gw_core::account::GOOGLE_PLAN_EXTRA_PREFIX),
                    val.clone(),
                );
            }
        }
        // 写入前推进 google_plan_rev，并在 SQLite IMMEDIATE 事务内原子校验
        // expected_gp_rev 与 was_gp_bound，防止并发解绑或更新被旧会话反写复活。
        prefixed.insert(
            gw_core::account::GOOGLE_PLAN_REV_KEY.to_string(),
            serde_json::json!(uuid::Uuid::new_v4().to_string()),
        );
        return match st.store.bind_google_plan_if_rev(
            &pending.account_id,
            &pending.group,
            pending.proxy.as_deref(),
            pending.expected_created_at,
            pending.expected_gp_rev.as_deref(),
            pending.was_gp_bound,
            &prefixed,
        ) {
            Ok(GooglePlanBindOutcome::Ok) => {
                if group_workers.is_empty() {
                    poke_workers_sync(st).await;
                    poke_workers_reset_google_plan(st, &pending.account_id).await;
                } else {
                    for w in group_workers {
                        let sync_url = format!("http://{}/sync", w.listen);
                        let _ = st.http.post(&sync_url).send().await;
                        let reset_gp_url = format!(
                            "http://{}/accounts/{}/reset-google-plan",
                            w.listen, pending.account_id
                        );
                        let _ = st.http.post(&reset_gp_url).send().await;
                    }
                }
                match st.store.get_account(&pending.account_id) {
                    Ok(Some(row)) => (StatusCode::OK, Json(redacted_view(row, None))).into_response(),
                    Ok(None) => internal_error("绑定第三方通道后读取不到账号"),
                    Err(e) => internal_error(e),
                }
            }
            Ok(GooglePlanBindOutcome::NotFound) => {
                api_error(StatusCode::NOT_FOUND, "待绑定账号不存在")
            }
            Ok(GooglePlanBindOutcome::Conflict) => {
                api_error(StatusCode::CONFLICT, GP_BINDING_CHANGED_CONFLICT_MSG)
            }
            Ok(GooglePlanBindOutcome::Drifted) => api_error(
                StatusCode::CONFLICT,
                "目标账号的所属分组、3P 出口代理或账号实例在换码期间已变更，已拒绝写入，请核对后重新授权",
            ),
            Ok(GooglePlanBindOutcome::SubMismatch) => api_error(
                StatusCode::CONFLICT,
                "授权返回的 Google 账号身份(sub)与当前已绑定的 3P 账号不一致，如需换绑请先解绑第三方通道",
            ),
            Err(e) => internal_error(e),
        };
    }

    // H5: 独立 google-plan 原位续签走原子事务 reauth_google_plan_if_rev：
    // 在 SQLite IMMEDIATE 事务内复查 provider/group/proxy/created_at/rev/sub/dpop_key，
    // 绝不用旧 pending.proxy 覆盖并发改绑后的 live proxy，并推进 google_plan_rev。
    if pending.reauth && pending.provider == "google-plan" {
        let dk_raw = extra_map
            .get("dpop_key")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Err(msg) = validate_gp_dpop_key(dk_raw) {
            return internal_error(format!("换码结果 dpop_key 无效,拒绝写入独立 google-plan 续签: {msg}"));
        }
        if extra_map
            .get("auth_issued_at")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            extra_map.insert(
                "auth_issued_at".to_string(),
                serde_json::json!(gw_google_plan::auth::format_rfc3339_z(now)),
            );
        }
        if extra_map
            .get("client_profile")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            if let Some(cp) = &pending.client_profile {
                extra_map.insert("client_profile".to_string(), serde_json::json!(cp));
            }
        }
        // 严禁携带旧 proxy 覆盖库内当前代理。
        extra_map.remove("proxy");
        return match st.store.reauth_google_plan_if_rev(
            &pending.account_id,
            &pending.group,
            pending.proxy.as_deref(),
            pending.expected_created_at,
            pending.expected_gp_rev.as_deref(),
            &extra_map,
        ) {
            Ok(GooglePlanBindOutcome::Ok) => {
                if group_workers.is_empty() {
                    poke_workers_sync(st).await;
                }
                for w in group_workers {
                    let sync_url = format!("http://{}/sync", w.listen);
                    let _ = st.http.post(&sync_url).send().await;
                    let reset_url =
                        format!("http://{}/accounts/{}/reset", w.listen, pending.account_id);
                    let _ = st.http.post(&reset_url).send().await;
                }
                match st.store.get_account(&pending.account_id) {
                    Ok(Some(row)) => (StatusCode::OK, Json(redacted_view(row, None))).into_response(),
                    Ok(None) => internal_error("续签后读取不到账号"),
                    Err(e) => internal_error(e),
                }
            }
            Ok(GooglePlanBindOutcome::NotFound) => {
                api_error(StatusCode::NOT_FOUND, "待续签账号不存在")
            }
            Ok(GooglePlanBindOutcome::Conflict) => {
                api_error(StatusCode::CONFLICT, GP_BINDING_CHANGED_CONFLICT_MSG)
            }
            Ok(GooglePlanBindOutcome::Drifted) => api_error(
                StatusCode::CONFLICT,
                "待续签账号的所属分组、出口代理或账号实例在换码期间已变更，已拒绝写入，请核对后重新授权",
            ),
            Ok(GooglePlanBindOutcome::SubMismatch) => api_error(
                StatusCode::CONFLICT,
                "授权返回的 Google 账号身份(sub)与原账号不一致，拒绝覆盖",
            ),
            Err(e) => internal_error(e),
        };
    }

    if !pending.reauth {
        if let Some(acq) = egress_lease {
            acq.apply_to_extra(&mut extra_map, false, false);
        } else if let Some(p) = &pending.proxy {
            extra_map.insert("proxy".into(), serde_json::json!(p));
        }
        if let Some(n) = &pending.node {
            extra_map.insert(gw_core::node::NODE_EXTRA_KEY.into(), serde_json::json!(n));
        }
    } else {
        // 原位续签只更新凭据字段，绝不用旧 pending.proxy 覆盖并发改绑后的 live proxy 与租约（P2-07）。
        extra_map.remove("proxy");
    }
    if pending.provider == "claude-dario" {
        if !pending.reauth {
            extra_map
                .entry("device_id".to_string())
                .or_insert_with(|| serde_json::json!(uuid::Uuid::new_v4().to_string()));
            extra_map
                .entry("account_uuid".to_string())
                .or_insert_with(|| serde_json::json!(uuid::Uuid::new_v4().to_string()));
        }
        extra_map.insert(
            "granted_at".into(),
            serde_json::json!(gw_dario::format_rfc3339_z(now)),
        );
    } else if pending.provider == "google-plan" {
        let dk_raw = extra_map
            .get("dpop_key")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Err(msg) = validate_gp_dpop_key(dk_raw) {
            return internal_error(format!("换码结果 dpop_key 无效,拒绝创建 google-plan 账号: {msg}"));
        }
        extra_map
            .entry("auth_issued_at".to_string())
            .or_insert_with(|| serde_json::json!(gw_google_plan::auth::format_rfc3339_z(now)));
        if extra_map
            .get("client_profile")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            if let Some(cp) = &pending.client_profile {
                extra_map.insert("client_profile".to_string(), serde_json::json!(cp));
            }
        }
        extra_map.insert(
            gw_core::account::GOOGLE_PLAN_REV_KEY.to_string(),
            serde_json::json!(uuid::Uuid::new_v4().to_string()),
        );
    } else if pending.provider == "codex" {
        for req_key in ["access_token", "refresh_token", "id_token"] {
            if extra_map
                .get(req_key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    &format!("Codex 换码结果缺少必填字段 {req_key}，拒绝落库"),
                );
            }
        }
        if !pending.reauth {
            if pending.direct_mint_only {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "直连模式仅支持刷取 RT，Codex 上号必须绑定独立 HTTP(S) 代理",
                );
            }
            if extra_map
                .get("chatgpt_account_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "Codex 换码结果缺少 chatgpt_account_id，拒绝落库",
                );
            }
            let proxy = match extra_map
                .get("proxy")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(p) => match validate_codex_proxy_url(p) {
                    Ok(valid) => {
                        extra_map.insert("proxy".into(), serde_json::json!(valid));
                        valid
                    }
                    Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
                },
                None => {
                    return api_error(
                        StatusCode::BAD_REQUEST,
                        "Codex 账号必须配置独立 HTTP(S) 出口代理",
                    );
                }
            };
            if let Err(msg) = check_codex_proxy_unique(&st.store, &proxy, None) {
                return api_error(StatusCode::BAD_REQUEST, &msg);
            }
            extra_map
                .entry("last_refresh".to_string())
                .or_insert_with(|| serde_json::json!(gw_dario::format_rfc3339_z(now)));
            if let Some(ref ident) = pending.codex_identity {
                for (k, v) in ident {
                    extra_map.entry(k.clone()).or_insert_with(|| v.clone());
                }
            } else {
                let geo_tz = egress_lease.and_then(|l| l.geo.iana_timezone.as_deref());
                codex_freeze_new_identity(&pending.account_id, &mut extra_map, Some(&proxy), geo_tz);
            }
        } else {
            // Codex 原位续签走 SQLite IMMEDIATE 原子事务：同时复核 provider/group/proxy/created_at、
            // 同工作区用户身份（chatgpt_account_id + chatgpt_user_id + email）及 RT 唯一性，
            // 绝不覆盖既有 proxy/lease/codex_*，并在换新 RT 时自动清除 rt_dead_fp。
            extra_map
                .entry("last_refresh".to_string())
                .or_insert_with(|| serde_json::json!(gw_dario::format_rfc3339_z(now)));
            return match st.store.reauth_codex_if_unchanged(
                &pending.account_id,
                &pending.group,
                pending.proxy.as_deref(),
                pending.expected_created_at,
                &extra_map,
            ) {
                Ok(CodexReauthOutcome::Ok) => {
                    if group_workers.is_empty() {
                        poke_workers_sync(st).await;
                    }
                    for w in group_workers {
                        let sync_url = format!("http://{}/sync", w.listen);
                        let _ = st.http.post(&sync_url).send().await;
                        let reset_url =
                            format!("http://{}/accounts/{}/reset", w.listen, pending.account_id);
                        let _ = st.http.post(&reset_url).send().await;
                    }
                    match st.store.get_account(&pending.account_id) {
                        Ok(Some(row)) => {
                            (StatusCode::OK, Json(redacted_view(row, None))).into_response()
                        }
                        Ok(None) => internal_error("续签后读取不到账号"),
                        Err(e) => internal_error(e),
                    }
                }
                Ok(CodexReauthOutcome::NotFound) => {
                    api_error(StatusCode::NOT_FOUND, "待续签账号不存在")
                }
                Ok(CodexReauthOutcome::Drifted) => api_error(
                    StatusCode::CONFLICT,
                    "待续签账号的所属分组、出口代理或账号实例在换码期间已变更，已拒绝写入，请核对后重新授权",
                ),
                Ok(CodexReauthOutcome::IdentityMismatch) => api_error(
                    StatusCode::CONFLICT,
                    "授权返回的 Codex 账号身份或工作区与原账号不一致，拒绝覆盖",
                ),
                Ok(CodexReauthOutcome::DuplicateRefreshToken { owner }) => api_error(
                    StatusCode::BAD_REQUEST,
                    &format!("该 refresh_token 已被启用中的账号 `{owner}` 持有，拒绝覆盖"),
                ),
                Ok(CodexReauthOutcome::Conflict) => {
                    api_error(StatusCode::BAD_REQUEST, "原位续签凭据校验失败，拒绝写入")
                }
                Err(e) => internal_error(e),
            };
        }
    }
    // 新建普通 Kiro 号默认走 responses 端点(防漏兜底)。
    if !pending.reauth && pending.provider == "kiro" {
        gw_kiro::import::ensure_new_account_endpoint(&mut extra_map);
    }

    if pending.reauth {
        let cur_row = match st.store.get_account(&pending.account_id) {
            Ok(Some(row)) => row,
            Ok(None) => return api_error(StatusCode::NOT_FOUND, "待续签账号不存在"),
            Err(e) => return internal_error(e),
        };
        if cur_row.provider != pending.provider
            || cur_row.group_name != pending.group
            || pending
                .expected_created_at
                .is_some_and(|exp| exp != cur_row.created_at)
        {
            return api_error(
                StatusCode::CONFLICT,
                "待续签账号在续签期间已变更或被删除重建，已拒绝写入，请重新发起授权",
            );
        }
        let extra_json = match serde_json::to_string(&extra_map) {
            Ok(s) => s,
            Err(e) => return internal_error(e),
        };
        let patch = AccountPatch {
            group_name: None,
            max_concurrency: None,
            disabled: None,
            extra: Some(extra_json),
        };
        match st.store.update_account_from_admin(
            &pending.account_id,
            &patch,
            AccountExtraEdit::Merge,
        ) {
            Ok(UpdateAccountOutcome::Ok) => {
                // 同步并立即清掉运行时 invalid_refresh_token 状态
                if group_workers.is_empty() {
                    poke_workers_sync(st).await;
                }
                for w in group_workers {
                    let sync_url = format!("http://{}/sync", w.listen);
                    let _ = st.http.post(&sync_url).send().await;
                    let reset_url = format!("http://{}/accounts/{}/reset", w.listen, pending.account_id);
                    let _ = st.http.post(&reset_url).send().await;
                }
                match st.store.get_account(&pending.account_id) {
                    Ok(Some(row)) => (StatusCode::OK, Json(redacted_view(row, None))).into_response(),
                    Ok(None) => internal_error("续签后读取不到账号"),
                    Err(e) => internal_error(e),
                }
            }
            Ok(UpdateAccountOutcome::NotFound) => {
                api_error(StatusCode::NOT_FOUND, "待续签账号不存在")
            }
            Ok(UpdateAccountOutcome::DuplicateRefreshToken { owner }) => api_error(
                StatusCode::BAD_REQUEST,
                &format!("该 refresh_token 已被启用中的账号 `{owner}` 持有，拒绝覆盖"),
            ),
            Ok(_) => api_error(StatusCode::BAD_REQUEST, "原位续签合并凭据被拒绝"),
            Err(e) => account_write_error(e),
        }
    } else {
        let extra_json = match serde_json::to_string(&extra_map) {
            Ok(s) => s,
            Err(e) => return internal_error(e),
        };
        match st.store.create_account_atomic(
            &pending.account_id,
            &pending.group,
            &pending.provider,
            pending.max_concurrency,
            false,
            &extra_json,
        ) {
            Ok(CreateAccountOutcome::Created) => {
                *created_in_db = true;
                if group_workers.is_empty() {
                    poke_workers_sync(st).await;
                }
                for w in group_workers {
                    let url = format!("http://{}/sync", w.listen);
                    let _ = st.http.post(&url).send().await;
                }
                match st.store.get_account(&pending.account_id) {
                    Ok(Some(row)) => (StatusCode::CREATED, Json(redacted_view(row, None))).into_response(),
                    Ok(None) => internal_error("上号后读取不到账号"),
                    Err(e) => internal_error(e),
                }
            }
            Ok(CreateAccountOutcome::AlreadyExists) => {
                api_error(StatusCode::CONFLICT, "account_id 已存在")
            }
            Ok(CreateAccountOutcome::CodexProxyConflict { owner, proxy_key }) => api_error(
                StatusCode::BAD_REQUEST,
                &format!(
                    "出口代理 {proxy_key} 已被启用中的 Codex 账号 `{owner}` 占用，禁止多个启用中的 Codex 账号共享同一出口"
                ),
            ),
            Ok(CreateAccountOutcome::DuplicateRefreshToken { owner }) => api_error(
                StatusCode::BAD_REQUEST,
                &format!("该 Codex refresh_token 已被启用中的账号 `{owner}` 持有，禁止重复上号"),
            ),
            Err(e) => account_write_error(e),
        }
    }
}

// ── Cursor 官方登录流(PKCE + 轮询)────────────────────────────────────────────
//
// 与 dario 的 OAuth 上号是同一个形状(start 给链接 → 人肉授权 → 换凭据落库),
// 但有两处本质差异,决定了不能复用那套代码:
//
// **① 轮询是多次的。** dario 的 `complete` 拿 code 一次换完,`take_pending` 单次
// 取出即删。Cursor 是操作员点授权前上游一直回 404,前端要反复 poll —— 所以这里
// 用 `peek`(读而不删)+ 成功落库后才 `remove`。
//
// **② 不扇给 worker。** dario 必须由目标 worker 换码(它的 token 与铸造出口 IP 绑定);
// Cursor 的 `/auth/poll` 是普通 HTTPS,router 直接调即可。但**出口纪律照旧**:
// 轮询走的 proxy 必须与该号将来 refresh/chat 的 proxy 是同一个值,否则铸/发 IP 不一致
// (见 §7 防关联)。所以 start 就把 `EgressPicker` 选定的 proxy 冻在会话里,
// poll 与落库都用它。

/// 待完成的 Cursor 登录会话(进程内存,**绝不落库、绝不进日志**)。
struct PendingCursorLogin {
    /// PKCE verifier —— 秘密,只发给上游轮询端点,不回给前端。
    flow: gw_cursor::login::LoginFlow,
    /// 冻结的出口(None=直连)。轮询与落库同一个值 → 铸=刷=发同 IP。
    proxy: Option<String>,
    /// 若本次 Cursor 登录从外部 `gw-egress` 签发了永久租约，暂存于会话中，落库写入并在失败/过期时释放。
    egress_lease: Option<super::egress_pool::AcquiredLease>,
    account_id: String,
    group: String,
    max_concurrency: i64,
    priority: i64,
    created_at: std::time::Instant,
}

/// 登录窗口。比 dario 的 10 分钟略长:Cursor 登录可能要过邮箱验证码/2FA。
const CURSOR_LOGIN_TTL_SECS: u64 = 900;
const CURSOR_LOGIN_MAX: usize = 64;

fn cursor_pending() -> &'static std::sync::Mutex<
    std::collections::HashMap<String, PendingCursorLogin>,
> {
    static S: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, PendingCursorLogin>>,
    > = std::sync::OnceLock::new();
    S.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn cursor_sweep_with_evicted(
    m: &mut std::collections::HashMap<String, PendingCursorLogin>,
) -> Vec<String> {
    let mut abandoned = Vec::new();
    m.retain(|_, v| {
        let keep = v.created_at.elapsed().as_secs() < CURSOR_LOGIN_TTL_SECS;
        if !keep {
            if let Some(lease) = &v.egress_lease {
                abandoned.push(lease.lease_id.clone());
            }
        }
        keep
    });
    abandoned
}

/// 腾出一个位置:先清过期,仍达上限则淘汰最旧，并返回被淘汰会话持有的 `gw-egress` 租约 ID。
///
/// 抽成对**任意 map** 生效的函数(而不是直接操作全局表),是为了能在单测里
/// 用自己的 map 验上限行为 —— 全局表是进程级 `OnceLock`,在里面灌 64 个会话
/// 会把并发跑的其它测试的会话挤掉,那种测试互相打架排查起来极其费时(踩过)。
fn cursor_make_room_with_evicted(
    m: &mut std::collections::HashMap<String, PendingCursorLogin>,
    cap: usize,
) -> Vec<String> {
    let mut abandoned = cursor_sweep_with_evicted(m);
    while m.len() >= cap {
        let Some(oldest) = m.iter().min_by_key(|(_, v)| v.created_at).map(|(k, _)| k.clone()) else {
            break;
        };
        if let Some(evicted) = m.remove(&oldest) {
            if let Some(lease) = evicted.egress_lease {
                abandoned.push(lease.lease_id);
            }
        }
    }
    abandoned
}

#[cfg_attr(not(test), allow(dead_code))]
fn cursor_make_room(m: &mut std::collections::HashMap<String, PendingCursorLogin>, cap: usize) {
    let _ = cursor_make_room_with_evicted(m, cap);
}

#[derive(Debug, Deserialize)]
pub struct CursorLoginStartBody {
    account_id: String,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    max_concurrency: Option<i64>,
    /// 缺省 100(低优先)。cursor 是订阅号,没有 Kiro 那种档位概念。
    #[serde(default)]
    priority: Option<i64>,
    /// ""/缺省/"direct"=直连;"auto"=自动随机分配;数字=egress_pool 索引。
    #[serde(default)]
    egress: Option<String>,
}

/// `POST /accounts/cursor/login/start` —— 生成登录链接。**不发任何上游请求。**
async fn cursor_login_start(
    State(st): State<AdminState>,
    Json(body): Json<CursorLoginStartBody>,
) -> axum::response::Response {
    if let Err(msg) = validate_account_id(&body.account_id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    // 提前挡重名:别让操作员在浏览器登完了才撞 409(照 dario 的教训)。
    match st.store.get_account(&body.account_id) {
        Ok(Some(_)) => return api_error(StatusCode::CONFLICT, "account_id 已存在"),
        Ok(None) => {}
        Err(e) => return internal_error(e),
    }
    let group = body.group.as_deref().unwrap_or("").to_string();
    if let Err(resp) = require_real_group(&st, &group) {
        return resp;
    }

    let (proxy, egress_lease): (Option<String>, Option<super::egress_pool::AcquiredLease>) =
        if let Some(pool_sel_res) =
            super::egress_pool::parse_pool_selection(body.egress.as_deref())
        {
            let pool_sel = match pool_sel_res {
                Ok(sel) => sel,
                Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
            };
            let acq = match acquire_from_pool_selection(
                &st,
                &pool_sel,
                "cursor",
                Some(&body.account_id),
            )
            .await
            {
                Ok(a) => a,
                Err(resp) => return resp,
            };
            let url = acq.proxy_url.clone();
            (Some(url), Some(acq))
        } else {
            match EgressPicker::build(&st.store, body.egress.as_deref()) {
                Ok(mut p) => (p.next(), None),
                Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
            }
        };
    let flow = gw_cursor::login::start();
    let login_url = flow.login_url.clone();
    let flow_id = flow.uuid.clone();
    let evicted = {
        let mut m = cursor_pending().lock().unwrap_or_else(|e| e.into_inner());
        let mut abandoned = cursor_make_room_with_evicted(&mut m, CURSOR_LOGIN_MAX);
        if let Some(replaced) = m.insert(
            flow_id.clone(),
            PendingCursorLogin {
                flow,
                proxy,
                egress_lease,
                account_id: body.account_id,
                group,
                max_concurrency: body.max_concurrency.unwrap_or(2),
                priority: body.priority.unwrap_or(100),
                created_at: std::time::Instant::now(),
            },
        ) {
            if let Some(lease) = replaced.egress_lease {
                abandoned.push(lease.lease_id);
            }
        }
        abandoned
    };
    spawn_release_abandoned_leases(&st, evicted, "cursor_pending_evicted");
    // ⚠️ 只回 login_url 与 flow_id,**绝不回 verifier**(那是 PKCE 的秘密)。
    Json(serde_json::json!({
        "login_url": login_url,
        "flow_id": flow_id,
        "expires_in_sec": CURSOR_LOGIN_TTL_SECS,
        "poll_interval_sec": gw_cursor::login::POLL_INTERVAL_SECS,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct CursorLoginPollBody {
    flow_id: String,
}

/// `POST /accounts/cursor/login/poll` —— 问一次「授权好了吗」。
///
/// 前端按 `poll_interval_sec` 反复调。三种回应:
///   `{"status":"pending"}`  还没授权,继续问
///   `{"status":"done", ...账号行}`  已落库(201)
///   4xx/5xx  终态失败(会话已清)
async fn cursor_login_poll(
    State(st): State<AdminState>,
    Json(body): Json<CursorLoginPollBody>,
) -> axum::response::Response {
    // 读而不删:未授权时会话必须留着给下一次 poll。
    let (entry_opt, swept) = {
        let mut m = cursor_pending().lock().unwrap_or_else(|e| e.into_inner());
        let swept = cursor_sweep_with_evicted(&mut m);
        (
            m.get(&body.flow_id)
                .map(|p| (p.flow.clone(), p.proxy.clone())),
            swept,
        )
    };
    spawn_release_abandoned_leases(&st, swept, "cursor_pending_expired");
    let Some((flow, proxy)) = entry_opt else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "登录会话已过期或无效(超过 15 分钟/已完成/router 重启过),请重新发起",
        );
    };

    // 轮询必须走该号冻结的出口 —— 与将来 refresh/chat 同 IP。
    let client = match build_login_client(proxy.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            let removed = {
                let mut m = cursor_pending().lock().unwrap_or_else(|x| x.into_inner());
                m.remove(&body.flow_id)
            };
            if let Some(p) = removed {
                release_acquired_opt(&st, p.egress_lease.as_ref(), "cursor_build_client_err").await;
            }
            return internal_error(e);
        }
    };
    let outcome = match gw_cursor::login::poll_once(&client, &flow).await {
        Ok(o) => o,
        Err(e) => {
            // 上游明确拒绝(如企业策略)是终态,清掉会话并释放其租约免得泄漏。
            if e.kind == gw_core::error::UpstreamErrorKind::TokenInvalid {
                let removed = {
                    let mut m = cursor_pending().lock().unwrap_or_else(|x| x.into_inner());
                    m.remove(&body.flow_id)
                };
                if let Some(p) = removed {
                    release_acquired_opt(&st, p.egress_lease.as_ref(), "cursor_poll_rejected")
                        .await;
                }
                return api_error(StatusCode::BAD_REQUEST, &e.message);
            }
            // 网络抖动等瞬时错误:保留会话,让前端继续轮询。
            return api_error(StatusCode::BAD_GATEWAY, &e.message);
        }
    };

    let (access_token, refresh_token) = match outcome {
        gw_cursor::login::PollOutcome::Pending => {
            return Json(serde_json::json!({"status": "pending"})).into_response()
        }
        gw_cursor::login::PollOutcome::Done {
            access_token,
            refresh_token,
            ..
        } => (access_token, refresh_token),
    };

    // 拿到凭据了 —— 从这里起会话用完即弃(无论落库成败,凭据已在手,重试 poll 也拿不到第二次)。
    let Some(pending) = ({
        let mut m = cursor_pending().lock().unwrap_or_else(|e| e.into_inner());
        m.remove(&body.flow_id)
    }) else {
        return api_error(StatusCode::BAD_REQUEST, "登录会话已被并发完成");
    };

    let mut extra = serde_json::Map::new();
    extra.insert("access_token".into(), serde_json::json!(access_token));
    extra.insert("refresh_token".into(), serde_json::json!(refresh_token));
    extra.insert("priority".into(), serde_json::json!(pending.priority));
    if let Some(acq) = &pending.egress_lease {
        acq.apply_to_extra(&mut extra, false, false);
    } else if let Some(p) = &pending.proxy {
        extra.insert("proxy".into(), serde_json::json!(p));
    }
    // 记下 token 过期时刻,让 has_fresh_token 能主动续期而不是等 401(见 gw_cursor::auth)。
    if let Some(exp) = gw_cursor::auth::token_expires_at(&access_token) {
        extra.insert(
            "expires_at".into(),
            serde_json::json!(gw_cursor::auth::format_unix_utc(exp)),
        );
    }
    let extra_json = match serde_json::to_string(&extra) {
        Ok(s) => s,
        Err(e) => {
            release_acquired_opt(&st, pending.egress_lease.as_ref(), "cursor_ser_err").await;
            return internal_error(e);
        }
    };
    match st.store.create_account(
        &pending.account_id,
        &pending.group,
        "cursor",
        pending.max_concurrency,
        &extra_json,
    ) {
        Ok(true) => {
            // 主动 /sync 目标组,消除「上号后 30s 内按号操作报无人持有」的窗口。
            for w in st.workers.iter().filter(|w| w.account_group == pending.group) {
                let url = format!("http://{}/sync", w.listen);
                let _ = st.http.post(&url).send().await;
            }
            match st.store.get_account(&pending.account_id) {
                Ok(Some(row)) => {
                    let mut v = redacted_view(row, None);
                    if let Some(o) = v.as_object_mut() {
                        o.insert("status".into(), serde_json::json!("done"));
                    }
                    (StatusCode::CREATED, Json(v)).into_response()
                }
                Ok(None) => internal_error("上号后读取不到账号"),
                Err(e) => internal_error(e),
            }
        }
        Ok(false) => {
            release_acquired_opt(&st, pending.egress_lease.as_ref(), "cursor_create_conflict")
                .await;
            api_error(StatusCode::CONFLICT, "account_id 已存在")
        }
        Err(e) => {
            release_acquired_opt(&st, pending.egress_lease.as_ref(), "cursor_create_err").await;
            internal_error(e)
        }
    }
}

/// 轮询用的 HTTP client:绑定该号冻结的出口。
///
/// 不用 `st.http` —— 那是 2 秒超时的管理面客户端,而轮询要走代理打境外站点
/// (`quota_account` 就是踩了这个坑,超时被误判成「worker 离线」)。
fn build_login_client(proxy: Option<&str>) -> anyhow::Result<reqwest::Client> {
    let mut b = reqwest::Client::builder().timeout(std::time::Duration::from_secs(20));
    if let Some(url) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
        b = b.proxy(reqwest::Proxy::all(url)?);
    }
    Ok(b.build()?)
}

#[cfg(feature = "codex")]
fn parse_codex_import(
    input: &str,
    default_max_concurrency: usize,
) -> Option<Result<Vec<gw_core::account::Account>, String>> {
    gw_codex::import::looks_like_codex_import(input).then(|| {
        gw_codex::import::import_accounts_with_default_concurrency(input, default_max_concurrency)
            .map_err(|error| error.to_string())
    })
}

#[cfg(not(feature = "codex"))]
fn parse_codex_import(
    _input: &str,
    _default_max_concurrency: usize,
) -> Option<Result<Vec<gw_core::account::Account>, String>> {
    None
}

#[cfg(feature = "quick")]
fn parse_quick_import(input: &str) -> Option<Result<Vec<gw_core::account::Account>, String>> {
    gw_quick::import::looks_like_quick_import(input)
        .then(|| gw_quick::import::import_accounts(input).map_err(|error| error.to_string()))
}

#[cfg(not(feature = "quick"))]
fn parse_quick_import(_input: &str) -> Option<Result<Vec<gw_core::account::Account>, String>> {
    None
}

#[derive(Debug, Deserialize)]
pub struct ImportBody {
    /// 目标组(账号挂到哪个 worker 组);非空时必须真实存在。
    #[serde(default)]
    group_name: Option<String>,
    /// KiroManager 导出原文(字符串)。前端就是粘贴文本,单一形态,服务端解析一次。
    json: String,
    /// 批量出口代理(可选):给本批所有导入账号写 extra.proxy。空/缺省=不设。
    #[serde(default)]
    batch_proxy: Option<String>,
    /// 上号选择的出口网关:""/缺省/"direct"=直连;"auto"=自动随机分配;数字=egress_pool 索引。
    /// 显式 batch_proxy 优先于此。
    #[serde(default)]
    egress: Option<String>,
    /// Google Ultra 3P 导入解析出无专属出口(将走 worker 默认出口直连)时,须显式确认风险才放行
    /// (同 OAuth 的 `allow_direct`,H1 fail-closed;审查 S8)。
    #[serde(default)]
    allow_direct: Option<bool>,
    /// 重新导入已绑定 3P 出口的号时,是否用本次的 batch_proxy / 固定网关 / 记录内 google_plan_proxy
    /// 覆盖已有 `google_plan_proxy`。缺省不覆盖:换 3P 出口 = 换 IP,须显式要求(审查 S8)。
    #[serde(default)]
    overwrite_google_plan_proxy: Option<bool>,
}

/// 3P 导入无专属出口时的跳过原因(与 OAuth 的 fail-closed 文案同口径)。
const GP_IMPORT_DIRECT_REJECT_REASON: &str = "Google Ultra 3P 未绑定出口代理（将走直连出口），已 fail-closed 跳过；请配置 batch_proxy / google_plan_proxy / 出口选择，或在明确知晓风险后传 allow_direct: true";

#[derive(Debug, Deserialize)]
pub struct ImportApiKeysBody {
    /// 目标组;非空时必须真实存在。
    #[serde(default)]
    group_name: Option<String>,
    /// 粘贴的官方 API Key 文本(每行一个 `ksk_...`,支持空格/逗号分隔)。
    keys: String,
    /// 出口网关选择:""/缺省/"direct"=直连;"auto"=自动随机分配;数字=egress_pool 索引。
    /// **不收 raw batch_proxy**:上号统一走 egress 选择(与主导入口径一致,避免绕过
    /// egress_pool 的后门——审查 r2 Architect#3/Minimalist#2)。
    #[serde(default)]
    egress: Option<String>,
}

/// `POST /accounts/import-apikeys` —— 批量粘贴官方 Kiro API Key(`ksk_`)导入。
///
/// 切出 key 列表 → 转成字符串数组 → **复用** [`import_accounts`] 的建号/去重/合并/捅同步
/// 全流程(bare `ksk_` 字符串由 `parse_accounts_export` 映射为 apikey 账号)。订阅档位与
/// 用量由 worker 后台预热(首次同步后回填),这里不做同步探测。响应结构同 `/accounts/import`。
async fn import_apikeys(
    State(st): State<AdminState>,
    Json(body): Json<ImportApiKeysBody>,
) -> axum::response::Response {
    let keys = gw_kiro::import::split_api_keys(&body.keys);
    if keys.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "未识别到任何 API Key(每行一个 ksk_...)",
        );
    }
    let json = match serde_json::to_string(&keys) {
        Ok(s) => s,
        Err(e) => return internal_error(e),
    };
    import_accounts(
        State(st),
        Json(ImportBody {
            group_name: body.group_name,
            json,
            batch_proxy: None, // apikey 导入不走 raw proxy,统一 egress
            egress: body.egress,
            allow_direct: None,
            overwrite_google_plan_proxy: None,
        }),
    )
    .await
}

/// 取 extra 里某个非空字符串字段(trim 后)。
fn nonempty_str<'a>(
    extra: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<&'a str> {
    match extra.get(key).and_then(|v| v.as_str()).map(str::trim) {
        Some(s) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// 导入碰撞核对:两边是不是**确证不同**的真号。
///
/// 必须**同名字段对同名字段**比。老写法是「user_id 优先,否则 email」各取一个再比,
/// 一边有 user_id、另一边只有 email 时就拿 user_id 去和 email 比,必然不等 ——
/// 同一个号用新旧两份导出(老导出没带 userId)重导会被误判成碰撞整条跳过,
/// 既没合并也补不上缺失的 user_id,盲区永远消不掉(2026-10-16 查出 221 个这种号)。
///
/// 现在:userId 两边都有就只看 userId(上游稳定身份,权威);都没有才退到邮箱
/// (邮箱清洗后可能撞 ID,原邮箱不同即不同号)。对不上号的组合一律判「无法确证」,
/// 交给调用方走合并 —— 合并只补空字段、不碰 token,误判的代价远小于整条丢弃。
fn distinct_identity(
    a: &serde_json::Map<String, serde_json::Value>,
    b: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    match (nonempty_str(a, "user_id"), nonempty_str(b, "user_id")) {
        (Some(x), Some(y)) => x != y,
        (None, None) => match (nonempty_str(a, "email"), nonempty_str(b, "email")) {
            (Some(x), Some(y)) => !x.eq_ignore_ascii_case(y),
            _ => false,
        },
        _ => false,
    }
}

/// `POST /accounts/import` —— 完整导入 KiroManager 导出 JSON(智能合并)。
///
/// 智能合并(已与用户确认):新账号全字段写入;已存在账号**只补缺失字段**(machineId/
/// clientId/secret/profileArn 等身份字段),**不覆盖**服务器已 roll 的 refresh_token/
/// access_token,已有 machineId 也不覆盖(若与导入值不同则在结果里标 conflict 提示)。
///
/// 安全:响应**只回** account_id + 动作,绝不回显任何 token/secret。
async fn import_accounts(
    State(st): State<AdminState>,
    Json(body): Json<ImportBody>,
) -> axum::response::Response {
    // 目标组校验(防幽灵分组:typo 的账号永不被任何 worker 服务)。
    let group = body.group_name.as_deref().unwrap_or("");
    if let Err(resp) = require_real_group(&st, group) {
        return resp;
    }

    struct UnifiedImportRow {
        account_id: String,
        explicit_account_id: bool,
        auth_issued_at_explicit: bool,
        provider: &'static str,
        max_concurrency: i64,
        has_machine_id: bool,
        is_google_plan_embed: bool,
        extra: serde_json::Map<String, serde_json::Value>,
    }

    let codex_default_conc = effective_codex_default_max_concurrency(&st) as usize;
    if looks_like_kilo_import_payload(&body.json) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "检测到 Kilo 凭据（kilo_rt_* / kilo_sub）：批量导入不支持 Kilo，请使用「Kilo Device Code 登录」弹窗的「粘贴已有 Kilo RT + DPoP JSON」入口并绑定独立出口代理",
        );
    }
    let quick_import = parse_quick_import(&body.json);
    let codex_import = parse_codex_import(&body.json, codex_default_conc);
    let google_plan_import = parse_google_plan_import(&body.json);
    let imported: Vec<UnifiedImportRow> = if let Some(rows) = quick_import {
        match rows {
            Ok(rows) => rows
                .into_iter()
                .map(|account| UnifiedImportRow {
                    account_id: account.account_id,
                    explicit_account_id: false,
                    auth_issued_at_explicit: false,
                    provider: "quick",
                    max_concurrency: i64::from(account.max_concurrency),
                    has_machine_id: false,
                    is_google_plan_embed: false,
                    extra: account.extra.into_iter().collect(),
                })
                .collect(),
            Err(message) => return api_error(StatusCode::BAD_REQUEST, &message),
        }
    } else if let Some(rows) = codex_import {
        match rows {
            Ok(rows) => rows
                .into_iter()
                .map(|account| UnifiedImportRow {
                    account_id: account.account_id,
                    explicit_account_id: false,
                    auth_issued_at_explicit: false,
                    provider: "codex",
                    max_concurrency: i64::from(account.max_concurrency),
                    has_machine_id: false,
                    is_google_plan_embed: false,
                    extra: account.extra.into_iter().collect(),
                })
                .collect(),
            Err(message) => return api_error(StatusCode::BAD_REQUEST, &message),
        }
    } else if let Some(rows) = google_plan_import {
        match rows {
            Ok(rows) => rows
                .into_iter()
                .map(|r| UnifiedImportRow {
                    account_id: r.account_id,
                    explicit_account_id: r.explicit_account_id,
                    auth_issued_at_explicit: r.auth_issued_at_explicit,
                    provider: "agy",
                    max_concurrency: r.max_concurrency,
                    has_machine_id: false,
                    is_google_plan_embed: true,
                    extra: r.extra,
                })
                .collect(),
            Err(message) => return api_error(StatusCode::BAD_REQUEST, &message),
        }
    } else if gw_agy::import::looks_like_agy_text(&body.json) {
        match gw_agy::import::parse_agy_text(&body.json) {
            Ok(rows) => rows
                .into_iter()
                .map(|r| UnifiedImportRow {
                    account_id: r.account_id,
                    explicit_account_id: false,
                    auth_issued_at_explicit: false,
                    provider: "agy",
                    max_concurrency: r.max_concurrency,
                    has_machine_id: false,
                    is_google_plan_embed: false,
                    extra: r.extra,
                })
                .collect(),
            Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
        }
    } else {
        // 宽松解析:容忍从富文本/网页复制粘贴带入的非标准空白(nbsp 等),否则 serde
        // 严格解析会直接报错(用户粘贴上号工具原文常踩此坑)。
        let root: serde_json::Value = match gw_kiro::import::parse_import_json(&body.json) {
            Ok(v) => v,
            Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
        };

        if gw_agy::import::looks_like_agy_export(&root) {
            match gw_agy::import::parse_agy_export(&root) {
                Ok(rows) => rows
                    .into_iter()
                    .map(|r| UnifiedImportRow {
                        account_id: r.account_id,
                        explicit_account_id: false,
                        auth_issued_at_explicit: false,
                        provider: "agy",
                        max_concurrency: r.max_concurrency,
                        has_machine_id: false,
                        is_google_plan_embed: false,
                        extra: r.extra,
                    })
                    .collect(),
                Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
            }
        } else {
            match gw_kiro::import::parse_accounts_export(&root) {
                Ok(rows) => rows
                    .into_iter()
                    .map(|r| {
                        let has_machine_id = r.has_machine_id();
                        UnifiedImportRow {
                            account_id: r.account_id,
                            explicit_account_id: false,
                            auth_issued_at_explicit: false,
                            provider: "kiro",
                            max_concurrency: 2,
                            has_machine_id,
                            is_google_plan_embed: false,
                            extra: r.extra,
                        }
                    })
                    .collect(),
                Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
            }
        }
    };

    let has_google_plan_embed = imported.iter().any(|r| r.is_google_plan_embed);
    if has_google_plan_embed && !group.is_empty() {
        if let Err(resp) = require_agy_group_google_plan_embedded(&st, group, true).await {
            return resp;
        }
    }

    // 批量代理写入边界校验一次(非空则必须合法,fail-closed),归一为 trim 后的值。
    let batch_proxy: Option<String> = match body.batch_proxy.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => match validate_proxy_url(s) {
            Ok(valid) => Some(valid),
            Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
        },
        _ => None,
    };

    // 上号选择的出口网关(外部 gw-egress 的 `pool:<proxy_id>` / `pool:auto` 或传统直连/自动随机分配/选定网关，H1 fail-closed);
    // 批量手动代理 batch_proxy 与代理池选择互斥，避免代理池选择被静默忽略。
    // 已存在号合并不动宿主 AGY proxy，但显式固定网关会作用到 3P 合并的 google_plan_proxy。
    let pool_selection = match super::egress_pool::parse_pool_selection(body.egress.as_deref()) {
        Some(Ok(sel)) => {
            if batch_proxy.is_some() {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "batch_proxy 与 pool: 代理池选择不能同时使用",
                );
            }
            if st.egress_pool.is_none() {
                return super::egress_pool::EgressPoolError::NotConfigured.into_api_response();
            }
            Some(sel)
        }
        Some(Err(msg)) => return api_error(StatusCode::BAD_REQUEST, &msg),
        None => None,
    };
    // 显式 batch_proxy 优先(合并时也总是先用它),此时不构造出口选择器:即使 auto 空池也不影响导入。
    let mut egress_picker = if pool_selection.is_some() || batch_proxy.is_some() {
        EgressPicker::Direct
    } else {
        match EgressPicker::build(&st.store, body.egress.as_deref()) {
            Ok(p) => p,
            Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
        }
    };
    let explicit_egress_proxy: Option<String> = egress_picker.fixed_url().map(str::to_string);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum GooglePlanMatchSource {
        ExplicitId,
        SubIndex,
        EmailIndex,
        DerivedId,
    }

    let mut created = 0u32;
    let mut merged = 0u32;
    // duplicate:库里已有这个号,且导入文件里没有任何能补的新字段 = 纯重复上号。
    // 以前它和「非法 ID / 派生耗尽」一起算 skipped,面板上看着像"没导进去",
    // 每天重复上号的人分不出哪些是真出问题了(2026-10-16 用户反馈)。
    let mut duplicate = 0u32;
    let mut skipped = 0u32;
    let mut items = Vec::new();

    // user_id → account_id 索引；Codex 账号按「已校验上游身份的精确 stable_account_id > (workspace, email) > 活跃 refresh_token」
    // 顺序解析既有行；AGY 内置 3P 导入按组内 google_plan_sub / email 索引去重合并。
    let push_unique = |list: &mut Vec<String>, id: String| {
        if !list.contains(&id) {
            list.push(id);
        }
    };
    let google_plan_identity_conflict =
        |imp_extra: &serde_json::Map<String, serde_json::Value>,
         existing_extra: &serde_json::Map<String, serde_json::Value>|
         -> Option<&'static str> {
            if let (Some(a), Some(b)) = (
                nonempty_str(imp_extra, "google_plan_sub"),
                nonempty_str(existing_extra, "google_plan_sub"),
            ) {
                if a != b {
                    return Some("目标账号已绑定不同 Google sub，拒绝覆盖");
                }
            }
            if let (Some(a), Some(b)) = (
                nonempty_str(imp_extra, "google_plan_email"),
                nonempty_str(existing_extra, "google_plan_email")
                    .or_else(|| nonempty_str(existing_extra, "email")),
            ) {
                if !a.eq_ignore_ascii_case(b) {
                    return Some("目标账号邮箱与导入 3P 邮箱不一致，拒绝覆盖");
                }
            }
            None
        };

    let mut existing_extras: std::collections::HashMap<
        String,
        serde_json::Map<String, serde_json::Value>,
    > = std::collections::HashMap::new();
    let mut uid_index: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut codex_workspace_user_index: std::collections::HashMap<(String, String), String> =
        std::collections::HashMap::new();
    let mut codex_rt_index: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut agy_sub_index: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut agy_email_index: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut reset_google_plan_ids: Vec<String> = Vec::new();
    let mut codex_occupied_hosts: std::collections::HashMap<String, String> =
        match st.store.list_accounts() {
            Ok(rows) => {
                if has_google_plan_embed
                    && !group.is_empty()
                    && rows
                        .iter()
                        .any(|r| r.group_name == group && r.provider != "agy")
                {
                    return api_error(
                        StatusCode::BAD_REQUEST,
                        "Google Ultra 3P 凭据必须导入到 AGY 分组",
                    );
                }
                let owners = enabled_codex_proxy_owners(&rows, None);
                for row in rows {
                    let e: serde_json::Map<String, serde_json::Value> =
                        serde_json::from_str(&row.extra).unwrap_or_default();
                    if let Some(uid) = nonempty_str(&e, "user_id") {
                        uid_index.insert(uid.to_string(), row.account_id.clone());
                    }
                    if row.provider == "codex" {
                        if let (Some(cid), Some(email)) = (
                            nonempty_str(&e, "chatgpt_account_id"),
                            nonempty_str(&e, "email"),
                        ) {
                            codex_workspace_user_index
                                .entry((cid.to_string(), email.to_ascii_lowercase()))
                                .or_insert_with(|| row.account_id.clone());
                        }
                        if !row.disabled {
                            if let Some(rt) = nonempty_str(&e, "refresh_token") {
                                codex_rt_index
                                    .entry(rt.to_string())
                                    .or_insert_with(|| row.account_id.clone());
                            }
                        }
                    }
                    if row.provider == "agy" && row.group_name == group {
                        if let Some(sub) = nonempty_str(&e, "google_plan_sub") {
                            push_unique(
                                agy_sub_index.entry(sub.to_string()).or_default(),
                                row.account_id.clone(),
                            );
                        }
                        if let Some(em) = nonempty_str(&e, "email") {
                            push_unique(
                                agy_email_index.entry(em.to_ascii_lowercase()).or_default(),
                                row.account_id.clone(),
                            );
                        }
                        if let Some(em) = nonempty_str(&e, "google_plan_email") {
                            push_unique(
                                agy_email_index.entry(em.to_ascii_lowercase()).or_default(),
                                row.account_id.clone(),
                            );
                        }
                    }
                    existing_extras.insert(row.account_id.clone(), e);
                }
                owners
            }
            Err(e) => return internal_error(e),
        };

    let mut deferred_release_leases: Vec<(String, &'static str)> = Vec::new();
    for mut imp in imported {
        // 服务端独占租约字段不允许经导入载荷伪造写入。
        for managed_key in gw_core::account::SERVER_MANAGED_EGRESS_EXTRA_KEYS {
            imp.extra.remove(*managed_key);
        }
        // account_id 已由 import 清洗;再校验一次防御。
        if validate_account_id(&imp.account_id).is_err() {
            skipped += 1;
            items.push(serde_json::json!({
                "account_id": imp.account_id, "action": "skipped", "reason": "非法 account_id"
            }));
            continue;
        }
        if pool_selection.is_some()
            && nonempty_str(&imp.extra, gw_core::node::NODE_EXTRA_KEY).is_some()
        {
            skipped += 1;
            items.push(serde_json::json!({
                "account_id": imp.account_id,
                "action": "skipped",
                "reason": "子机上的号用子机本机 IP 直连，不能与代理池选择同时使用"
            }));
            continue;
        }
        let has_mid = imp.has_machine_id;
        let mut target_id = imp.account_id.clone();
        // 孪生标记:写进 extra.twin_of,worker 侧据此借源号的 token 链自愈。
        // **只用于同一上游账号的第二条链**,不同上游账号派生新 ID 时必须留空。
        let mut twin_of: Option<String> = None;
        // 派生来源:凡是因同邮箱撞 ID 而改了 ID 的,都记下原 ID 供导入结果对账
        //(与 twin_of 不同,它不影响运行时行为)。
        let mut derived_from: Option<String> = None;
        // 这个真号(按 user_id / AGY 3P sub+email 或 Codex 精确稳定 ID / (workspace, email) / 活跃 refresh_token)
        // 已经在库里了 —— 直接定位既有行走合并，放在邮箱派生之前避免同邮箱重复派生。
        let mut gp_match_source = if imp.explicit_account_id {
            GooglePlanMatchSource::ExplicitId
        } else {
            GooglePlanMatchSource::DerivedId
        };
        if imp.is_google_plan_embed && !imp.explicit_account_id {
            if let Some(sub) = nonempty_str(&imp.extra, "google_plan_sub") {
                if let Some(candidates) = agy_sub_index.get(sub) {
                    if candidates.len() > 1 {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": imp.account_id,
                            "action": "skipped",
                            "reason": "组内存在多个同 Google sub 的 AGY 账号，请在 JSON 中显式指定 account_id"
                        }));
                        continue;
                    }
                    if let Some(only) = candidates.first() {
                        target_id = only.clone();
                        gp_match_source = GooglePlanMatchSource::SubIndex;
                    }
                }
            }
            if gp_match_source == GooglePlanMatchSource::DerivedId {
                if let Some(em) = nonempty_str(&imp.extra, "google_plan_email") {
                    if let Some(candidates) = agy_email_index.get(&em.to_ascii_lowercase()) {
                        if candidates.len() > 1 {
                            skipped += 1;
                            items.push(serde_json::json!({
                                "account_id": imp.account_id,
                                "action": "skipped",
                                "reason": "组内存在多个同邮箱 AGY 账号，请在 JSON 中显式指定 account_id"
                            }));
                            continue;
                        }
                        if let Some(only) = candidates.first() {
                            target_id = only.clone();
                            gp_match_source = GooglePlanMatchSource::EmailIndex;
                        }
                    }
                }
            }
        }
        if !imp.is_google_plan_embed {
            if let Some(uid) = nonempty_str(&imp.extra, "user_id") {
                if let Some(known) = uid_index.get(uid) {
                    target_id = known.clone();
                }
            }
        }
        if imp.provider == "codex" {
            target_id = resolve_codex_import_target_id(
                &imp.account_id,
                &imp.extra,
                &existing_extras,
                &codex_workspace_user_index,
                &codex_rt_index,
            );
        }
        let mut existing = match st.store.get_account(&target_id) {
            Ok(v) => v,
            Err(e) => return internal_error(e),
        };
        if imp.is_google_plan_embed {
            match gp_match_source {
                GooglePlanMatchSource::ExplicitId
                | GooglePlanMatchSource::SubIndex
                | GooglePlanMatchSource::EmailIndex => {
                    if let Some(row) = &existing {
                        let conflict_reason: Option<String> = if row.provider != "agy" {
                            Some(match gp_match_source {
                                GooglePlanMatchSource::ExplicitId => {
                                    "显式指定的 account_id 不是 AGY 账号，拒绝写入 3P 凭据"
                                        .to_string()
                                }
                                GooglePlanMatchSource::SubIndex => {
                                    "Google sub 命中的账号不是 AGY 账号，拒绝写入 3P 凭据"
                                        .to_string()
                                }
                                GooglePlanMatchSource::EmailIndex => {
                                    "邮箱命中的账号不是 AGY 账号，拒绝写入 3P 凭据".to_string()
                                }
                                GooglePlanMatchSource::DerivedId => unreachable!(),
                            })
                        } else if row.group_name != group {
                            Some(format!(
                                "显式或索引命中的 account_id 属于分组 {}，与当前导入分组 {} 不一致",
                                row.group_name, group
                            ))
                        } else {
                            let existing_extra: serde_json::Map<String, serde_json::Value> =
                                serde_json::from_str(&row.extra).unwrap_or_default();
                            google_plan_identity_conflict(&imp.extra, &existing_extra)
                                .map(str::to_string)
                        };
                        if let Some(reason) = conflict_reason {
                            skipped += 1;
                            items.push(serde_json::json!({
                                "account_id": target_id,
                                "action": "skipped",
                                "reason": reason
                            }));
                            continue;
                        }
                    }
                }
                GooglePlanMatchSource::DerivedId => {
                    // 未显式指定 account_id 且 sub/email 索引均未命中时：
                    // 若派生 ID 命中跨组账号、非 AGY 账号、身份冲突账号，或无匹配 sub/email/RT 的已有 AGY 账号
                    // （例如缺少 email/sub 的历史 AGY 账号），绝不盲目覆盖合并，而是派生 -2..-99 创建独立纯 3P 账号。
                    let needs_derived_suffix = existing.as_ref().is_some_and(|row| {
                        if row.provider != "agy" || row.group_name != group {
                            return true;
                        }
                        let existing_extra: serde_json::Map<String, serde_json::Value> =
                            serde_json::from_str(&row.extra).unwrap_or_default();
                        if google_plan_identity_conflict(&imp.extra, &existing_extra).is_some() {
                            return true;
                        }
                        let same_sub = matches!(
                            (
                                nonempty_str(&imp.extra, "google_plan_sub"),
                                nonempty_str(&existing_extra, "google_plan_sub"),
                            ),
                            (Some(a), Some(b)) if a == b
                        );
                        let same_email = matches!(
                            (
                                nonempty_str(&imp.extra, "google_plan_email"),
                                nonempty_str(&existing_extra, "google_plan_email")
                                    .or_else(|| nonempty_str(&existing_extra, "email")),
                            ),
                            (Some(a), Some(b)) if a.eq_ignore_ascii_case(b)
                        );
                        let same_gp_rt = matches!(
                            (
                                nonempty_str(&imp.extra, "google_plan_refresh_token"),
                                nonempty_str(&existing_extra, "google_plan_refresh_token"),
                            ),
                            (Some(a), Some(b)) if a == b
                        );
                        !(same_sub || same_email || same_gp_rt)
                    });
                    if needs_derived_suffix {
                        let mut found = None;
                        for n in 2..=99u32 {
                            let cand = format!("{}-{}", imp.account_id, n);
                            if validate_account_id(&cand).is_err() {
                                break;
                            }
                            match st.store.get_account(&cand) {
                                Ok(None) => {
                                    found = Some(cand);
                                    break;
                                }
                                Ok(Some(_)) => continue,
                                Err(e) => return internal_error(e),
                            }
                        }
                        match found {
                            Some(cand) => {
                                derived_from = Some(imp.account_id.clone());
                                target_id = cand;
                                existing = None;
                            }
                            None => {
                                skipped += 1;
                                items.push(serde_json::json!({
                                    "account_id": imp.account_id, "action": "skipped",
                                    "reason": "同邮箱多真号派生 ID 耗尽(-2..-99 全占用)"
                                }));
                                continue;
                            }
                        }
                    }
                }
            }
        }
        // 同邮箱多真号:邮箱派生的 account_id 相同,若走智能合并,第二个号的
        // refresh_token 会被「token 字段合并不覆盖」规则静默丢掉 —— 第二个号永远上不了;
        // 若走下面的碰撞防护,则被整条跳过 —— 同样上不了。两种情况都要先派生新 ID
        //(`base-2`/`-3`…)按新号全字段写入,不进合并路径。
        //
        // 两条确证判据,都**不能**用 RT 不同代替:RT 不同还可能是「同号的旧导出」
        //(服务器已轮换,导出里的是死 RT)——那种情况派生新号只会多个带死 RT 的垃圾号。
        //
        // 1. `user_id` 不同(2026-10-16 实案):userId 是上游稳定身份,不同即确证是**两个
        //    不同的上游账号**。同一个 gmail 分别用 Google 和 GitHub 登录 Kiro 就是这样 ——
        //    邮箱一样、userId 不一样,是号商口中的「两个账号」。这种**不设 twin_of**:
        //    两个号各有各的 token 链,借链(twin_resync)会让两行共用一个真号的凭据,
        //    等于两个出口跑同一个上游账号,正是反关联要避免的。
        // 2. `client_id` 不同(2026-09-07 实案):同一邮箱下的不同 IdC 注册
        //    (profileArn/clientId 不同)。这种**设 twin_of**,保留原有的借链自愈。
        //
        // 判据 1 优先:userId 能对上就不看 client_id,避免同一个真号换了 IdC 客户端
        // 注册被误判成两个号。两边都缺 userId 时才退到判据 2。
        if let Some(row) = &existing {
            let existing_extra: serde_json::Map<String, serde_json::Value> =
                serde_json::from_str(&row.extra).unwrap_or_default();
            // 只在两边都有 userId 时比:一边缺(老导出没带 userId)不能当成不同号。
            let distinct_upstream = if imp.provider == "codex" {
                codex_upstream_identity_mismatch(&imp.extra, &existing_extra)
            } else {
                distinct_identity(&imp.extra, &existing_extra)
            };
            let same_upstream_new_chain = !distinct_upstream
                && match (
                    nonempty_str(&imp.extra, "client_id"),
                    nonempty_str(&existing_extra, "client_id"),
                ) {
                    (Some(a), Some(b)) => a != b,
                    _ => false,
                };
            if distinct_upstream || same_upstream_new_chain {
                let mut found = None;
                for n in 2..=99u32 {
                    let cand = format!("{}-{}", imp.account_id, n);
                    if validate_account_id(&cand).is_err() {
                        break;
                    }
                    match st.store.get_account(&cand) {
                        Ok(None) => {
                            found = Some(cand);
                            break;
                        }
                        Ok(Some(_)) => continue,
                        Err(e) => return internal_error(e),
                    }
                }
                match found {
                    Some(cand) => {
                        // 只有「同一上游账号的另一条链」才记 twin_of(允许借链自愈);
                        // 不同上游账号各自独立,记了反而会互相串凭据。
                        if same_upstream_new_chain {
                            twin_of = Some(imp.account_id.clone());
                        }
                        derived_from = Some(imp.account_id.clone());
                        target_id = cand;
                        existing = None; // 落入新号创建路径
                    }
                    None => {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": imp.account_id, "action": "skipped",
                            "reason": "同邮箱多真号派生 ID 耗尽(-2..-99 全占用)"
                        }));
                        continue;
                    }
                }
            }
        }
        let Some(row) = existing else {
            // 新账号(含孪生派生):全字段写入(含 token)。create_account 是 INSERT OR IGNORE,
            // 返回 false = 并发下别人刚插了同 id(竞态)→ 当 skipped,不谎报 created。
            // 批量代理:操作员显式意图,写进新账号 extra.proxy(已校验归一)。
            let mut new_extra = imp.extra.clone();
            if imp.is_google_plan_embed {
                // 新建纯 3P Ultra 账号（无 AGY RT）：显式标记 AGY 通道关闭、3P 通道开启并初始化修订号。
                new_extra
                    .entry("google_plan_enabled".to_string())
                    .or_insert_with(|| serde_json::json!(true));
                new_extra
                    .entry("agy_disabled".to_string())
                    .or_insert_with(|| serde_json::json!(true));
                new_extra.insert(
                    gw_core::account::GOOGLE_PLAN_REV_KEY.to_string(),
                    serde_json::json!(uuid::Uuid::new_v4().to_string()),
                );
            }
            // 孪生号:记下源号 ID,供 worker 侧 RT 失效时借链自愈(twin_resync)。
            if let Some(src) = &twin_of {
                new_extra.insert("twin_of".into(), serde_json::json!(src));
            }
            let mut row_acquired_lease: Option<super::egress_pool::AcquiredLease> = None;
            let mut codex_tz_from_egress = false;
            let embedded_primary_proxy = new_extra
                .get("proxy")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if pool_selection.is_some() && embedded_primary_proxy.is_some() {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id,
                    "action": "skipped",
                    "reason": "导入记录自带代理与所选代理池节点冲突，请清空记录代理或改选直连"
                }));
                continue;
            }
            if let Some(bp) = &batch_proxy {
                new_extra.insert("proxy".into(), serde_json::json!(bp));
                if imp.is_google_plan_embed {
                    new_extra.insert("google_plan_proxy".into(), serde_json::json!(bp));
                }
            } else if let Some(embedded_p) = embedded_primary_proxy {
                // 导入包自带按号独立代理(如 sub2api proxy_key):校验归一后原样保留
                match validate_proxy_url(&embedded_p) {
                    Ok(valid) => {
                        new_extra.insert("proxy".into(), serde_json::json!(valid));
                    }
                    Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
                }
            } else if imp.is_google_plan_embed
                && new_extra
                    .get("google_plan_proxy")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
            {
                // 纯 3P 导入已自带 google_plan_proxy：跳过 egress_picker / 代理池，避免向 extra.proxy 写入无用的池代理。
            } else if let Some(pool_sel) = &pool_selection {
                let lease_provider = if imp.is_google_plan_embed {
                    "google-plan"
                } else {
                    imp.provider
                };
                match acquire_from_pool_selection_err(
                    &st,
                    pool_sel,
                    lease_provider,
                    Some(&target_id),
                )
                .await
                {
                    Ok(acq) => {
                        acq.apply_to_extra(&mut new_extra, imp.is_google_plan_embed, false);
                        if imp.provider == "codex" {
                            if let Some(tz) = acq
                                .geo
                                .iana_timezone
                                .as_deref()
                                .map(str::trim)
                                .filter(|t| gw_core::envnorm::valid_timezone(t))
                            {
                                new_extra.insert("codex_timezone".into(), serde_json::json!(tz));
                                codex_tz_from_egress = true;
                            }
                        }
                        row_acquired_lease = Some(acq);
                    }
                    Err(err) => {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": target_id, "action": "skipped", "reason": err.message()
                        }));
                        continue;
                    }
                }
            } else {
                match egress_picker.next_for_provider(imp.provider) {
                    Ok(Some(url)) => {
                        new_extra.insert("proxy".into(), serde_json::json!(url));
                    }
                    Ok(None) => {}
                    Err(msg) => {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": target_id, "action": "skipped", "reason": msg
                        }));
                        continue;
                    }
                }
            }
            let mut committed = false;
            let fatal_resp: Option<axum::response::Response> = 'commit: {
                new_extra.remove(gw_core::account::RT_DEAD_FP_KEY);
                let mut codex_host_key: Option<String> = None;
                if imp.provider == "codex" {
                    if let Err(msg) = validate_and_normalize_codex_client_mode(&mut new_extra, true) {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": target_id, "action": "skipped", "reason": msg
                        }));
                        break 'commit None;
                    }
                    let Some(raw_proxy) = new_extra
                        .get("proxy")
                        .and_then(|value| value.as_str())
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    else {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": target_id, "action": "skipped",
                            "reason": "Codex 账号必须配置代理(批量代理 > 记录代理 > 自动分配)"
                        }));
                        break 'commit None;
                    };
                    let valid_proxy = match validate_codex_proxy_url(raw_proxy) {
                        Ok(v) => v,
                        Err(msg) => {
                            skipped += 1;
                            items.push(serde_json::json!({
                                "account_id": target_id, "action": "skipped", "reason": msg
                            }));
                            break 'commit None;
                        }
                    };
                    new_extra.insert("proxy".into(), serde_json::json!(valid_proxy));
                    if !codex_tz_from_egress {
                        align_codex_import_timezone(&mut new_extra, &imp.extra, &valid_proxy, &target_id);
                    }
                    let Some(key) = proxy_host_port_key(&valid_proxy) else {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": target_id, "action": "skipped",
                            "reason": "Codex 账号代理缺少合法的 host:port"
                        }));
                        break 'commit None;
                    };
                    if let Some(owner) = codex_occupied_hosts.get(&key) {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": target_id, "action": "skipped",
                            "reason": format!(
                                "出口代理 {key} 已被启用中的 Codex 账号 `{owner}` 占用，禁止共享同一出口"
                            )
                        }));
                        break 'commit None;
                    }
                    codex_host_key = Some(key);
                }
                // H1 fail-closed(同 OAuth,审查 S8):新建 3P 号解析不出任何出口代理 → 须显式 allow_direct,
                // 否则跳过,绝不静默走 worker 默认出口。
                if imp.is_google_plan_embed
                    && body.allow_direct != Some(true)
                    && effective_google_plan_proxy(&serde_json::Value::Object(new_extra.clone()))
                        .is_none()
                {
                    skipped += 1;
                    items.push(serde_json::json!({
                        "account_id": target_id, "action": "skipped",
                        "reason": GP_IMPORT_DIRECT_REJECT_REASON
                    }));
                    break 'commit None;
                }
                if imp.provider == "agy" {
                    let agy_disabled = extra_agy_channel_disabled(&serde_json::Value::Object(
                        new_extra.clone(),
                    ));
                    let host_p = new_extra.get("proxy").and_then(|v| v.as_str());
                    let gp_p = new_extra.get("google_plan_proxy").and_then(|v| v.as_str());
                    if let Err(reason) = gw_core::account::validate_google_plan_proxy_alignment(
                        agy_disabled,
                        host_p,
                        gp_p,
                    ) {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": target_id, "action": "skipped",
                            "reason": reason
                        }));
                        break 'commit None;
                    }
                }
                if let Err(reason) = validate_kiro_cli39_extra(&target_id, imp.provider, &new_extra) {
                    skipped += 1;
                    items.push(serde_json::json!({
                        "account_id": target_id, "action": "skipped", "reason": reason
                    }));
                    break 'commit None;
                }
                let extra_json = match serde_json::to_string(&new_extra) {
                    Ok(s) => s,
                    Err(e) => break 'commit Some(internal_error(e)),
                };
                match st.store.create_account_atomic(
                    &target_id,
                    group,
                    imp.provider,
                    imp.max_concurrency,
                    false,
                    &extra_json,
                ) {
                    Ok(CreateAccountOutcome::Created) => {
                        committed = true;
                        created += 1;
                        existing_extras.insert(target_id.clone(), new_extra.clone());
                        if let Some(key) = codex_host_key {
                            codex_occupied_hosts.insert(key, target_id.clone());
                        }
                        // 同一份文件里同一个真号出现两次(导出工具偶发)时,第二条要能认出来。
                        if let Some(uid) = nonempty_str(&imp.extra, "user_id") {
                            uid_index.insert(uid.to_string(), target_id.clone());
                        }
                        if imp.provider == "codex" {
                            if let (Some(cid), Some(email)) = (
                                nonempty_str(&imp.extra, "chatgpt_account_id"),
                                nonempty_str(&imp.extra, "email"),
                            ) {
                                codex_workspace_user_index.insert(
                                    (cid.to_string(), email.to_ascii_lowercase()),
                                    target_id.clone(),
                                );
                            }
                            if let Some(rt) = nonempty_str(&imp.extra, "refresh_token") {
                                codex_rt_index.insert(rt.to_string(), target_id.clone());
                            }
                        }
                        if imp.is_google_plan_embed {
                            if let Some(sub) = nonempty_str(&imp.extra, "google_plan_sub") {
                                push_unique(
                                    agy_sub_index.entry(sub.to_string()).or_default(),
                                    target_id.clone(),
                                );
                            }
                            if let Some(em) = nonempty_str(&imp.extra, "google_plan_email") {
                                push_unique(
                                    agy_email_index.entry(em.to_ascii_lowercase()).or_default(),
                                    target_id.clone(),
                                );
                            }
                        }
                        let mut item = serde_json::json!({
                            "account_id": target_id, "action": "created", "has_machine_id": has_mid,
                            "twin_of": twin_of, "derived_from": derived_from
                        });
                        if imp.is_google_plan_embed {
                            if let Some(obj) = item.as_object_mut() {
                                obj.insert("import_lane".into(), serde_json::json!("google-plan"));
                            }
                        }
                        items.push(item);
                    }
                    Ok(CreateAccountOutcome::AlreadyExists) => {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": target_id, "action": "skipped", "reason": "并发已存在"
                        }));
                    }
                    Ok(CreateAccountOutcome::CodexProxyConflict { owner, proxy_key }) => {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": target_id, "action": "skipped",
                            "reason": format!(
                                "出口代理 {proxy_key} 已被启用中的 Codex 账号 `{owner}` 占用，禁止共享同一出口"
                            )
                        }));
                    }
                    Ok(CreateAccountOutcome::DuplicateRefreshToken { owner }) => {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": target_id, "action": "skipped",
                            "reason": format!(
                                "该 Codex refresh_token 已被启用中的账号 `{owner}` 持有，禁止重复上号"
                            )
                        }));
                    }
                    Err(e) if gw_store::is_kiro_proxy_conflict(&e) => {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": target_id, "action": "skipped", "reason": KIRO_PROXY_IN_USE
                        }));
                    }
                    Err(e) => break 'commit Some(internal_error(e)),
                }
                None
            };
            if !committed {
                release_acquired_opt(&st, row_acquired_lease.as_ref(), "import_account_rollback")
                    .await;
            }
            if let Some(resp) = fatal_resp {
                return resp;
            }
            continue;
        };

        if imp.provider == "codex" && account_proxy(&row.extra).is_none() {
            skipped += 1;
            items.push(serde_json::json!({
                "account_id": target_id, "action": "skipped",
                "reason": "现有 Codex 账号没有代理，请先配置代理后再导入"
            }));
            continue;
        }

        // 已存在账号:智能合并。
        let existing_extra: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&row.extra).unwrap_or_default();

        // Google Ultra 3P 凭据导入合并到已有 AGY 账号：在 SQLite IMMEDIATE 事务内原子校验
        // provider/group/rev/sub/email，更新 `google_plan_*` 凭据（支持首次绑定与 7 天续签），
        // 绝不碰 AGY 自身的 refresh_token/access_token/agy_disabled/proxy，且尊重运维手动关掉的 google_plan_enabled。
        if imp.is_google_plan_embed {
            let expected_rev = existing_extra
                .get(gw_core::account::GOOGLE_PLAN_REV_KEY)
                .and_then(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                });
            // M3: 在 SQLite IMMEDIATE 事务内同时校验 expected_proxy 与 expected_created_at（防 ABA 与代理漂移）。
            let expected_proxy = effective_google_plan_proxy(&serde_json::Value::Object(
                existing_extra.clone(),
            ));
            let overwrite_gp_proxy = body.overwrite_google_plan_proxy == Some(true);
            let old_gp_proxy = nonempty_str(&existing_extra, "google_plan_proxy");
            let gp_proxy_writable = old_gp_proxy.is_none() || overwrite_gp_proxy;
            // H1 fail-closed(同 OAuth,审查 S8):合并后 3P 仍无任何出口代理且不会向代理池签发 → 须显式 allow_direct。
            if pool_selection.is_none() {
                let proxy_candidate = batch_proxy
                    .as_deref()
                    .or(explicit_egress_proxy.as_deref())
                    .or_else(|| nonempty_str(&imp.extra, "google_plan_proxy"));
                if expected_proxy.is_none()
                    && proxy_candidate.is_none()
                    && body.allow_direct != Some(true)
                {
                    skipped += 1;
                    items.push(serde_json::json!({
                        "account_id": target_id, "action": "skipped",
                        "reason": GP_IMPORT_DIRECT_REJECT_REASON
                    }));
                    continue;
                }
            }
            let old_gp_lease_id = nonempty_str(
                &existing_extra,
                super::egress_pool::EXTRA_GP_EGRESS_LEASE_ID,
            )
            .map(str::to_string);
            let mut gp_merge_lease: Option<super::egress_pool::AcquiredLease> = None;
            let mut gp_incoming = imp.extra.clone();
            if batch_proxy.is_none() && explicit_egress_proxy.is_none() && gp_proxy_writable {
                if let Some(pool_sel) = &pool_selection {
                    match acquire_from_pool_selection_err(
                        &st,
                        pool_sel,
                        "google-plan",
                        Some(&target_id),
                    )
                    .await
                    {
                        Ok(acq) => {
                            acq.apply_to_extra(&mut gp_incoming, true, false);
                            gp_merge_lease = Some(acq);
                        }
                        Err(err) => {
                            skipped += 1;
                            items.push(serde_json::json!({
                                "account_id": target_id, "action": "skipped",
                                "reason": err.message()
                            }));
                            continue;
                        }
                    }
                }
            }
            let gp_override_proxy = gp_merge_lease
                .as_ref()
                .map(|a| a.proxy_url.as_str())
                .or(batch_proxy.as_deref())
                .or(explicit_egress_proxy.as_deref());
            let proxy_candidate = gp_override_proxy
                .or_else(|| nonempty_str(&gp_incoming, "google_plan_proxy"));
            if expected_proxy.is_none()
                && proxy_candidate.is_none()
                && body.allow_direct != Some(true)
            {
                release_acquired_opt(
                    &st,
                    gp_merge_lease.as_ref(),
                    "import_gp_merge_direct_blocked",
                )
                .await;
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped",
                    "reason": GP_IMPORT_DIRECT_REJECT_REASON
                }));
                continue;
            }
            match st.store.merge_google_plan_import_if_rev_checked(
                &target_id,
                group,
                expected_proxy.as_deref(),
                Some(row.created_at),
                expected_rev.as_deref(),
                &gp_incoming,
                gp_override_proxy,
                imp.auth_issued_at_explicit,
                overwrite_gp_proxy,
            ) {
                Ok(gw_store::GooglePlanImportMergeOutcome::Merged { credentials_rotated }) => {
                    merged += 1;
                    if credentials_rotated {
                        reset_google_plan_ids.push(target_id.clone());
                    }
                    let effective_written_gp_proxy = gp_override_proxy
                        .or_else(|| nonempty_str(&gp_incoming, "google_plan_proxy"));
                    if gp_proxy_writable {
                        if let Some(old_lid) = old_gp_lease_id.as_deref() {
                            let replaced = gp_merge_lease
                                .as_ref()
                                .is_some_and(|a| a.lease_id != old_lid)
                                || (gp_merge_lease.is_none()
                                    && effective_written_gp_proxy
                                        .is_some_and(|p| old_gp_proxy != Some(p)));
                            if replaced {
                                deferred_release_leases.push((
                                    old_lid.to_string(),
                                    "import_gp_merge_proxy_changed",
                                ));
                            }
                        }
                    }
                    if let Some(sub) = nonempty_str(&imp.extra, "google_plan_sub") {
                        push_unique(
                            agy_sub_index.entry(sub.to_string()).or_default(),
                            target_id.clone(),
                        );
                    }
                    if let Some(em) = nonempty_str(&imp.extra, "google_plan_email") {
                        push_unique(
                            agy_email_index.entry(em.to_ascii_lowercase()).or_default(),
                            target_id.clone(),
                        );
                    }
                    items.push(serde_json::json!({
                        "account_id": target_id, "action": "merged",
                        "machine_id_conflict": false,
                        "import_lane": "google-plan"
                    }));
                }
                Ok(gw_store::GooglePlanImportMergeOutcome::Duplicate) => {
                    release_acquired_opt(&st, gp_merge_lease.as_ref(), "import_gp_merge_duplicate")
                        .await;
                    duplicate += 1;
                    items.push(serde_json::json!({
                        "account_id": target_id, "action": "duplicate",
                        "machine_id_conflict": false
                    }));
                }
                Ok(gw_store::GooglePlanImportMergeOutcome::NotFound) => {
                    release_acquired_opt(&st, gp_merge_lease.as_ref(), "import_gp_merge_not_found")
                        .await;
                    skipped += 1;
                    items.push(serde_json::json!({
                        "account_id": target_id, "action": "skipped",
                        "reason": "目标账号在导入期间已被删除"
                    }));
                }
                Ok(gw_store::GooglePlanImportMergeOutcome::Conflict(reason)) => {
                    release_acquired_opt(&st, gp_merge_lease.as_ref(), "import_gp_merge_conflict")
                        .await;
                    skipped += 1;
                    items.push(serde_json::json!({
                        "account_id": target_id, "action": "skipped",
                        "reason": reason
                    }));
                }
                Err(e) => {
                    release_acquired_opt(&st, gp_merge_lease.as_ref(), "import_gp_merge_error")
                        .await;
                    return internal_error(e);
                }
            }
            continue;
        }

        // 碰撞防护(审查 H1)已前移:上面的 `distinct_identity` 确证是两个不同真号时,
        // 已经派生新 ID 走创建路径了(老写法是整条跳过,等于把号丢掉)。能走到这里的
        // 一定是「同一个号」或「无法确证」,合并只补空字段、不碰 token,是安全兜底。
        debug_assert!(
            !distinct_identity(&imp.extra, &existing_extra),
            "确证不同的真号不应落到合并路径"
        );

        // delta 只放"现账号缺失/空"的 key → 已有字段天然不覆盖。**token 字段(refresh_token/
        // access_token/expires_at)在合并时一律跳过**:服务器拥有并轮换它们,导出里的是旧值,
        // 既消除"用旧 token 覆盖刚 roll 的新 token"竞态(审查 H3),也兑现"不回退 server token"。
        const MERGE_SKIP_TOKEN_FIELDS: [&str; 3] = ["refresh_token", "access_token", "expires_at"];
        // 区号三兄弟是**耦合字段**:`region` 与 `api_region` 由 import 的 insert_region_split
        // 写成同一个值,而 chat 读 `api_region > region`、配额/模型目录只读 `region`。
        // 「只补缺失字段」这条规则对耦合字段不成立:现账号已有 `region=eu-central-1` 而缺
        // `api_region` 时(线上 75 个号就是这个形态,都是早于 api_region 的老号),导入一份
        // 服务区算出 us-east-1 的 JSON → region 因已有而不覆盖、api_region 被补成 us-east-1
        // → **chat 打美国、配额打欧洲**,两边分家且没有任何报错。
        // 做法:现账号已有非空 `region` 时,不单独补 api_region —— 它的正确值恒等于 region,
        // 而 chat 的回落链已经能得到同一个值。要改区号请走 PATCH(extra_merge 整组改)。
        let existing_region_pinned = matches!(
            existing_extra.get("region"),
            Some(v) if v.as_str().is_some_and(|s| !s.trim().is_empty())
        );
        let mut delta = serde_json::Map::new();
        let mut machine_id_conflict = false;
        for (k, v) in &imp.extra {
            if MERGE_SKIP_TOKEN_FIELDS.contains(&k.as_str()) {
                continue; // token 仅创建时写,合并不碰。
            }
            if k == gw_kiro::ENDPOINT_KEY {
                // 端点只对**新建**号生效:判重命中已有号时一律不动它的 kiro_endpoint
                // (导入侧给新建号补的默认 responses 不得顺着「只补缺失字段」灌进老号)。
                continue;
            }
            if k == "api_region" && existing_region_pinned {
                continue; // 见上:不让耦合字段单边落地。
            }
            let present_nonempty = matches!(
                existing_extra.get(k),
                Some(ev) if ev.as_str() != Some("")
            );
            if present_nonempty {
                if k == "machine_id" && existing_extra.get(k) != Some(v) {
                    machine_id_conflict = true; // 已有不同设备指纹,不覆盖,仅提示。
                }
            } else {
                delta.insert(k.clone(), v.clone());
            }
        }
        // 批量代理:操作员显式意图,合并时直接设(可覆盖旧 proxy;让"仅设代理"也算有效合并)。
        let mut codex_merge_proxy_key: Option<String> = None;
        if let Some(bp) = &batch_proxy {
            if imp.provider == "codex" || row.provider == "codex" {
                let valid_bp = match validate_codex_proxy_url(bp) {
                    Ok(v) => v,
                    Err(msg) => {
                        skipped += 1;
                        items.push(serde_json::json!({
                            "account_id": target_id, "action": "skipped", "reason": msg
                        }));
                        continue;
                    }
                };
                if !row.disabled {
                    if let Some(key) = proxy_host_port_key(&valid_bp) {
                        if let Some(owner) = codex_occupied_hosts
                            .get(&key)
                            .filter(|o| o.as_str() != target_id.as_str())
                        {
                            skipped += 1;
                            items.push(serde_json::json!({
                                "account_id": target_id, "action": "skipped",
                                "reason": format!(
                                    "出口代理 {key} 已被启用中的 Codex 账号 `{owner}` 占用，禁止共享同一出口"
                                )
                            }));
                            continue;
                        }
                        codex_merge_proxy_key = Some(key);
                    }
                }
                delta.insert("proxy".into(), serde_json::json!(valid_bp));
            } else {
                delta.insert("proxy".into(), serde_json::json!(bp));
            }
        }
        // 回归(R4 P2 #11): 已有 Codex 账号缺失 `codex_timezone`（或为空）时重新导入 `auth.json`，
        // 不能把 `import.rs` 先行生成的美国默认时区直接落到 JP/SG/EU 代理账号上；按最终合并代理对齐时区。
        delta.remove(gw_core::account::RT_DEAD_FP_KEY);
        if imp.provider == "codex" || row.provider == "codex" {
            if let Err(msg) = validate_and_normalize_codex_client_mode(&mut delta, false) {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped", "reason": msg
                }));
                continue;
            }
            align_codex_merge_timezone(&mut delta, &existing_extra, &imp.extra, &target_id);
        }
        if delta.is_empty() {
            duplicate += 1;
            items.push(serde_json::json!({
                "account_id": target_id, "action": "duplicate",
                "machine_id_conflict": machine_id_conflict
            }));
            continue;
        }
        let mut effective_kiro_extra = existing_extra.clone();
        for (key, value) in &delta {
            effective_kiro_extra.insert(key.clone(), value.clone());
        }
        // 导入只在本次 delta **真的改了 kiro_endpoint** 时才校验 ksk_ 的 legacy 端点;
        // 存量 legacy 字段不得挡住与端点无关的导入更新。
        let kiro_endpoint_changed = effective_kiro_extra.get(gw_kiro::ENDPOINT_KEY)
            != existing_extra.get(gw_kiro::ENDPOINT_KEY);
        if kiro_endpoint_changed {
            if let Err(reason) =
                validate_kiro_cli39_extra(&target_id, &row.provider, &effective_kiro_extra)
            {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped",
                    "reason": format!("{reason};若该号存有 legacy 端点,请在**同一请求**里把它置空,例如 {{\"kiro_endpoint\": \"\"}}")
                }));
                continue;
            }
        }
        let delta_json = match serde_json::to_string(&delta) {
            Ok(s) => s,
            Err(e) => return internal_error(e),
        };
        // 统一走 `update_account_admin_atomic(..., Merge)`：在 SQLite IMMEDIATE 事务内原子校验
        // 子机互斥、Codex 代理唯一性、AGY 双轨出口对齐(P2-H9)，并在 batch_proxy 覆盖代理池租约时清理旧租约元数据且登记 outbox。
        let patch = AccountPatch {
            group_name: None,
            max_concurrency: None,
            disabled: None,
            extra: Some(delta_json),
        };
        let opts = EgressAdminUpdateOptions {
            enqueue_outbox: true,
            ..Default::default()
        };
        match st.store.update_account_admin_atomic(
            &target_id,
            &patch,
            Some(AccountExtraEdit::Merge),
            false,
            &opts,
        ) {
            Ok((UpdateAccountOutcome::Ok, lease_diff)) => {
                merged += 1;
                if let Some(key) = codex_merge_proxy_key {
                    codex_occupied_hosts.retain(|_, owner| owner != &target_id);
                    codex_occupied_hosts.insert(key, target_id.clone());
                }
                if let Some(lid) = lease_diff.released_primary_lease_id {
                    deferred_release_leases.push((lid, "import_merge_primary_proxy_changed"));
                }
                if let Some(lid) = lease_diff.released_gp_lease_id {
                    deferred_release_leases.push((lid, "import_merge_gp_proxy_changed"));
                }
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "merged",
                    "machine_id_conflict": machine_id_conflict
                }));
            }
            Ok((UpdateAccountOutcome::ProxyAlignmentConflict(reason), _)) => {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped",
                    "reason": reason
                }));
            }
            Ok((UpdateAccountOutcome::NotFound, _)) => {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped",
                    "reason": "目标账号在导入期间已被删除"
                }));
            }
            Ok((UpdateAccountOutcome::NodeLocked, _)) => {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped",
                    "reason": "子机号不可修改代理或归属子机"
                }));
            }
            Ok((UpdateAccountOutcome::CredentialDrop { field }, _)) => {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped",
                    "reason": format!("拒绝丢弃凭据字段 {field}")
                }));
            }
            Ok((UpdateAccountOutcome::CrossOwner { .. }, _)) => {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped",
                    "reason": "分组归属冲突"
                }));
            }
            Ok((UpdateAccountOutcome::CodexProxyConflict { owner, proxy_key }, _)) => {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped",
                    "reason": format!("出口代理 {proxy_key} 已被启用中的 Codex 账号 `{owner}` 占用")
                }));
            }
            Ok((UpdateAccountOutcome::DuplicateRefreshToken { owner }, _)) => {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped",
                    "reason": format!("refresh_token 已被账号 `{owner}` 持有")
                }));
            }
            Ok((UpdateAccountOutcome::InvalidCodexProxy { reason }, _)) => {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped",
                    "reason": reason
                }));
            }
            Ok((UpdateAccountOutcome::LeaseConflict, _)) => {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped",
                    "reason": "账号在导入期间发生并发代理变更，请重试"
                }));
            }
            Err(e) if gw_store::is_kiro_proxy_conflict(&e) => {
                skipped += 1;
                items.push(serde_json::json!({
                    "account_id": target_id, "action": "skipped", "reason": KIRO_PROXY_IN_USE
                }));
            }
            Err(e) => return internal_error(e),
        }
    }

    // 导入落库后先 best-effort 捅所有 worker 立即同步账号集，再释放被替换的旧租约（H5），
    // 消除"导入后 30s 内按号操作报『没有 worker 持有该账号』"及旧出口未切出即被回收的窗口。
    if created + merged > 0 {
        poke_workers_sync(&st).await;
        for id in &reset_google_plan_ids {
            poke_workers_reset_google_plan(&st, id).await;
        }
    }
    for (lid, ctx) in deferred_release_leases {
        release_lease_id_opt(&st, Some(&lid), ctx).await;
    }

    Json(serde_json::json!({
        "created": created, "merged": merged, "duplicate": duplicate,
        "skipped": skipped, "items": items
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct RebalanceEgressBody {
    /// true(默认):只给当前**无**出口代理的账号分配池 URL(不打扰已固定专属代理/google_plan_proxy/已在池内的号);
    /// false:重铺非 3P 账号到池（3P/独立 google-plan 账号默认受保护不切换出口 IP，除非显式传 `include_google_plan: true`），
    /// 必须同时显式确认 `confirm_reassign_all: true`。
    #[serde(default = "default_only_unassigned")]
    only_unassigned: bool,
    /// M3: `only_unassigned=false` 时是否显式允许重铺已绑定 3P / 独立 `google-plan` 账号的出口 IP（默认 false 保护不切换）。
    #[serde(default)]
    include_google_plan: bool,
    /// `only_unassigned=false` 时必须为 true,防止重试或误调用再次更换所有号的出口 IP。
    #[serde(default)]
    confirm_reassign_all: bool,
}
fn default_only_unassigned() -> bool {
    true
}

/// Codex 导入时若原始载荷未自带代理（如 `auth.json`），或操作员经 `batch_proxy` 改派了不同出口，
/// 在最终代理落定后按出口代理区域线索重算 `codex_timezone`，避免 `import.rs` 先行冻结美国默认时区
/// 导致与后续分配的 JP/SG/EU 代理地域失配。
#[cfg(feature = "codex")]
fn align_codex_import_timezone(
    new_extra: &mut serde_json::Map<String, serde_json::Value>,
    original_extra: &serde_json::Map<String, serde_json::Value>,
    valid_proxy: &str,
    target_id: &str,
) {
    let proxy_changed_or_assigned =
        nonempty_str(original_extra, "proxy").is_none_or(|orig| orig != valid_proxy);
    if proxy_changed_or_assigned {
        let tz = gw_codex::identity::timezone_for_proxy_hint(Some(valid_proxy), target_id);
        new_extra.insert("codex_timezone".into(), serde_json::json!(tz));
    }
}

#[cfg(not(feature = "codex"))]
fn align_codex_import_timezone(
    _new_extra: &mut serde_json::Map<String, serde_json::Value>,
    _original_extra: &serde_json::Map<String, serde_json::Value>,
    _valid_proxy: &str,
    _target_id: &str,
) {
}

/// 已有 Codex 账号合并导入时的时区对齐：
/// 若库中原账号缺失 `codex_timezone`（或为空），按最终生效代理（`delta.proxy` 优先，其次 `existing_extra.proxy`）
/// 重算 `delta["codex_timezone"]`，防止 `auth.json` 导入路径先行冻结的美国默认时区错配非美代理。
/// 库中原账号已有非空 `codex_timezone` 时不覆盖。
#[cfg(feature = "codex")]
fn align_codex_merge_timezone(
    delta: &mut serde_json::Map<String, serde_json::Value>,
    existing_extra: &serde_json::Map<String, serde_json::Value>,
    original_extra: &serde_json::Map<String, serde_json::Value>,
    target_id: &str,
) {
    if nonempty_str(existing_extra, "codex_timezone").is_some() {
        return;
    }
    let final_proxy = nonempty_str(delta, "proxy")
        .or_else(|| nonempty_str(existing_extra, "proxy"))
        .map(str::to_owned);
    if let Some(proxy) = final_proxy {
        align_codex_import_timezone(delta, original_extra, &proxy, target_id);
    }
}

#[cfg(not(feature = "codex"))]
fn align_codex_merge_timezone(
    _delta: &mut serde_json::Map<String, serde_json::Value>,
    _existing_extra: &serde_json::Map<String, serde_json::Value>,
    _original_extra: &serde_json::Map<String, serde_json::Value>,
    _target_id: &str,
) {
}

/// Codex 上游身份冲突判定：除 `distinct_identity`（`user_id` 或忽略大小写的 `email` 不一致）外，
/// 若两边均带 `chatgpt_account_id` 且不一致，也判定为不同上游账号。
fn codex_upstream_identity_mismatch(
    incoming: &serde_json::Map<String, serde_json::Value>,
    existing: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    if distinct_identity(incoming, existing) {
        return true;
    }
    match (
        nonempty_str(incoming, "chatgpt_account_id"),
        nonempty_str(existing, "chatgpt_account_id"),
    ) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

/// Codex 导入目标 `account_id` 解析：
/// 1. 精确 `stable_account_id`（`imp_id`）已存在且其上游身份与本次导入一致 → 直接命中；
///    若上游身份不一致（如 `alex+qa@example.com` 与 `alex-qa@example.com` 清洗后 slug 碰撞），
///    绝不盲目接受精确 ID，必须继续查询 `(chatgpt_account_id, email_lower)` 索引；
/// 2. 按 `(chatgpt_account_id, email_lower)` 命中已有记录（含已派生 `-2` 后缀的成员或旧单导行）；
/// 3. 按活跃 `refresh_token` 命中（防止同一旋转 RT 落成两条记录）；
/// 4. 均未命中 → 返回 `imp_id`（若与既有不同用户撞名，后续由派生逻辑分配 `-2`）。
fn resolve_codex_import_target_id(
    imp_id: &str,
    imp_extra: &serde_json::Map<String, serde_json::Value>,
    existing_extras: &std::collections::HashMap<
        String,
        serde_json::Map<String, serde_json::Value>,
    >,
    workspace_user_index: &std::collections::HashMap<(String, String), String>,
    rt_index: &std::collections::HashMap<String, String>,
) -> String {
    if let Some(existing_extra) = existing_extras.get(imp_id) {
        if !codex_upstream_identity_mismatch(imp_extra, existing_extra) {
            return imp_id.to_string();
        }
    }
    if let (Some(cid), Some(email)) = (
        nonempty_str(imp_extra, "chatgpt_account_id"),
        nonempty_str(imp_extra, "email"),
    ) {
        if let Some(known) = workspace_user_index.get(&(cid.to_string(), email.to_ascii_lowercase()))
        {
            return known.clone();
        }
    }
    if let Some(rt) = nonempty_str(imp_extra, "refresh_token") {
        if let Some(known) = rt_index.get(rt) {
            return known.clone();
        }
    }
    imp_id.to_string()
}

fn row_is_google_plan_bound(row: &AccountRow) -> bool {
    if row.provider == "google-plan" {
        return true;
    }
    if row.provider == "agy" {
        if let Ok(extra) = serde_json::from_str::<serde_json::Value>(&row.extra) {
            return extra_has_google_plan_binding(&extra)
                || account_google_plan_proxy(&row.extra).is_some();
        }
    }
    false
}

struct RebalancePlan {
    updates: Vec<(String, String)>,
    skipped_codex_collision: u32,
    skipped_kiro_collision: u32,
    skipped_google_plan: u32,
    counts: Vec<(String, usize)>,
}

/// 先完整计算并校验最终出口分配计划（不写库）：
/// - 对已占池内合法出口的启用中 Codex 账号优先原地锚定，防止缩池全量重铺时 A 抢占 B 的旧出口、
///   B 被跳过留原出口而造成双号撞车；若池内对应出口 URL 的用户名/密码/scheme 发生轮换，
///   在保持原 `host:port` 归属不变的同时产出 URL 更新；
/// - M3 保护：`only_unassigned=true` 时视 `google_plan_proxy` 为已分配代理；
///   `only_unassigned=false` 时除非 `include_google_plan=true`，否则跳过已绑定 3P / 独立 `google-plan` 账号；
/// - 对全量启用中 Codex 账号做最终 `host:port` 唯一性二次断言，存在任何冲突即整单拒绝。
#[cfg(test)]
fn plan_rebalance_egress(
    rows: &[gw_core::store::AccountRow],
    pool: &[String],
    only_unassigned: bool,
) -> Result<RebalancePlan, String> {
    let mut assigner =
        EgressAssigner::from_pool_with_seed(pool.to_vec(), 7).expect("测试池不能为空");
    plan_rebalance_egress_with_options(rows, pool, &mut assigner, only_unassigned, false)
}

fn plan_rebalance_egress_with_options(
    rows: &[gw_core::store::AccountRow],
    pool: &[String],
    assigner: &mut EgressAssigner,
    only_unassigned: bool,
    include_google_plan: bool,
) -> Result<RebalancePlan, String> {
    let mut pool_codex_keys: std::collections::HashMap<String, &String> =
        std::collections::HashMap::new();
    for u in pool {
        if validate_codex_proxy_url(u).is_ok() {
            if let Some(k) = proxy_host_port_key(u) {
                pool_codex_keys.entry(k).or_insert(u);
            }
        }
    }

    // 记录所有**未移动**或**已锚定**启用中 Codex 账号的最终归属 `host:port -> account_id`。
    let mut final_codex_owners: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut anchored_codex: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut updates: Vec<(String, String)> = Vec::new();
    let mut planned_map: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    for row in rows {
        if row.disabled || row.provider != "codex" {
            continue;
        }
        let cur_proxy = account_proxy(&row.extra);
        let cur_key = cur_proxy.as_deref().and_then(proxy_host_port_key);
        if row_node(&row.extra).is_some() || row_has_managed_egress_lease(&row.extra) {
            if let Some(k) = cur_key {
                final_codex_owners
                    .entry(k)
                    .or_insert_with(|| row.account_id.clone());
            }
            continue;
        }
        if only_unassigned {
            if let Some(k) = cur_key {
                final_codex_owners
                    .entry(k)
                    .or_insert_with(|| row.account_id.clone());
            }
        } else if let Some(k) = cur_key {
            // 全量重铺时：若该启用中 Codex 账号已在池内合法 HTTP(S) 出口上且未被抢占，
            // 原地锚定保留（既避免无谓换 IP，也杜绝缩池时被其他账号抢走出口造成撞车）；
            // 若该出口在池中的完整 URL 已轮换（如凭据或 scheme 变更），同步刷新 URL。
            if let Some(&pool_url) = pool_codex_keys.get(&k) {
                if !final_codex_owners.contains_key(&k) {
                    final_codex_owners.insert(k, row.account_id.clone());
                    anchored_codex.insert(row.account_id.clone());
                    if cur_proxy.as_deref() != Some(pool_url.as_str()) {
                        planned_map.insert(row.account_id.clone(), pool_url.clone());
                        updates.push((row.account_id.clone(), pool_url.clone()));
                    }
                }
            }
        }
    }

    let mut skipped_google_plan = 0u32;
    let mut to_assign: Vec<(&gw_core::store::AccountRow, bool, bool)> = Vec::new();
    for row in rows {
        if row_node(&row.extra).is_some() || row_has_managed_egress_lease(&row.extra) {
            continue;
        }
        let is_codex = row.provider == "codex";
        let is_kilo = row.provider == "kilo";
        if only_unassigned {
            // M3: 已配 proxy 或 google_plan_proxy 均视为已分配，不覆盖。
            if account_any_proxy(&row.extra).is_none() {
                to_assign.push((row, is_codex, !row.disabled));
            }
        } else if is_kilo {
            // Kilo 账号出口严格与 Device Code 授权出口绑定，全量重铺绝不静默切换其出口 IP。
            continue;
        } else if row_is_google_plan_bound(row) && !include_google_plan {
            // M3: 全量重铺默认不静默切换 3P 账号（含继承宿主代理的 AGY 3P 号）出口 IP。
            skipped_google_plan += 1;
        } else if !anchored_codex.contains(&row.account_id) {
            to_assign.push((row, is_codex, !row.disabled));
        }
    }

    let mut skipped_codex_collision = 0u32;
    let mut skipped_kiro_collision = 0u32;
    assigner.kiro_occupied = kiro_occupied_hosts(rows);

    for (row, is_codex, is_enabled) in to_assign {
        let aid = &row.account_id;
        // 12-18 起随机分配:普通号走池内逐轮洗牌;启用中 Codex 在未被占用的 HTTP(S) 出口里随机挑;
        // Kilo 仅接受 gw-kilo 支持的代理协议(http/https/socks5/socks5h)，拒绝 bare host:port 或 socks4。
        let picked = if is_codex && is_enabled {
            assigner.next_matching(|u| {
                validate_codex_proxy_url(u).is_ok()
                    && proxy_host_port_key(u).is_some_and(|k| !final_codex_owners.contains_key(&k))
            })
        } else if row.provider == "kiro" {
            assigner.next_for_kiro().ok()
        } else if row.provider == "kilo" {
            assigner.next_matching(|u| gw_kilo::transport::validate_proxy_url(u).is_ok())
        } else {
            assigner.next()
        };
        let Some(url) = picked else {
            if row.provider == "kiro" {
                skipped_kiro_collision += 1;
                continue;
            }
            if is_codex && is_enabled {
                skipped_codex_collision += 1;
                // 被跳过的启用中 Codex 账号保留其原有出口归属，后续任何账号不得碰撞。
                if let Some(k) = account_proxy(&row.extra).and_then(|p| proxy_host_port_key(&p)) {
                    final_codex_owners
                        .entry(k)
                        .or_insert_with(|| aid.clone());
                }
                tracing::warn!(
                    account = %aid,
                    "rebalance_egress: 无剩余未占用的 Codex HTTP(S) 出口，跳过该号防撞车"
                );
                continue;
            }
            if row.provider == "kilo" {
                tracing::warn!(
                    account = %aid,
                    "rebalance_egress: egress_pool 中无 Kilo 支持的代理 URL（须带 http/https/socks5/socks5h scheme），跳过该号"
                );
                continue;
            }
            break;
        };
        if is_codex && is_enabled {
            if let Some(key) = proxy_host_port_key(&url) {
                final_codex_owners.insert(key, aid.clone());
            }
        }
        planned_map.insert(aid.clone(), url.clone());
        updates.push((aid.clone(), url));
    }

    // 最终全量不变量校验：模拟提交后的全部启用中 Codex 账号，确认零 host:port 撞车。
    let mut verified_owners: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for row in rows {
        if row.disabled || row.provider != "codex" {
            continue;
        }
        let eff_proxy = planned_map
            .get(&row.account_id)
            .cloned()
            .or_else(|| account_proxy(&row.extra));
        if let Some(key) = eff_proxy.and_then(|p| proxy_host_port_key(&p)) {
            if let Some(prev) = verified_owners.insert(key.clone(), row.account_id.clone()) {
                return Err(format!(
                    "rebalance_egress 计划校验失败：启用中 Codex 账号 `{prev}` 与 `{}` 会碰撞在同一出口 {key}，已中止写入",
                    row.account_id
                ));
            }
        }
    }

    // 响应口径:本次分配到各出口的账号数(含锚定 Codex 的凭据轮换更新),不带存量负载基线。
    let counts = pool
        .iter()
        .map(|u| (u.clone(), updates.iter().filter(|(_, url)| url == u).count()))
        .collect();
    Ok(RebalancePlan {
        updates,
        skipped_codex_collision,
        skipped_kiro_collision,
        skipped_google_plan,
        counts,
    })
}

/// `POST /accounts/rebalance-egress` —— 把账号随机铺到出口池(`egress_pool`,池内逐轮洗牌,不做负载均衡)。
///
/// 配好 egress_pool 后用它把现有账号回填到多 IP 出口。`only_unassigned=false` 会更换出口 IP,
/// 请求体必须同时带 `confirm_reassign_all=true`,否则返回 400 且不写库。M3 保护:
/// - `only_unassigned=true` 时，拥有 `google_plan_proxy` 的账号视为已分配代理，绝不误判为无代理写入 `extra.proxy`；
/// - `only_unassigned=false` 时，已绑定 3P（含继承宿主 `proxy` 的双轨号与独立 `google-plan` 号）默认保护不切 IP，
///   需显式传 `include_google_plan: true` 才参与重铺（重铺时保持 H2 双轨代理对齐）。
///
/// 响应 `distribution` 是**本次分配到各出口的账号数**,不是分配后各出口的账号总数。
async fn rebalance_egress(
    State(st): State<AdminState>,
    Json(body): Json<RebalanceEgressBody>,
) -> axum::response::Response {
    if !body.only_unassigned && !body.confirm_reassign_all {
        return api_error(
            StatusCode::BAD_REQUEST,
            "全量重铺会更换所有号的出口 IP,需显式确认:请带 confirm_reassign_all=true",
        );
    }
    let pool = read_egress_pool(&st.store);
    let Some(mut assigner) = EgressAssigner::from_pool(pool.clone()) else {
        return api_error(StatusCode::BAD_REQUEST, "未配置 egress_pool(出口池),无法分配");
    };
    let rows = match st.store.list_accounts() {
        Ok(r) => r,
        Err(e) => return internal_error(e),
    };
    let plan = match plan_rebalance_egress_with_options(
        &rows,
        &pool,
        &mut assigner,
        body.only_unassigned,
        body.include_google_plan,
    ) {
        Ok(p) => p,
        Err(msg) => return api_error(StatusCode::CONFLICT, &msg),
    };
    // 普通/Codex 账号仅传递 (account_id, new_proxy_url) 进 store 原子事务（防覆盖并发 RT 轮换且支持
    // Codex 出口互换）；显式 opt-in 重铺且原本含 google_plan_proxy 的 AGY 账号单独按 H2 双轨对齐口径合并。
    let row_map: std::collections::HashMap<&str, &AccountRow> =
        rows.iter().map(|r| (r.account_id.as_str(), r)).collect();
    let mut standard_updates: Vec<(String, String)> = Vec::new();
    let mut agy_gp_updates: Vec<(String, String)> = Vec::new();
    for (aid, url) in &plan.updates {
        if let Some(row) = row_map.get(aid.as_str()) {
            if row.provider == "agy" && account_google_plan_proxy(&row.extra).is_some() {
                let ex: serde_json::Value =
                    serde_json::from_str(&row.extra).unwrap_or(serde_json::Value::Null);
                let has_host_proxy = account_proxy(&row.extra).is_some();
                let agy_disabled = extra_agy_channel_disabled(&ex);
                let delta = if agy_disabled && !has_host_proxy {
                    serde_json::json!({ "google_plan_proxy": url }).to_string()
                } else {
                    serde_json::json!({ "proxy": url, "google_plan_proxy": url }).to_string()
                };
                agy_gp_updates.push((aid.clone(), delta));
                continue;
            }
        }
        standard_updates.push((aid.clone(), url.clone()));
    }
    if let Err(e) = st.store.apply_egress_rebalance_atomic_with_opts(
        &standard_updates,
        body.only_unassigned,
        body.include_google_plan,
    ) {
        return if gw_store::is_kiro_proxy_conflict(&e) {
            account_write_error(e)
        } else {
            api_error(StatusCode::CONFLICT, &e.to_string())
        };
    }
    for (aid, delta) in &agy_gp_updates {
        if let Err(e) = st.store.merge_account_extra(aid, delta) {
            return internal_error(e);
        }
    }
    let assigned = plan.updates.len() as u32;
    if assigned > 0 {
        poke_workers_sync(&st).await;
    }
    // distribution 是本次分配到各出口的账号数;URL 掩码,避免经接口泄漏代理口令。
    let distribution: Vec<serde_json::Value> = plan
        .counts
        .iter()
        .map(|(u, c)| serde_json::json!({ "proxy": redact_proxy_url(u), "count": c }))
        .collect();
    Json(serde_json::json!({
        "assigned": assigned,
        "skipped_codex_collision": plan.skipped_codex_collision,
        "skipped_kiro_collision": plan.skipped_kiro_collision,
        "message": (plan.skipped_kiro_collision > 0).then_some(KIRO_PROXY_POOL_EXHAUSTED),
        "skipped_google_plan": plan.skipped_google_plan,
        "pool_size": pool.len(),
        "distribution": distribution,
    }))
    .into_response()
}

#[cfg(test)]
mod egress_tests {
    use super::{proxy_host_port_key, read_egress_pool, EgressAssigner, EgressPicker};
    use std::collections::{HashMap, HashSet};

    fn pool() -> Vec<String> {
        ["http://a:1", "http://b:2", "http://c:3", "http://d:4"]
            .into_iter()
            .map(String::from)
            .collect()
    }

    fn store_with_pool(pool: &[&str]) -> gw_store::SqliteStore {
        let store = gw_store::SqliteStore::open_in_memory().unwrap();
        store
            .upsert_settings(&serde_json::json!({ "egress_pool": pool }).to_string())
            .unwrap();
        store
    }

    #[test]
    fn read_pool_trims_removes_empty_and_dedupes_in_original_order() {
        let store = store_with_pool(&[
            "  http://a:1  ",
            "",
            "http://b:2",
            "http://a:1",
            "   ",
            " http://b:2 ",
            "http://c:3",
        ]);
        assert_eq!(
            read_egress_pool(&store),
            vec!["http://a:1", "http://b:2", "http://c:3"]
        );
    }

    #[test]
    fn assigner_single_pick_is_in_pool_and_seed_is_reproducible() {
        let pool = pool();
        let mut assigner = EgressAssigner::from_pool_with_seed(pool.clone(), 42).unwrap();
        let picked = assigner.next().unwrap();
        assert!(pool.contains(&picked), "单号必须落在池内: {picked}");

        let mut replay = EgressAssigner::from_pool_with_seed(pool, 42).unwrap();
        assert_eq!(
            replay.next().as_deref(),
            Some(picked.as_str()),
            "固定种子必须可复现"
        );
    }

    #[test]
    fn assigner_batch_within_one_round_has_unique_urls() {
        let pool = pool();
        for n in 1..=pool.len() {
            let mut assigner = EgressAssigner::from_pool_with_seed(pool.clone(), 7).unwrap();
            let got: Vec<String> = (0..n).map(|_| assigner.next().unwrap()).collect();
            let unique: HashSet<&String> = got.iter().collect();
            assert_eq!(unique.len(), n, "N={n} 时同一轮不得重复: {got:?}");
        }
    }

    #[test]
    fn assigner_multiple_rounds_differ_by_at_most_one() {
        let pool = pool()[..3].to_vec();
        let mut assigner = EgressAssigner::from_pool_with_seed(pool.clone(), 99).unwrap();
        let got: Vec<String> = (0..10).map(|_| assigner.next().unwrap()).collect();
        let mut counts = HashMap::new();
        for url in &got {
            *counts.entry(url.clone()).or_insert(0usize) += 1;
        }
        assert_eq!(counts.len(), pool.len());
        let max = *counts.values().max().unwrap();
        let min = *counts.values().min().unwrap();
        assert!(max - min <= 1, "跨轮分配数差必须不超过 1: {counts:?}");
        for round in got.chunks(pool.len()) {
            let unique: HashSet<&String> = round.iter().collect();
            assert_eq!(unique.len(), round.len(), "每一轮内部不得重复: {round:?}");
        }
    }

    #[test]
    fn auto_empty_pool_is_an_error() {
        let store = store_with_pool(&[]);
        let result = EgressPicker::build(&store, Some("auto"));
        assert!(result.is_err(), "auto 空池必须报错,不能退回直连");
    }

    #[test]
    fn numeric_index_out_of_range_is_an_error() {
        let store = store_with_pool(&["http://a:1", "http://b:2"]);
        for selection in ["2", "+2", "99", "999999999999999999999999999999999999"] {
            let result = EgressPicker::build(&store, Some(selection));
            assert!(result.is_err(), "数字索引越界必须报错: {selection}");
        }
        let empty = store_with_pool(&[]);
        assert!(EgressPicker::build(&empty, Some("0")).is_err());
    }

    #[test]
    fn assignment_log_summary_counts_and_masks_passwords() {
        let mut assigner = EgressAssigner::from_pool_with_seed(
            vec![
                "http://user:top-secret@a:1".to_string(),
                "http://b:2".to_string(),
            ],
            42,
        )
        .unwrap();
        for _ in 0..3 {
            assigner.next().unwrap();
        }
        assert_eq!(assigner.assigned(), 3);
        let text = assigner.distribution_text();
        assert!(!text.contains("top-secret"), "日志摘要不得出现代理口令: {text}");
        assert!(text.contains("http://user:***@a:1="), "{text}");
        assert!(text.contains("http://b:2="), "{text}");
    }

    #[test]
    fn fixed_index_and_direct_keep_their_behavior() {
        let store = store_with_pool(&["http://a:1", "http://b:2"]);
        let mut fixed = EgressPicker::build(&store, Some("1")).unwrap();
        assert_eq!(fixed.next().as_deref(), Some("http://b:2"));
        assert_eq!(
            fixed.next().as_deref(),
            Some("http://b:2"),
            "显式索引必须始终固定"
        );
        let mut with_plus = EgressPicker::build(&store, Some("+1")).unwrap();
        assert_eq!(with_plus.next().as_deref(), Some("http://b:2"));

        for selection in [None, Some(""), Some("direct")] {
            let mut picker = EgressPicker::build(&store, selection).unwrap();
            assert_eq!(picker.next(), None, "直连选择保持不变: {selection:?}");
        }
        for selection in ["invalid", "autoo", "-1"] {
            assert!(
                EgressPicker::build(&store, Some(selection)).is_err(),
                "非法取值必须拒绝,不能静默变直连: {selection:?}"
            );
        }
    }

    #[test]
    fn proxy_host_port_key_normalizes_credentials_and_case() {
        assert_eq!(
            proxy_host_port_key("http://u1:p1@Proxy.Example.com:8080/"),
            Some("proxy.example.com:8080".to_string())
        );
        assert_eq!(
            proxy_host_port_key("http://u2:p2@proxy.example.com:8080"),
            Some("proxy.example.com:8080".to_string())
        );
        assert_eq!(
            proxy_host_port_key("https://1.2.3.4"),
            Some("1.2.3.4:443".to_string())
        );
    }

    #[test]
    fn assigner_for_codex_avoids_occupied_and_rejects_exhaustion() {
        let mut occupied = std::collections::HashSet::new();
        occupied.insert("1.2.3.4:8080".to_string());
        let mut a = EgressAssigner::from_pool_with_seed(
            vec![
                "http://u1:p1@1.2.3.4:8080".into(),
                "socks5://5.6.7.8:1080".into(),
                "http://9.9.9.9:8080".into(),
            ],
            3,
        )
        .unwrap()
        .with_codex_occupied(occupied);
        // 必须跳过已被 Codex 占用的 1.2.3.4:8080 与 socks5,只剩 9.9.9.9:8080 可选。
        assert_eq!(a.next_for_codex().unwrap(), "http://9.9.9.9:8080");
        // 所有可用 HTTP(S) 出口都被 Codex 占用后必须报错，不撞车。
        assert!(a.next_for_codex().is_err());
    }

    #[test]
    fn egress_picker_build_fails_closed_on_empty_pool_and_oob_index() {
        let store = gw_store::SqliteStore::open_in_memory().unwrap();
        assert!(matches!(EgressPicker::build(&store, None), Ok(EgressPicker::Direct)));
        assert!(matches!(EgressPicker::build(&store, Some("direct")), Ok(EgressPicker::Direct)));
        assert!(EgressPicker::build(&store, Some("auto")).is_err());
        assert!(EgressPicker::build(&store, Some("0")).is_err());
        store
            .upsert_settings(r#"{"egress_pool":["http://1.2.3.4:8080"]}"#)
            .unwrap();
        assert!(matches!(EgressPicker::build(&store, Some("0")), Ok(EgressPicker::Fixed(_))));
        assert!(EgressPicker::build(&store, Some("1")).is_err());
        assert!(EgressPicker::build(&store, Some("bad")).is_err());
    }

    #[test]
    fn full_rebalance_reduced_pool_preserves_b_and_never_collides() {
        let mk_codex = |id: &str, proxy: &str| gw_core::store::AccountRow {
            account_id: id.to_string(),
            group_name: "codex".to_string(),
            provider: "codex".to_string(),
            max_concurrency: 1,
            disabled: false,
            extra: serde_json::json!({ "proxy": proxy }).to_string(),
            created_at: 1,
            success_count: 0,
            failure_count: 0,
        };
        // 复现审查 P1 #13：2 个启用中 Codex（A 在 1.1.1.1，B 在 2.2.2.2），
        // 缩容后的池子仅包含 B 的出口 http://2.2.2.2:8080。
        let rows = vec![
            mk_codex("acct-a", "http://1.1.1.1:8080"),
            mk_codex("acct-b", "http://2.2.2.2:8080"),
        ];
        let pool = vec!["http://2.2.2.2:8080".to_string()];
        let plan = super::plan_rebalance_egress(&rows, &pool, false)
            .expect("计划应合法且无碰撞");
        // B 保持原地锚定在 2.2.2.2；A 无可用空位被跳过并保留 1.1.1.1，绝不把 A 挪到 2.2.2.2。
        assert!(plan.updates.is_empty(), "不应产生冲突挪动: {:?}", plan.updates);
        assert_eq!(plan.skipped_codex_collision, 1);
    }

    #[test]
    fn full_rebalance_updates_rotated_proxy_credentials_for_anchored_codex() {
        let row = gw_core::store::AccountRow {
            account_id: "acct-b".to_string(),
            group_name: "codex".to_string(),
            provider: "codex".to_string(),
            max_concurrency: 1,
            disabled: false,
            extra: serde_json::json!({ "proxy": "http://olduser:oldpass@2.2.2.2:8080" }).to_string(),
            created_at: 1,
            success_count: 0,
            failure_count: 0,
        };
        let pool = vec!["http://newuser:newpass@2.2.2.2:8080".to_string()];
        let plan = super::plan_rebalance_egress(&[row], &pool, false)
            .expect("轮换凭据的同出口锚定应产出更新");
        assert_eq!(
            plan.updates,
            vec![("acct-b".to_string(), "http://newuser:newpass@2.2.2.2:8080".to_string())]
        );
        assert_eq!(plan.skipped_codex_collision, 0);
    }

    #[test]
    fn codex_import_matching_isolates_distinct_users_in_same_workspace() {
        let alice_stored: serde_json::Map<String, serde_json::Value> = [
            ("chatgpt_account_id".into(), serde_json::json!("ws-shared")),
            ("email".into(), serde_json::json!("alice@example.com")),
            ("refresh_token".into(), serde_json::json!("rt-alice")),
        ]
        .into_iter()
        .collect();
        let existing_extras: std::collections::HashMap<
            String,
            serde_json::Map<String, serde_json::Value>,
        > = [("codex-alice-11111111".to_string(), alice_stored)]
            .into_iter()
            .collect();
        let ws_user: std::collections::HashMap<(String, String), String> = [(
            ("ws-shared".to_string(), "alice@example.com".to_string()),
            "codex-alice-11111111".to_string(),
        )]
        .into_iter()
        .collect();
        let rt_index: std::collections::HashMap<String, String> =
            [("rt-alice".to_string(), "codex-alice-11111111".to_string())]
                .into_iter()
                .collect();

        // 同 workspace 不同用户 Bob：绝不能误命中 Alice
        let bob_extra: serde_json::Map<String, serde_json::Value> = [
            ("chatgpt_account_id".into(), serde_json::json!("ws-shared")),
            ("email".into(), serde_json::json!("bob@example.com")),
            ("refresh_token".into(), serde_json::json!("rt-bob")),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            super::resolve_codex_import_target_id(
                "codex-bob-22222222",
                &bob_extra,
                &existing_extras,
                &ws_user,
                &rt_index
            ),
            "codex-bob-22222222"
        );

        // 同 workspace 同用户 Alice（旧单导/新稳定 ID 切换）应命中既有 Alice 记录
        let alice_extra: serde_json::Map<String, serde_json::Value> = [
            ("chatgpt_account_id".into(), serde_json::json!("ws-shared")),
            ("email".into(), serde_json::json!("Alice@Example.com")),
            ("refresh_token".into(), serde_json::json!("rt-alice-rotated")),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            super::resolve_codex_import_target_id(
                "codex-alice-newid",
                &alice_extra,
                &existing_extras,
                &ws_user,
                &rt_index
            ),
            "codex-alice-11111111"
        );
    }

    #[test]
    fn codex_import_reimport_after_slug_collision_hits_suffixed_member() {
        // 回归(R3 P1 #7): alex+qa@example.com 与 alex-qa@example.com 在同 workspace 下清洗后
        // 产生相同未加后缀稳定 ID；第二个成员已派生为 `-2`，在 RT 轮换后重导必须命中 `-2`，
        // 绝不能因命中第一个成员的未加后缀 ID 而分配 `-3`。
        let plus_stored: serde_json::Map<String, serde_json::Value> = [
            ("chatgpt_account_id".into(), serde_json::json!("ws-shared")),
            ("email".into(), serde_json::json!("alex+qa@example.com")),
            ("refresh_token".into(), serde_json::json!("rt-plus")),
        ]
        .into_iter()
        .collect();
        let dash_stored: serde_json::Map<String, serde_json::Value> = [
            ("chatgpt_account_id".into(), serde_json::json!("ws-shared")),
            ("email".into(), serde_json::json!("alex-qa@example.com")),
            ("refresh_token".into(), serde_json::json!("rt-dash-old")),
        ]
        .into_iter()
        .collect();
        let existing_extras: std::collections::HashMap<
            String,
            serde_json::Map<String, serde_json::Value>,
        > = [
            ("codex-alex-qa-ws".to_string(), plus_stored),
            ("codex-alex-qa-ws-2".to_string(), dash_stored),
        ]
        .into_iter()
        .collect();
        let ws_user: std::collections::HashMap<(String, String), String> = [
            (
                ("ws-shared".to_string(), "alex+qa@example.com".to_string()),
                "codex-alex-qa-ws".to_string(),
            ),
            (
                ("ws-shared".to_string(), "alex-qa@example.com".to_string()),
                "codex-alex-qa-ws-2".to_string(),
            ),
        ]
        .into_iter()
        .collect();
        let rt_index: std::collections::HashMap<String, String> = [
            ("rt-plus".to_string(), "codex-alex-qa-ws".to_string()),
            ("rt-dash-old".to_string(), "codex-alex-qa-ws-2".to_string()),
        ]
        .into_iter()
        .collect();

        let dash_reimport: serde_json::Map<String, serde_json::Value> = [
            ("chatgpt_account_id".into(), serde_json::json!("ws-shared")),
            ("email".into(), serde_json::json!("alex-qa@example.com")),
            ("refresh_token".into(), serde_json::json!("rt-dash-rotated")),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            super::resolve_codex_import_target_id(
                "codex-alex-qa-ws",
                &dash_reimport,
                &existing_extras,
                &ws_user,
                &rt_index
            ),
            "codex-alex-qa-ws-2",
            "同 slug 不同邮箱成员重导必须命中其已派生记录，而非误命中首成员"
        );
    }

    #[cfg(feature = "codex")]
    #[test]
    fn codex_import_aligns_timezone_after_proxy_assignment() {
        // 模拟 auth.json 导入：原始载荷无 proxy，import.rs 先行冻结了美国默认时区
        let original: serde_json::Map<String, serde_json::Value> = [
            ("codex_timezone".into(), serde_json::json!("America/New_York")),
            ("refresh_token".into(), serde_json::json!("rt-jp")),
        ]
        .into_iter()
        .collect();

        // Admin UI 分配日本代理后必须将 codex_timezone 对齐为 Asia/Tokyo
        let mut jp_extra = original.clone();
        super::align_codex_import_timezone(
            &mut jp_extra,
            &original,
            "http://jp-user:pass@tokyo.proxy.test:8080",
            "codex-jp-1",
        );
        assert_eq!(
            jp_extra.get("codex_timezone").and_then(|v| v.as_str()),
            Some("Asia/Tokyo")
        );

        // 分配新加坡代理对齐为 Asia/Singapore
        let mut sg_extra = original.clone();
        super::align_codex_import_timezone(
            &mut sg_extra,
            &original,
            "http://sg-user:pass@sin.proxy.test:8080",
            "codex-sg-1",
        );
        assert_eq!(
            sg_extra.get("codex_timezone").and_then(|v| v.as_str()),
            Some("Asia/Singapore")
        );

        // 原载荷已带同一代理时保留原 codex_timezone
        let mut embedded = original.clone();
        embedded.insert(
            "proxy".into(),
            serde_json::json!("http://jp-user:pass@tokyo.proxy.test:8080"),
        );
        embedded.insert("codex_timezone".into(), serde_json::json!("Asia/Osaka"));
        let mut kept = embedded.clone();
        super::align_codex_import_timezone(
            &mut kept,
            &embedded,
            "http://jp-user:pass@tokyo.proxy.test:8080",
            "codex-jp-kept",
        );
        assert_eq!(
            kept.get("codex_timezone").and_then(|v| v.as_str()),
            Some("Asia/Osaka")
        );

        // 回归(R4 P2 #11): 已有日本代理账号缺失 codex_timezone，重新导入 auth.json 时必须按现有 JP 代理对齐
        let existing_jp: serde_json::Map<String, serde_json::Value> = [
            (
                "proxy".into(),
                serde_json::json!("http://jp-user:pass@tokyo.proxy.test:8080"),
            ),
            ("codex_timezone".into(), serde_json::json!("")),
        ]
        .into_iter()
        .collect();
        let mut merge_delta: serde_json::Map<String, serde_json::Value> = [
            ("codex_timezone".into(), serde_json::json!("America/New_York")),
        ]
        .into_iter()
        .collect();
        super::align_codex_merge_timezone(&mut merge_delta, &existing_jp, &original, "codex-jp-merge");
        assert_eq!(
            merge_delta.get("codex_timezone").and_then(|v| v.as_str()),
            Some("Asia/Tokyo")
        );

        // 已有账号已配置明确非空时区时不得覆盖
        let existing_with_tz: serde_json::Map<String, serde_json::Value> = [
            (
                "proxy".into(),
                serde_json::json!("http://jp-user:pass@tokyo.proxy.test:8080"),
            ),
            ("codex_timezone".into(), serde_json::json!("Asia/Osaka")),
        ]
        .into_iter()
        .collect();
        let mut keep_delta = serde_json::Map::new();
        super::align_codex_merge_timezone(&mut keep_delta, &existing_with_tz, &original, "codex-jp-keep");
        assert!(!keep_delta.contains_key("codex_timezone"));
    }
}

async fn update_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateAccountBody>,
) -> axum::response::Response {
    if let Some(g) = body.group_name.as_deref().filter(|g| !g.is_empty()) {
        if let Err(resp) = require_real_group(&st, g) {
            return resp;
        }
    }
    let existing_row = match st.store.get_account(&id) {
        Ok(Some(v)) => v,
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "账号不存在"),
        Err(e) => return internal_error(e),
    };
    let existing_extra: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str::<serde_json::Value>(&existing_row.extra)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
    let existing_has_node = row_node(&existing_row.extra).is_some();

    if let Some(ex) = body.extra.as_ref() {
        if let Err(resp) = reject_server_managed_egress_keys(ex) {
            return resp;
        }
    }

    // H5: 专用 3P 字段与 extra["google_plan_*"] / extra["agy_disabled"] 均要求 row.provider == "agy"。
    let touches_top_level_embedded_gp = body.google_plan_enabled.is_some()
        || body.google_plan_priority.is_some()
        || body.agy_disabled.is_some()
        || body.google_plan_proxy_url.is_some()
        || body.google_plan_egress_proxy_id.is_some()
        || body.unbind_google_plan == Some(true);
    let touches_extra_embedded_gp = body
        .extra
        .as_ref()
        .is_some_and(has_embedded_gp_extra_keys);
    if (touches_top_level_embedded_gp || touches_extra_embedded_gp)
        && existing_row.provider != "agy"
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "仅 agy 账号支持内置第三方(google_plan_* / agy_disabled)配置",
        );
    }

    // 全部写入前先做完整前置校验：任一字段不合法就整单 400，此前绝不写 DB（消除部分写入半成品）。
    let endpoint_val = match body.kiro_endpoint.as_deref().map(normalize_kiro_endpoint).transpose() {
        Ok(v) => v,
        Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
    };
    let preferred_val = match body.preferred_load.map(normalize_preferred_load).transpose() {
        Ok(v) => v,
        Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
    };
    let gp_priority_val = match body.google_plan_priority.as_deref() {
        Some(raw) => match gw_core::account::ThirdPartyPriority::parse(raw) {
            Ok(p) => Some(serde_json::json!(p.as_str())),
            Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
        },
        None => None,
    };
    let allow_val = match body.model_allowlist.as_deref().map(normalize_model_allowlist).transpose() {
        Ok(v) => v,
        Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
    };
    let driver_val = match body.driver.as_deref().map(normalize_driver).transpose() {
        Ok(v) => v,
        Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
    };
    let pool_val = match body.pool.as_deref().map(normalize_pool).transpose() {
        Ok(v) => v,
        Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
    };
    let primary_pool_proxy_id: Option<String> = match body.egress_proxy_id.as_deref() {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "egress_proxy_id 不能为空；如需清除代理请传 proxy_url: \"\"",
                );
            }
            if let Err(err) = super::egress_pool::validate_egress_id(trimmed, "egress_proxy_id") {
                return err.into_api_response();
            }
            if body.proxy_url.is_some() {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "proxy_url 与 egress_proxy_id 不能同时提供",
                );
            }
            if body.extra.as_ref().is_some_and(|m| m.contains_key("proxy")) {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "egress_proxy_id 不能与 extra.proxy 同时提供",
                );
            }
            if existing_has_node {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "子机上的号用子机本机 IP 直连,不能设出口代理",
                );
            }
            if st.egress_pool.is_none() {
                return super::egress_pool::EgressPoolError::NotConfigured.into_api_response();
            }
            Some(trimmed.to_string())
        }
    };
    let gp_pool_proxy_id: Option<String> = match body.google_plan_egress_proxy_id.as_deref() {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "google_plan_egress_proxy_id 不能为空；如需清除代理请传 google_plan_proxy_url: \"\"",
                );
            }
            if let Err(err) =
                super::egress_pool::validate_egress_id(trimmed, "google_plan_egress_proxy_id")
            {
                return err.into_api_response();
            }
            if body.google_plan_proxy_url.is_some() {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "google_plan_proxy_url 与 google_plan_egress_proxy_id 不能同时提供",
                );
            }
            if body.unbind_google_plan == Some(true) {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "unbind_google_plan 与 google_plan_egress_proxy_id 不能同时提供",
                );
            }
            if body
                .extra
                .as_ref()
                .is_some_and(|m| m.contains_key("google_plan_proxy"))
            {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "google_plan_egress_proxy_id 不能与 extra.google_plan_proxy 同时提供",
                );
            }
            if st.egress_pool.is_none() {
                return super::egress_pool::EgressPoolError::NotConfigured.into_api_response();
            }
            Some(trimmed.to_string())
        }
    };
    let proxy_val = match body.proxy_url.as_deref() {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Some(serde_json::Value::Null)
            } else {
                if existing_has_node {
                    return api_error(StatusCode::BAD_REQUEST, "子机上的号用子机本机 IP 直连,不能设出口代理");
                }
                match validate_proxy_url(trimmed) {
                    Ok(valid) => Some(serde_json::Value::String(valid)),
                    Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
                }
            }
        }
    };
    let gp_proxy_val = match body.google_plan_proxy_url.as_deref() {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Some(serde_json::Value::Null)
            } else if trimmed.contains("***") {
                let current_gp_proxy = existing_extra
                    .get("google_plan_proxy")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if current_gp_proxy.is_some_and(|cur| redact_proxy_url(cur) == trimmed) {
                    // 掩码哨兵：仅当严格匹配当前 google_plan_proxy 的脱敏回显时保留原值，其余一律 fail-closed。
                    None
                } else {
                    match validate_proxy_url(trimmed) {
                        Ok(valid) => Some(serde_json::Value::String(valid)),
                        Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
                    }
                }
            } else {
                match validate_proxy_url(trimmed) {
                    Ok(valid) => Some(serde_json::Value::String(valid)),
                    Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
                }
            }
        }
    };
    // 校验 extra 中的 proxy / google_plan_proxy（掩码哨兵交由 Store 还原原值，并支持 S6 单令牌/query 脱敏哨兵）。
    let mut sanitized_extra = body.extra.clone();
    if let Some(extra_map) = sanitized_extra.as_mut() {
        // Round2 P1-1: 剥离服务端独占 `rt_dead_fp`，禁止管理面 PATCH 清除或伪造持久化锁存。
        extra_map.remove(gw_core::account::RT_DEAD_FP_KEY);
        for key in ["proxy", "google_plan_proxy"] {
            if let Some(val) = extra_map.get(key).cloned() {
                if val.is_null() {
                    continue;
                }
                let Some(raw) = val.as_str() else {
                    return api_error(StatusCode::BAD_REQUEST, "代理 URL 必须为字符串或 null");
                };
                let trimmed = raw.trim();
                let current_val = existing_extra
                    .get(key)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if trimmed.is_empty() {
                    extra_map.insert(key.into(), serde_json::Value::Null);
                } else if trimmed.starts_with("***") || trimmed.contains(":***@") {
                    // 掩码哨兵交由 Store 还原原值。
                } else if trimmed.contains("***")
                    && current_val.is_some_and(|cur| redact_proxy_url(cur) == trimmed)
                {
                    // S6: 单令牌（socks5://***@host）或 query 脱敏（?auth=***）回传若严格匹配现值脱敏形态，
                    // 规范化为 "***" 交由 Store 原子还原原值，不拒绝合法原样回传。
                    extra_map.insert(key.into(), serde_json::Value::String("***".to_string()));
                } else {
                    if key == "proxy" && existing_has_node {
                        return api_error(StatusCode::BAD_REQUEST, "子机上的号用子机本机 IP 直连,不能设出口代理");
                    }
                    match validate_proxy_url(trimmed) {
                        Ok(valid) => {
                            extra_map.insert(key.into(), serde_json::Value::String(valid));
                        }
                        Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
                    }
                }
            }
        }
    }

    // 汇总所有定点 extra 字段，与 body.extra 一起计算出本次 PATCH 后的完整 effective_extra，
    // 并在一次 update_account_from_admin SQLite IMMEDIATE 事务内原子提交（H5）。
    let gp_proxy_changed = gp_proxy_val.is_some() || gp_pool_proxy_id.is_some();
    let mut targeted_extra = serde_json::Map::new();
    if let Some(v) = proxy_val.clone() {
        targeted_extra.insert("proxy".into(), v);
    }
    if let Some(pri) = body.priority {
        targeted_extra.insert("priority".into(), serde_json::json!(pri));
    }
    if let Some(q) = body.queue_enabled {
        targeted_extra.insert("queue_enabled".into(), serde_json::json!(q));
    }
    if let Some(v) = allow_val {
        targeted_extra.insert("model_allowlist".into(), v);
    }
    if let Some(v) = driver_val {
        targeted_extra.insert("driver".into(), v);
    }
    if let Some(v) = pool_val {
        targeted_extra.insert("pool".into(), v);
    }
    if let Some(v) = endpoint_val {
        targeted_extra.insert(gw_kiro::ENDPOINT_KEY.into(), v);
    }
    if let Some(v) = preferred_val {
        targeted_extra.insert(crate::worker::PREFERRED_LOAD_KEY.into(), v);
    }
    if let Some(v) = body.allow_paid_models {
        targeted_extra.insert(gw_kiro::ALLOW_PAID_MODELS_KEY.into(), serde_json::json!(v));
    }
    if let Some(v) = body.google_plan_enabled {
        targeted_extra.insert("google_plan_enabled".into(), serde_json::json!(v));
    }
    if let Some(v) = gp_priority_val {
        targeted_extra.insert("google_plan_priority".into(), v);
    }
    if let Some(v) = body.agy_disabled {
        targeted_extra.insert("agy_disabled".into(), serde_json::json!(v));
    }
    if let Some(v) = gp_proxy_val {
        targeted_extra.insert("google_plan_proxy".into(), v);
    }

    let extra_merge = body.extra_merge == Some(true);
    let unbind_gp = body.unbind_google_plan == Some(true);

    // 计算合并后的完整目标 extra，用于前置统一校验 H5 / H2 / M6.6 / 能力闸门及检测 extra["google_plan_*"] 变更。
    let effective_extra = compute_effective_extra(
        &existing_extra,
        sanitized_extra.as_ref(),
        &targeted_extra,
        extra_merge,
        unbind_gp,
    );

    // ksk_ 的 legacy endpoint 校验只在**真的改了 kiro_endpoint**、或把号从停用改为启用时做;
    // 只改并发数 / 备注 / 优先级等无关字段,不得被存量 legacy 字段挡住(否则停用中的 ksk_ 号
    // 连改个并发都要先清端点)。
    let kiro_endpoint_changed = effective_extra.get(gw_kiro::ENDPOINT_KEY)
        != existing_extra.get(gw_kiro::ENDPOINT_KEY);
    let enabling_disabled = body.disabled == Some(false) && existing_row.disabled;
    if kiro_endpoint_changed || enabling_disabled {
        if let Err(error) = validate_kiro_cli39_extra(
            &existing_row.account_id,
            &existing_row.provider,
            &effective_extra,
        ) {
            return api_error(
                StatusCode::BAD_REQUEST,
                &format!(
                    "{error};若该号存有 legacy 端点,请在**同一请求**里把它置空,例如 {{\"kiro_endpoint\": \"\"}}"
                ),
            );
        }
    }

    let restore_requested = body.disabled == Some(false);
    let patch_disabled = body.disabled.filter(|d| *d);

    if existing_row.provider == "agy" {
        let proxy_or_lane_touched = proxy_val.is_some()
            || primary_pool_proxy_id.is_some()
            || gp_proxy_changed
            || body.agy_disabled.is_some()
            || body.google_plan_enabled.is_some()
            || body.google_plan_priority.is_some()
            || sanitized_extra.as_ref().is_some_and(|m| {
                m.contains_key("proxy")
                    || m.contains_key("google_plan_proxy")
                    || m.contains_key("agy_disabled")
                    || m.contains_key("refresh_token")
                    || has_embedded_gp_extra_keys(m)
            });
        let incoming_for_gp_check = if unbind_gp {
            None
        } else {
            sanitized_extra.as_ref()
        };
        if let Err(msg) = validate_agy_embedded_gp_fields(
            &effective_extra,
            incoming_for_gp_check,
            Some(&existing_extra),
            proxy_or_lane_touched && !unbind_gp,
        ) {
            return api_error(StatusCode::BAD_REQUEST, &msg);
        }
        // 规范化直接经 extra 写入的 google_plan_priority 为标准小写形式。
        if let Some(extra_map) = sanitized_extra.as_mut() {
            if let Some(raw_pri) = extra_map
                .get("google_plan_priority")
                .and_then(|v| v.as_str())
                .map(str::to_string)
            {
                if let Ok(p) = gw_core::account::ThirdPartyPriority::parse(&raw_pri) {
                    extra_map.insert("google_plan_priority".into(), serde_json::json!(p.as_str()));
                }
            }
        }
        let disables_agy = body.agy_disabled == Some(true)
            || sanitized_extra
                .as_ref()
                .and_then(|m| m.get("agy_disabled"))
                .and_then(|v| v.as_bool())
                == Some(true);
        // P2-M12: 显式开启 google_plan_enabled=true 同样走能力闸门校验。
        let enables_gp = !unbind_gp
            && (body.google_plan_enabled == Some(true)
                || sanitized_extra
                    .as_ref()
                    .and_then(|m| m.get("google_plan_enabled"))
                    .and_then(|v| v.as_bool())
                    == Some(true));
        let extra_writes_gp_creds = !unbind_gp
            && sanitized_extra.as_ref().is_some_and(|m| {
                m.get("google_plan_refresh_token")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
                    || m.get("google_plan_dpop_key")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty())
            });
        let effective_agy_disabled = effective_extra
            .get("agy_disabled")
            .and_then(|v| v.as_bool())
            == Some(true);
        let effective_gp_bound = effective_extra
            .get("google_plan_refresh_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
            && effective_extra
                .get("google_plan_dpop_key")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
        let effective_agy_has_creds = effective_extra
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if disables_agy
            || enables_gp
            || extra_writes_gp_creds
            || (body.group_name.is_some()
                && (effective_agy_disabled || effective_gp_bound || !effective_agy_has_creds))
        {
            let target_group = body
                .group_name
                .as_deref()
                .unwrap_or(&existing_row.group_name);
            if let Err(resp) = require_agy_group_google_plan_embedded(
                &st,
                target_group,
                body.group_name.is_some() || extra_writes_gp_creds || enables_gp,
            )
            .await
            {
                return resp;
            }
        }
    } else if existing_row.provider == "google-plan" {
        if let Err(msg) = validate_standalone_google_plan_extra(
            &effective_extra,
            sanitized_extra.as_ref(),
            Some(&existing_extra),
            false,
            body.allow_credential_drop == Some(true),
        ) {
            return api_error(StatusCode::BAD_REQUEST, &msg);
        }
    } else if existing_row.provider == "kilo" {
        if let Some(mc) = body.max_concurrency {
            if !(1..=64).contains(&mc) {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "Kilo 账号的 max_concurrency 须在 1–64 之间",
                );
            }
        }
        let will_be_enabled = if restore_requested {
            true
        } else if patch_disabled == Some(true) {
            false
        } else {
            !existing_row.disabled
        };
        let existing_has_proxy = existing_extra
            .get("proxy")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        let effective_has_proxy = primary_pool_proxy_id.is_some()
            || effective_extra
                .get("proxy")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());
        let clearing_proxy = existing_has_proxy
            || body
                .proxy_url
                .as_deref()
                .is_some_and(|s| s.trim().is_empty());
        if will_be_enabled && !effective_has_proxy && clearing_proxy {
            return api_error(
                StatusCode::BAD_REQUEST,
                "启用中的 Kilo 账号禁止清空出口代理；请先停用账号或换绑其他独立出口代理",
            );
        }
        // P1-3 防两步绕过：已停用且无代理的 Kilo 账号在重新启用（disabled: true -> false）时，
        // 必须绑定独立出口代理或显式传 allow_direct: true，杜绝「停用清空代理 → 重新启用」静默直连。
        let enabling_disabled = existing_row.disabled && will_be_enabled;
        if enabling_disabled && !effective_has_proxy && body.allow_direct != Some(true) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "启用无代理直连的 Kilo 账号须先绑定独立出口代理，或显式传入 allow_direct: true",
            );
        }
        if let Err(msg) = super::kilo::validate_and_normalize_kilo_gpt_link_fields(
            sanitized_extra.as_mut(),
            Some(&st.store),
            !extra_merge,
        ) {
            return api_error(StatusCode::BAD_REQUEST, &msg);
        }
        if let Err(msg) = super::kilo::validate_kilo_extra(
            &effective_extra,
            sanitized_extra.as_ref(),
            Some(&existing_extra),
            false,
            body.allow_credential_drop == Some(true),
        ) {
            return api_error(StatusCode::BAD_REQUEST, &msg);
        }
    } else if existing_row.provider == "codex"
        && primary_pool_proxy_id.is_none()
        && (body.proxy_url.is_some() || body.extra.is_some() || restore_requested)
    {
        // Codex 账号写入前置防呆：启用中的 Codex 账号禁止清空代理、禁止设非 HTTP(S) 代理、
        // 禁止与另一启用中的 Codex 账号共享同一 host:port（整单前置拦截，避免半套写入）。
        let will_be_enabled = if restore_requested {
            true
        } else if patch_disabled == Some(true) {
            false
        } else {
            !existing_row.disabled
        };
        if let Some(extra_map) = sanitized_extra.as_mut() {
            if let Err(msg) = validate_and_normalize_codex_client_mode(extra_map, false) {
                return api_error(StatusCode::BAD_REQUEST, &msg);
            }
        }
        if let Some(ex) = &body.extra {
            // P1-06: 严禁把 Codex 凭据字段写成非字符串，或在启用态下经 extra_merge 清空四元组。
            for cred_key in ["refresh_token", "access_token", "id_token", "chatgpt_account_id"] {
                if let Some(val) = ex.get(cred_key) {
                    if !val.is_null() && !val.is_string() {
                        return api_error(
                            StatusCode::BAD_REQUEST,
                            &format!("Codex 账号 extra.{cred_key} 必须为字符串"),
                        );
                    }
                    let cleared =
                        val.is_null() || val.as_str().is_some_and(|s| s.trim().is_empty());
                    let previously_present = existing_extra
                        .get(cred_key)
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty());
                    if cleared
                        && will_be_enabled
                        && (cred_key == "refresh_token" || previously_present)
                    {
                        return api_error(
                            StatusCode::BAD_REQUEST,
                            &format!(
                                "启用中的 Codex 账号禁止清空 extra.{cred_key}（缺少配套四元组会导致账号掉出调度池）"
                            ),
                        );
                    }
                }
            }
        }
        match &proxy_val {
            Some(serde_json::Value::String(s)) => {
                if let Err(msg) = validate_codex_proxy_url(s) {
                    return api_error(StatusCode::BAD_REQUEST, msg);
                }
            }
            Some(_) => {}
            None => {
                if let Some(ex) = &sanitized_extra {
                    if let Some(serde_json::Value::String(s)) = ex.get("proxy") {
                        let t = s.trim();
                        if !t.is_empty() && !t.starts_with("***") && !t.contains(":***@") {
                            if let Err(msg) = validate_codex_proxy_url(t) {
                                return api_error(StatusCode::BAD_REQUEST, msg);
                            }
                        }
                    }
                }
            }
        }
        let effective_proxy = effective_extra
            .get("proxy")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if will_be_enabled {
            let Some(proxy) = effective_proxy else {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "启用中的 Codex 账号必须配置独立 HTTP(S) 出口代理，不能清空",
                );
            };
            if let Err(msg) = validate_codex_proxy_url(&proxy) {
                return api_error(StatusCode::BAD_REQUEST, msg);
            }
            if let Err(msg) = check_codex_proxy_unique(&st.store, &proxy, Some(&id)) {
                return api_error(StatusCode::BAD_REQUEST, &msg);
            }
        }
    }

    // P2-M1: 仅当经 body.extra 实际变更了 3P 凭据/绑定/代理/启用态时才触发 worker /reset-google-plan，
    let old_primary_lease_id = existing_extra
        .get(super::egress_pool::EXTRA_EGRESS_LEASE_ID)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let old_gp_lease_id = existing_extra
        .get(super::egress_pool::EXTRA_GP_EGRESS_LEASE_ID)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    // 向 gw-egress 签发新永久直连租约（放在全部前置校验之后；其后任意校验或落库失败均统一回滚释放）。
    let new_primary_lease = if let Some(pid) = primary_pool_proxy_id {
        let sel = super::egress_pool::PoolSelection::Specific(pid);
        match acquire_from_pool_selection(&st, &sel, &existing_row.provider, Some(&id)).await {
            Ok(acq) => Some(acq),
            Err(resp) => return resp,
        }
    } else {
        None
    };
    let new_gp_lease = if let Some(pid) = gp_pool_proxy_id {
        let sel = super::egress_pool::PoolSelection::Specific(pid);
        match acquire_from_pool_selection(&st, &sel, "google-plan", Some(&id)).await {
            Ok(acq) => Some(acq),
            Err(resp) => {
                release_acquired_opt(
                    &st,
                    new_primary_lease.as_ref(),
                    "update_account_gp_acquire_rollback",
                )
                .await;
                return resp;
            }
        }
    } else {
        None
    };
    let commit_res = update_account_commit(
        &st,
        &id,
        &body,
        &existing_row,
        &existing_extra,
        old_primary_lease_id,
        old_gp_lease_id,
        new_primary_lease.as_ref(),
        new_gp_lease.as_ref(),
        sanitized_extra,
        targeted_extra,
        extra_merge,
        unbind_gp,
        restore_requested,
        patch_disabled,
    )
    .await;
    let (has_patch, extra_gp_changed, lease_diff) = match commit_res {
        Ok(v) => v,
        Err(resp) => {
            release_acquired_opt(
                &st,
                new_primary_lease.as_ref(),
                "update_account_rollback_primary",
            )
            .await;
            release_acquired_opt(&st, new_gp_lease.as_ref(), "update_account_rollback_gp").await;
            return resp;
        }
    };
    // 落库后先 best-effort 捅所有 worker 立即同步(同 delete_account/import 的理由)，
    // 再按 Store 事务权威返回的 lease_diff 释放被替换/清除/解绑的旧租约（H5），
    // 确保 worker 优先切换至新出口后再归还旧租约
    // （旧租约已同事务登记 outbox，若后续释放失败将由后台维护任务自动重试）;
    // 解绑或经 extra 修改 google_plan_* 时同步重置 3P 运行态。
    if has_patch
        || restore_requested
        || unbind_gp
        || lease_diff.released_primary_lease_id.is_some()
        || lease_diff.released_gp_lease_id.is_some()
    {
        poke_workers_sync(&st).await;
        if unbind_gp || extra_gp_changed {
            poke_workers_reset_google_plan(&st, &id).await;
        }
    }
    release_lease_id_opt(
        &st,
        lease_diff.released_primary_lease_id.as_deref(),
        "update_account_primary_proxy_changed",
    )
    .await;
    release_lease_id_opt(
        &st,
        lease_diff.released_gp_lease_id.as_deref(),
        "update_account_gp_proxy_changed",
    )
    .await;
    match st.store.get_account(&id) {
        Ok(Some(row)) => Json(redacted_view(row, None)).into_response(),
        Ok(None) => api_error(StatusCode::NOT_FOUND, "账号不存在"),
        Err(e) => internal_error(e),
    }
}

fn compute_effective_extra(
    existing_extra: &serde_json::Map<String, serde_json::Value>,
    sanitized_extra: Option<&serde_json::Map<String, serde_json::Value>>,
    targeted_extra: &serde_json::Map<String, serde_json::Value>,
    extra_merge: bool,
    unbind_gp: bool,
) -> serde_json::Map<String, serde_json::Value> {
    let mut eff = match sanitized_extra {
        Some(incoming) => {
            let mut base = if extra_merge {
                existing_extra.clone()
            } else {
                serde_json::Map::new()
            };
            for (k, v) in incoming {
                let is_sentinel = v.as_str().is_some_and(|s| {
                    s.starts_with("***")
                        || ((k == "proxy" || k == "google_plan_proxy") && s.contains(":***@"))
                });
                if is_sentinel {
                    if let Some(old) = existing_extra.get(k) {
                        base.insert(k.clone(), old.clone());
                    }
                } else {
                    base.insert(k.clone(), v.clone());
                }
            }
            base
        }
        None => existing_extra.clone(),
    };
    for (k, v) in targeted_extra {
        eff.insert(k.clone(), v.clone());
    }
    if unbind_gp {
        for k in gw_core::account::GOOGLE_PLAN_ALL_EXTRA_KEYS {
            eff.remove(*k);
        }
    }
    eff
}

/// [`update_account`] 的提交段:合并定点字段(含新签发的代理池主/3P 租约)与 `body.extra`,
/// 补做代理池 URL 对应的 Codex 唯一性与 AGY H2 双轨对齐校验,再走带租约 CAS 与原子 3P 解绑的单事务写入。
/// 返回 `(has_patch, extra_gp_changed, 旧租约释放清单)`;`Err` 时调用方负责释放新签发的租约。
#[allow(clippy::too_many_arguments)]
async fn update_account_commit(
    st: &AdminState,
    id: &str,
    body: &UpdateAccountBody,
    existing_row: &AccountRow,
    existing_extra: &serde_json::Map<String, serde_json::Value>,
    old_primary_lease_id: Option<String>,
    old_gp_lease_id: Option<String>,
    new_primary_lease: Option<&super::egress_pool::AcquiredLease>,
    new_gp_lease: Option<&super::egress_pool::AcquiredLease>,
    sanitized_extra: Option<serde_json::Map<String, serde_json::Value>>,
    mut targeted_extra: serde_json::Map<String, serde_json::Value>,
    extra_merge: bool,
    unbind_gp: bool,
    restore_requested: bool,
    patch_disabled: Option<bool>,
) -> Result<(bool, bool, gw_store::AdminUpdateLeaseDiff), axum::response::Response> {
    if let Some(acq) = new_primary_lease {
        acq.apply_to_extra(&mut targeted_extra, false, true);
        if existing_row.provider == "kilo" {
            gw_kilo::transport::validate_proxy_url(&acq.proxy_url)
                .map_err(|e| api_error(StatusCode::BAD_REQUEST, &format!("kilo 代理 URL 无效: {e}")))?;
        }
        if existing_row.provider == "codex" {
            let will_be_enabled = if restore_requested {
                true
            } else if patch_disabled == Some(true) {
                false
            } else {
                !existing_row.disabled
            };
            let proxy = validate_codex_proxy_url(&acq.proxy_url)
                .map_err(|msg| api_error(StatusCode::BAD_REQUEST, msg))?;
            if will_be_enabled {
                check_codex_proxy_unique(&st.store, &proxy, Some(id))
                    .map_err(|msg| api_error(StatusCode::BAD_REQUEST, &msg))?;
            }
            if !body.extra.as_ref().is_some_and(|m| {
                m.get("codex_timezone")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty() && !s.starts_with("***"))
            }) {
                if let Some(tz) = acq
                    .geo
                    .iana_timezone
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| gw_core::envnorm::valid_timezone(t))
                {
                    targeted_extra.insert("codex_timezone".into(), serde_json::json!(tz));
                }
            }
        }
    }
    if let Some(acq) = new_gp_lease {
        acq.apply_to_extra(&mut targeted_extra, true, false);
    }

    let final_effective_extra = compute_effective_extra(
        existing_extra,
        sanitized_extra.as_ref(),
        &targeted_extra,
        extra_merge,
        unbind_gp,
    );
    if existing_row.provider == "agy"
        && (new_primary_lease.is_some() || new_gp_lease.is_some())
        && !unbind_gp
    {
        if let Err(msg) = validate_agy_embedded_gp_fields(
            &final_effective_extra,
            sanitized_extra.as_ref(),
            Some(existing_extra),
            true,
        ) {
            return Err(api_error(StatusCode::BAD_REQUEST, &msg));
        }
    }

    // 修改纯元数据（google_plan_priority / google_plan_client_profile / google_plan_email）只走 /sync，
    // 避免误清共享 RPM 与额度冷却窗。`google_plan_rev` 由 gw-store 写事务权威推进。
    const GP_RUNTIME_RESET_KEYS: &[&str] = &[
        "google_plan_refresh_token",
        "google_plan_dpop_key",
        "google_plan_access_token",
        "google_plan_expires_at",
        "google_plan_auth_issued_at",
        "google_plan_sub",
        "google_plan_proxy",
        "google_plan_enabled",
    ];
    let extra_gp_changed = existing_row.provider == "agy"
        && (sanitized_extra.is_some() || new_gp_lease.is_some())
        && GP_RUNTIME_RESET_KEYS
            .iter()
            .any(|k| existing_extra.get(*k) != final_effective_extra.get(*k));
    // H5: 将 body.extra 与所有定点 extra 字段合并到同一笔原子事务中写入。
    let (combined_extra_map, combined_edit) = match sanitized_extra {
        Some(mut m) => {
            for (k, v) in targeted_extra {
                m.insert(k, v);
            }
            let edit = if extra_merge {
                AccountExtraEdit::Merge
            } else {
                AccountExtraEdit::Replace {
                    allow_credential_drop: body.allow_credential_drop == Some(true),
                }
            };
            (Some(m), edit)
        }
        None if !targeted_extra.is_empty() => (Some(targeted_extra), AccountExtraEdit::Merge),
        None => (None, AccountExtraEdit::Merge),
    };
    let extra = match combined_extra_map.as_ref().map(serde_json::to_string).transpose() {
        Ok(extra) => extra,
        Err(e) => return Err(internal_error(e)),
    };
    // 主体更新 + 人工启用（清 suspend 生命周期 + epoch 递增）在同一 SQLite IMMEDIATE 事务内原子执行
    // （eliminating the non-atomic window between restore and proxy/extra edits, and committing all
    // targeted extra fields atomically with body.extra）。
    let has_patch = body.group_name.is_some()
        || body.max_concurrency.is_some()
        || patch_disabled.is_some()
        || extra.is_some();
    let mut lease_diff = gw_store::AdminUpdateLeaseDiff::default();
    if has_patch || restore_requested || unbind_gp {
        let patch = AccountPatch {
            group_name: body.group_name.clone(),
            max_concurrency: body.max_concurrency,
            disabled: patch_disabled,
            extra,
        };
        let atomic_opts = EgressAdminUpdateOptions {
            unbind_google_plan: unbind_gp,
            expected_state: Some(ExpectedAccountEgressState {
                created_at: existing_row.created_at,
                primary_lease_id: old_primary_lease_id,
                gp_lease_id: old_gp_lease_id,
            }),
            enqueue_outbox: true,
        };
        match st.store.update_account_admin_atomic(
            id,
            &patch,
            Some(combined_edit),
            restore_requested,
            &atomic_opts,
        ) {
            Ok((UpdateAccountOutcome::CredentialDrop { field }, _)) => {
                return Err(api_error(StatusCode::BAD_REQUEST, &format!(
                    "PATCH extra 是整体替换,新 extra 会丢掉已有的凭据字段 \u{60}{field}\u{60}。若只想改个别字段,请用 extra_merge: true 或对应定点字段;确要清空该凭据,请加 allow_credential_drop: true。"
                )));
            }
            Ok((UpdateAccountOutcome::Ok, diff)) => {
                lease_diff = diff;
            }
            Ok((UpdateAccountOutcome::NodeLocked, _)) => {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "号所属子机不可修改:同一个号的令牌只能有一个持有者。要换子机,请删号后在新子机重新登录。",
                ));
            }
            Ok((UpdateAccountOutcome::ProxyAlignmentConflict(msg), _)) => {
                return Err(api_error(StatusCode::CONFLICT, &msg));
            }
            Ok((UpdateAccountOutcome::NotFound, _)) => {
                return Err(api_error(StatusCode::NOT_FOUND, "账号不存在"));
            }
            Ok((UpdateAccountOutcome::CrossOwner { group, existing, incoming }, _)) => {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    &format!(
                        "改归属会让分组 {group} 同时属于两个 owner({existing} 与 {incoming})\
                         ——组内优先级将不再是全局排序。请先把该号移出 {group},或连同该组其余成员一起迁移。"
                    ),
                ));
            }
            Ok((UpdateAccountOutcome::CodexProxyConflict { owner, proxy_key }, _)) => {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    &format!(
                        "出口代理 {proxy_key} 已被启用中的 Codex 账号 `{owner}` 占用，禁止多个启用中的 Codex 账号共享同一出口"
                    ),
                ));
            }
            Ok((UpdateAccountOutcome::DuplicateRefreshToken { owner }, _)) => {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    &format!(
                        "该 Codex refresh_token 已被启用中的账号 `{owner}` 持有，禁止重复启用"
                    ),
                ));
            }
            Ok((UpdateAccountOutcome::InvalidCodexProxy { reason }, _)) => {
                return Err(api_error(StatusCode::BAD_REQUEST, &reason));
            }
            Ok((UpdateAccountOutcome::LeaseConflict, _)) => {
                return Err(api_error(
                    StatusCode::CONFLICT,
                    "账号在更新代理期间已被并发修改，请刷新后重试",
                ));
            }
            Err(e) => return Err(account_write_error(e)),
        }
    }
    Ok((has_patch, extra_gp_changed, lease_diff))
}

async fn delete_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
) -> axum::response::Response {
    match st.store.delete_account_returning_row(&id) {
        Ok(Some(row)) => {
            let is_dario = row.provider == "claude-dario";
            let node = row_node(&row.extra);
            let primary_lease_id = super::egress_pool::extract_extra_str(
                &row.extra,
                super::egress_pool::EXTRA_EGRESS_LEASE_ID,
            );
            let gp_lease_id = super::egress_pool::extract_extra_str(
                &row.extra,
                super::egress_pool::EXTRA_GP_EGRESS_LEASE_ID,
            );
            // 立即让 worker 从内存移除(审查 Skeptic#4/Minimalist#5):否则删除后
            // 至多 30s 内该账号仍可能被 chat 选中,与"已删除"语义冲突。
            poke_workers_sync(&st).await;
            // 释放该账号持有的外部代理池租约（已随删号同事务登记 outbox，失败时后台自动重试）。
            release_lease_id_opt(&st, primary_lease_id.as_deref(), "delete_account_primary").await;
            release_lease_id_opt(&st, gp_lease_id.as_deref(), "delete_account_gp").await;
            // claude-dario:令牌在该号的 dario 进程里,一并让管理器停进程、删凭证目录。
            // best-effort:管理器不可达只告警,号在 caio 侧已删,不会再被路由到。
            if let Some(node) = &node {
                super::nodes::delete_on_node(&st, node, &id).await;
            } else if is_dario {
                let d = &st.yaml_config.dario;
                let base = if d.sidecar_url.trim().is_empty() { gw_dario::DEFAULT_SUPERVISOR_URL } else { d.sidecar_url.as_str() };
                if let Err(e) = gw_dario::supervisor::delete_account(base, &d.api_key, &id).await {
                    tracing::warn!(account = %id, error = %e, "dario 管理器删号失败(需手动 DELETE /accounts/:id)");
                }
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(None) => api_error(StatusCode::NOT_FOUND, "账号不存在"),
        Err(e) => internal_error(e),
    }
}

/// 号所属子机(extra JSON 里的 `dario_node`)。
pub(crate) fn row_node(extra: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(extra)
        .ok()?
        .get(gw_core::node::NODE_EXTRA_KEY)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// best-effort 捅所有 worker 立即从 DB 同步账号集(导入/删除后消除 30s 生效窗口)。
/// 失败仅 debug log:worker 自己的 30s 周期 sync 兜底。
pub(super) async fn poke_workers_sync(st: &AdminState) {
    st.invalidate_router_scopes();
    let fanout = st.workers.iter().map(|w| {
        let http = st.http.clone();
        let url = format!("http://{}/sync", w.listen);
        let instance = w.instance;
        async move {
            if let Err(e) = http.post(&url).send().await {
                tracing::debug!(instance, "sync 扇出失败(worker 离线?): {e}");
            }
        }
    });
    futures::future::join_all(fanout).await;
}

/// 运行态聚合:并发拉各 worker 的 `/health`(单个 2s 超时),离线 worker 标 `online:false`。
/// 并发使最坏耗时 ≈ 单个超时,而非随离线 worker 数串行累加;join_all 保持 worker 顺序。
async fn runtime(State(st): State<AdminState>) -> axum::response::Response {
    let fetches = st.workers.iter().map(|w| {
        let http = st.http.clone();
        async move {
            let url = format!("http://{}/health", w.listen);
            match http.get(&url).send().await {
                Ok(resp) => match resp.json::<serde_json::Value>().await {
                    Ok(v) => serde_json::json!({
                        "instance": w.instance,
                        "group": w.account_group,
                        "online": true,
                        "accounts_status": v.get("accounts_status").cloned()
                            .unwrap_or(serde_json::Value::Array(vec![])),
                        // 排队实况:面板要显示"当前排队 N / 容量 M"。
                        "queue": v.get("queue").cloned().unwrap_or(serde_json::Value::Null),
                        // 批量任务拦截实况(见 worker::gates::batch_guard);旧镜像 worker 没有这块 → null。
                        "batch_guard": v.get("batch_guard").cloned().unwrap_or(serde_json::Value::Null),
                    }),
                    Err(e) => {
                        tracing::warn!(instance = w.instance, "worker /health 响应解析失败: {e}");
                        serde_json::json!({
                            "instance": w.instance, "group": w.account_group, "online": false,
                        })
                    }
                },
                Err(e) => {
                    tracing::debug!(instance = w.instance, "worker 不在线: {e}");
                    serde_json::json!({
                        "instance": w.instance, "group": w.account_group, "online": false,
                    })
                }
            }
        }
    });
    let out = futures::future::join_all(fetches).await;
    Json(out).into_response()
}

#[derive(serde::Deserialize, Default)]
struct ResetAccountQuery {
    #[serde(default)]
    force: bool,
}

/// `POST /accounts/{id}/reset` —— 人工救号:清该账号在 worker 内存里的运行时
/// 禁用/冷却/失败计数(quota_exhausted、invalid_refresh_token、too_many_failures
/// 等均立即解除;配置层 disabled 不动)。
/// 对 Codex `invalid_refresh_token` 未换凭据时 worker 返回 409 Conflict 防盲目复活（传 `?force=true` 可覆盖）。
async fn reset_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<ResetAccountQuery>,
) -> axum::response::Response {
    if let Err(msg) = validate_account_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    let suffix = if query.force { "?force=true" } else { "" };
    let fanout = st.workers.iter().map(|w| {
        let http = st.http.clone();
        let id = id.clone();
        let suffix = suffix.to_owned();
        async move {
            let url = format!("http://{}/accounts/{}/reset{suffix}", w.listen, id);
            match http.post(&url).send().await {
                Ok(resp) if resp.status().is_success() => Ok(Some(w.instance)),
                Ok(resp) if resp.status() == StatusCode::CONFLICT => {
                    let body = resp.text().await.unwrap_or_default();
                    let msg = serde_json::from_str::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(ToOwned::to_owned))
                        .unwrap_or_else(|| "账号刷新令牌已永久失效且凭据未更新，拒绝盲目重置".to_owned());
                    Err(msg)
                }
                Ok(_) => Ok(None), // 404 = 账号不在该 worker 组
                Err(e) => {
                    tracing::debug!(instance = w.instance, "reset 扇出失败(worker 离线?): {e}");
                    Ok(None)
                }
            }
        }
    });
    let mut hits: Vec<u32> = Vec::new();
    let mut conflict_msg: Option<String> = None;
    for res in futures::future::join_all(fanout).await {
        match res {
            Ok(Some(inst)) => hits.push(inst),
            Ok(None) => {}
            Err(msg) => {
                conflict_msg.get_or_insert(msg);
            }
        }
    }
    if let Some(msg) = conflict_msg {
        return api_error(StatusCode::CONFLICT, &msg);
    }
    if hits.is_empty() {
        return api_error(
            StatusCode::NOT_FOUND,
            "没有 worker 持有该账号(账号不存在、worker 离线或组未被任何 worker 绑定)",
        );
    }
    Json(serde_json::json!({"reset": true, "account_id": id, "workers": hits})).into_response()
}

/// `POST /accounts/{id}/refresh` —— 人工**强制刷新该账号 token**(rt→at 换一次,仅刷新,
/// **不**发 chat → 不触发风控,见 no-chat-test-on-real-accounts 记忆)。
///
/// 与 reset 不同,refresh 有副作用(滚动 refresh_token),故**顺序**询问各 worker。
/// 各 worker 三种回应:
/// - 2xx:持有方刷新成功 → **立即**返回(成功才滚 token,故绝不会刷到第二个 worker);
/// - 404:不持有此账号 → 问下一个 worker;
/// - 其他(502/400):持有方尝试了但上游刷新失败(失败不滚 token,安全)→ 记下首个错误,
///   继续问后面的 worker,看重复持有窗口里是否有别的 worker 能成功(审查 Skeptic#3/Architect#4)。
///
/// 扫完仍无成功:有错误则透出首个错误(而非误报“无人持有”),否则全 404 → 404。
async fn refresh_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(msg) = validate_account_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    // 长超时 client:worker 侧要真走代理打上游刷新 token(及 agy 首次握手),2s 的 st.http
    // 会把正常代理延迟误判成 worker 离线(同 quota_account / models_account)。
    let http = match control_plane_http() {
        Ok(c) => c,
        Err(e) => return internal_error(anyhow::anyhow!("扇出 http 客户端构造失败: {e}")),
    };
    let mut first_error: Option<(u16, String)> = None;
    for w in st.workers.iter() {
        let url = format!("http://{}/accounts/{}/refresh", w.listen, id);
        let resp = match http.post(&url).send().await {
            Ok(resp) => resp,
            Err(e) => {
                tracing::debug!(instance = w.instance, "refresh 扇出失败(worker 离线?): {e}");
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status == 404 {
            continue; // 该 worker 不持有此账号。
        }
        let body = resp.json::<serde_json::Value>().await.ok();
        if (200..300).contains(&status) {
            return Json(
                body.unwrap_or_else(|| serde_json::json!({"refreshed": true, "account_id": id})),
            )
            .into_response();
        }
        // 持有方尝试了但失败(未滚 token):记下首个错误,继续看后面是否有 worker 能成功。
        if first_error.is_none() {
            let msg = body
                .as_ref()
                .and_then(|b| b.pointer("/error/message"))
                .and_then(|m| m.as_str())
                .unwrap_or("刷新失败")
                .to_string();
            first_error = Some((status, msg));
        }
    }
    if let Some((status, msg)) = first_error {
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
        return api_error(code, &msg);
    }
    api_error(
        StatusCode::NOT_FOUND,
        "没有 worker 持有该账号(账号不存在、worker 离线或组未被任何 worker 绑定)",
    )
}

/// `POST /accounts/{id}/quota` —— 按需验活:让持有方 worker 确保 token 有效(必要时
/// 刷新,只读)并查一次配额(getUsageLimits)。导入对话框逐账号验活用,**绝不发 chat**。
///
/// 与 refresh 同款**顺序**扇出(虽只读,但保持同一语义最简单):
/// - 2xx:持有方查到结果 → 立即返回;
/// - 404:不持有 → 问下一个;
/// - 其他:持有方查询失败(死号/网络)→ 记首个错误继续,扫完透出(而非误报"无人持有")。
async fn quota_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(msg) = validate_account_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    // 长超时 client:worker 侧要真打上游 getUsageLimits,2s 的 st.http 会把慢响应
    // 误判成 worker 离线(见 control_plane_http 注释)。
    let http = match control_plane_http() {
        Ok(c) => c,
        Err(e) => return internal_error(anyhow::anyhow!("扇出 http 客户端构造失败: {e}")),
    };
    let mut first_error: Option<(u16, String)> = None;
    for w in st.workers.iter() {
        let url = format!("http://{}/accounts/{}/quota", w.listen, id);
        let resp = match http.post(&url).send().await {
            Ok(resp) => resp,
            Err(e) => {
                tracing::debug!(instance = w.instance, "quota 扇出失败(worker 离线?): {e}");
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status == 404 {
            continue; // 该 worker 不持有此账号。
        }
        let body = resp.json::<serde_json::Value>().await.ok();
        if (200..300).contains(&status) {
            return Json(
                body.unwrap_or_else(|| serde_json::json!({"verified": false, "account_id": id})),
            )
            .into_response();
        }
        if first_error.is_none() {
            let msg = body
                .as_ref()
                .and_then(|b| b.pointer("/error/message"))
                .and_then(|m| m.as_str())
                .unwrap_or("配额查询失败")
                .to_string();
            first_error = Some((status, msg));
        }
    }
    if let Some((status, msg)) = first_error {
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
        return api_error(code, &msg);
    }
    api_error(
        StatusCode::NOT_FOUND,
        "没有 worker 持有该账号(账号不存在、worker 离线或组未被任何 worker 绑定)",
    )
}

/// 管理员确认后的重置卡写操作。仅 404 寻找下一个 worker，投递不明时不重放。
async fn reset_card_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
    Json(request): Json<gw_core::provider::ResetCardRequest>,
) -> axum::response::Response {
    if let Err(message) = validate_account_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, message);
    }
    if let Err(message) = request.validate() {
        return api_error(StatusCode::BAD_REQUEST, message);
    }
    let http = match control_plane_http() {
        Ok(client) => client,
        Err(error) => return internal_error(error),
    };
    for worker in st.workers.iter() {
        let url = format!("http://{}/accounts/{}/reset-card", worker.listen, id);
        let response = match http
            .post(url)
            .json(&request)
            .timeout(std::time::Duration::from_secs(60))
            .send()
            .await
        {
            Ok(response) => response,
            // 投递结果未知时不向下一个 worker 重放写操作。
            Err(_) => {
                return api_error(
                    StatusCode::BAD_GATEWAY,
                    "兑换结果未确认，请沿用原请求重试，不要重复新建兑换",
                );
            }
        };
        if response.status().as_u16() == 404 {
            continue;
        }
        let code =
            StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let body = response
            .json::<serde_json::Value>()
            .await
            .unwrap_or_else(|_| {
                serde_json::json!({
                    "error": {"message": "兑换结果未确认，请沿用原请求重试"}
                })
            });
        return (code, Json(body)).into_response();
    }
    api_error(StatusCode::NOT_FOUND, "没有 worker 持有该账号")
}

/// `POST /accounts/{id}/on-demand` —— 设置该号的超额(on-demand)额度上限。
///
/// body: `{"limit_usd": 50}`(美元整数);`0`/`null` = 关闭超额。目前只有 Cursor 支持。
///
/// ⚠️ **写**操作:改的是上游账号的计费设置,开启后套餐用尽会产生真实费用。
/// 与 quota 同款顺序扇出:2xx 立即返回,404 问下一个,其余记首个错误后继续
/// (错误原文要能透出,比如未绑支付方式时上游的「Payment method required」)。
async fn on_demand_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> axum::response::Response {
    if let Err(msg) = validate_account_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    // 长超时 client:worker 侧要真打上游 SetHardLimit + 回读,2s 会误判成 worker 离线。
    let http = match control_plane_http() {
        Ok(c) => c,
        Err(e) => return internal_error(anyhow::anyhow!("扇出 http 客户端构造失败: {e}")),
    };
    let payload = body.map(|Json(v)| v).unwrap_or(serde_json::Value::Null);
    let mut first_error: Option<(u16, String)> = None;
    for w in st.workers.iter() {
        let url = format!("http://{}/accounts/{}/on-demand", w.listen, id);
        let resp = match http.post(&url).json(&payload).send().await {
            Ok(resp) => resp,
            Err(e) => {
                tracing::debug!(instance = w.instance, "on-demand 扇出失败(worker 离线?): {e}");
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status == 404 {
            continue; // 该 worker 不持有此账号。
        }
        let rbody = resp.json::<serde_json::Value>().await.ok();
        if (200..300).contains(&status) {
            return Json(
                rbody.unwrap_or_else(|| serde_json::json!({"ok": true, "account_id": id})),
            )
            .into_response();
        }
        if first_error.is_none() {
            let msg = rbody
                .as_ref()
                .and_then(|b| b.pointer("/error/message"))
                .and_then(|m| m.as_str())
                .unwrap_or("超额额度设置失败")
                .to_string();
            first_error = Some((status, msg));
        }
    }
    if let Some((status, msg)) = first_error {
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
        return api_error(code, &msg);
    }
    api_error(
        StatusCode::NOT_FOUND,
        "没有 worker 持有该账号(账号不存在、worker 离线或组未被任何 worker 绑定)",
    )
}

/// `POST /accounts/{id}/models` —— 用该账号拉一次上游模型目录并落库。
///
/// 拿 `rateMultiplier` 定价、拿逐模型的 thinking 档位表。**只读**,不发 chat。
/// 与 quota 同款顺序扇出:2xx 立即返回,404 问下一个,其余记首个错误后继续。
/// **人工探针**扇出:钉住指定账号真发一次最小 chat,看上游到底出不出词。
///
/// `POST /accounts/{id}/probe?model=claude-opus-5`(model 缺省 `claude-haiku-4.5`)。
///
/// 为什么必须有它:`/quota` 只证明控制面凭据活着,`/models` 只证明目录里有这个模型 ——
/// **两者都不代表数据面能出词**。实测存在「有额度、目录有 opus,一发 chat 恒
/// `ModelNotAvailable`」的号。判定一个停用号能不能复活,只有真收到 delta 才算数。
///
/// ⚠️ 调用方**必须串行 + 限速**:短时高频 chat 验号历史上直接导致 `TEMPORARILY_SUSPENDED`
/// (见 memory caio-kiro-key-suspend-lesson)。本端点单次 `max_tokens=16`、收到首个文本
/// delta 即断流,但**批量调用的节奏由调用方负责**,服务端不替你兜底。
async fn probe_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> axum::response::Response {
    if let Err(msg) = validate_account_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    let qs = query.filter(|q| !q.is_empty()).map(|q| format!("?{q}")).unwrap_or_default();
    // ⚠️ **不能用 `st.http`**:它是 2s 超时的管理面客户端(为的是 worker 离线时快速跳过)。
    // 探针要真发一次 chat,opus 首字节就可能十几秒 —— 用 2s 客户端必然超时,而超时在扇出
    // 循环里等价于"该 worker 离线",最终误报成「没有 worker 持有该账号」。踩过一次,别改回去。
    let probe_http = match reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(120))
        .build()
    {
        Ok(c) => c,
        Err(e) => return internal_error(anyhow::anyhow!("探针 http 客户端构造失败: {e}")),
    };
    let mut first_error: Option<(u16, String)> = None;
    for w in st.workers.iter() {
        let url = format!("http://{}/accounts/{}/probe{}", w.listen, id, qs);
        let resp = match probe_http.post(&url).send().await {
            Ok(resp) => resp,
            Err(e) => {
                tracing::debug!(instance = w.instance, "probe 扇出失败(worker 离线?): {e}");
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status == 404 {
            continue; // 该 worker 不持有此账号。
        }
        let body = resp.json::<serde_json::Value>().await.ok();
        if (200..300).contains(&status) {
            return Json(
                body.unwrap_or_else(|| serde_json::json!({"replied": false, "account_id": id})),
            )
            .into_response();
        }
        if first_error.is_none() {
            first_error = Some((status, "探针失败".to_string()));
        }
    }
    if let Some((status, msg)) = first_error {
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
        return api_error(code, &msg);
    }
    api_error(
        StatusCode::NOT_FOUND,
        "没有 worker 持有该账号(账号不存在、worker 离线或组未被任何 worker 绑定)",
    )
}

async fn models_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(msg) = validate_account_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    // 长超时 client:worker 侧要真打上游拉目录,2s 的 st.http 会把慢响应误判成
    // worker 离线(见 control_plane_http 注释)。
    let http = match control_plane_http() {
        Ok(c) => c,
        Err(e) => return internal_error(anyhow::anyhow!("扇出 http 客户端构造失败: {e}")),
    };
    let mut first_error: Option<(u16, String)> = None;
    for w in st.workers.iter() {
        let url = format!("http://{}/accounts/{}/models", w.listen, id);
        let resp = match http.post(&url).send().await {
            Ok(resp) => resp,
            Err(e) => {
                tracing::debug!(instance = w.instance, "models 扇出失败(worker 离线?): {e}");
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status == 404 {
            continue; // 该 worker 不持有此账号。
        }
        let body = resp.json::<serde_json::Value>().await.ok();
        if (200..300).contains(&status) {
            return Json(
                body.unwrap_or_else(|| serde_json::json!({"fetched": false, "account_id": id})),
            )
            .into_response();
        }
        if first_error.is_none() {
            let msg = body
                .as_ref()
                .and_then(|b| b.pointer("/error/message"))
                .and_then(|m| m.as_str())
                .unwrap_or("模型目录查询失败")
                .to_string();
            first_error = Some((status, msg));
        }
    }
    if let Some((status, msg)) = first_error {
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
        return api_error(code, &msg);
    }
    api_error(
        StatusCode::NOT_FOUND,
        "没有 worker 持有该账号(账号不存在、worker 离线或组未被任何 worker 绑定)",
    )
}

/// `GET /accounts/{id}/models/local` —— 账号可用模型清单(**纯本地**,worker 侧零上游)。
///
/// 与 `models_account` 同款顺序扇出(2xx 立即返回,404 问下一个,其余记首个错误后继续),
/// 区别在 worker 侧只读内存(静态目录 + 档位支持判断 + 已学模型标记),毫秒级返回,
/// 所以面板「查看模型」按钮可以随便点。
///
/// ⚠️ 这里**故意用 2s 的 `st.http`**,不用 control_plane_http:worker 侧纯本地、毫秒级,
/// 2s 不响应就说明它真的挂了/事件循环卡死 —— 串行扇出若给 30s,一个挂住的 worker 会把
/// 整个面板请求拖 30s。30s 长超时只留给真打上游的 quota/models 扇出(审查 gpt-5.6-sol)。
async fn models_local_account(
    State(st): State<AdminState>,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(msg) = validate_account_id(&id) {
        return api_error(StatusCode::BAD_REQUEST, msg);
    }
    let mut first_error: Option<(u16, String)> = None;
    for w in st.workers.iter() {
        let url = format!("http://{}/accounts/{}/models/local", w.listen, id);
        let resp = match st.http.get(&url).send().await {
            Ok(resp) => resp,
            Err(e) => {
                tracing::debug!(instance = w.instance, "models/local 扇出失败(worker 离线?): {e}");
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status == 404 {
            continue; // 该 worker 不持有此账号。
        }
        let body = resp.json::<serde_json::Value>().await.ok();
        if (200..300).contains(&status) {
            return Json(body.unwrap_or_else(|| serde_json::json!({"account_id": id})))
                .into_response();
        }
        if first_error.is_none() {
            let msg = body
                .as_ref()
                .and_then(|b| b.pointer("/error/message"))
                .and_then(|m| m.as_str())
                .unwrap_or("模型清单查询失败")
                .to_string();
            first_error = Some((status, msg));
        }
    }
    if let Some((status, msg)) = first_error {
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
        return api_error(code, &msg);
    }
    api_error(
        StatusCode::NOT_FOUND,
        "没有 worker 持有该账号(账号不存在、worker 离线或组未被任何 worker 绑定)",
    )
}

/// `GET /models/catalog` —— 读最近一次落库的模型目录(不打上游),并报出**档位漂移**。
///
/// 从未抓过 → `{"catalog": null}` 而非 404:调用方靠这个字段判断"还没拉过",
/// 不必把"没数据"和"路由不存在"混在同一个状态码里。
///
/// `effort_drift` 是关键增值:热路径的档位表是**编译期常量**,而上游随时会增删档位。
/// 目录本身只是快照,不参与发包;这个字段让"我们会发出上游不认的档位"这件事在**发生前**
/// 就能看见,而不是等线上报 400 才发现。非空 = 该改代码里的静态表了。
async fn model_catalog(State(st): State<AdminState>) -> axum::response::Response {
    let json = match st.store.get_kv(gw_store::SqliteStore::KEY_MODEL_CATALOG) {
        Ok(Some(j)) => j,
        Ok(None) => {
            return Json(serde_json::json!({"catalog": serde_json::Value::Null})).into_response()
        }
        Err(e) => return internal_error(e),
    };
    let value = match serde_json::from_str::<serde_json::Value>(&json) {
        Ok(v) => v,
        // 库里存着但解析不了(手改过 / 旧格式):当没有,别 500 掉整个面板。
        Err(e) => {
            tracing::warn!("模型目录解析失败,按未抓取处理: {e}");
            return Json(serde_json::json!({"catalog": serde_json::Value::Null})).into_response();
        }
    };
    let drift = gw_kiro::converter::effort_drift(&extract_effort_triples(&value));
    Json(serde_json::json!({"catalog": value, "effort_drift": drift})).into_response()
}

/// 从落库的目录 JSON 里抽出 `(modelId, effortLevels, defaultEffortLevel)` 三元组。
/// 形状对不上的条目直接跳过 —— 漂移检测是辅助信号,不该因为一条脏数据就报错。
fn extract_effort_triples(catalog: &serde_json::Value) -> Vec<(String, Vec<String>, Option<String>)> {
    catalog
        .get("models")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m.get("model_id")?.as_str()?.to_string();
                    let levels = m
                        .get("effort_levels")
                        .and_then(|l| l.as_array())
                        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                        .unwrap_or_default();
                    let default = m
                        .get("default_effort_level")
                        .and_then(|d| d.as_str())
                        .map(str::to_string);
                    Some((id, levels, default))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::normalize_model_allowlist;
    use crate::admin::tests_support::{app, app_with_workers, req};

    pub(super) async fn json_body(resp: axum::response::Response) -> serde_json::Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn import_json_for(emails: &[&str]) -> String {
        let accounts: Vec<serde_json::Value> = emails
            .iter()
            .enumerate()
            .map(|(index, email)| {
                serde_json::json!({
                    "email": email,
                    "credentials": {"refreshToken": format!("rt-{index}"), "provider": "BuilderId"}
                })
            })
            .collect();
        serde_json::json!({"accounts": accounts}).to_string()
    }

    #[tokio::test]
    async fn accounts_require_admin_token() {
        let (app, _) = app();
        let r = Request::builder()
            .method("GET")
            .uri("/accounts")
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.oneshot(r).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn export_kiro_account_requires_admin_and_returns_importable_credentials() {
        let (app, store) = app();
        store.create_account("test-key", "", "kiro", 2,
            r#"{"kiro_api_key":"ksk_fixture","api_region":"us-east-1","refresh_token":"stale","proxy":"http://example.test:8080"}"#,
        ).unwrap();
        store.create_account("test-oauth", "", "kiro", 2,
            r#"{"refresh_token":"fixture-refresh","client_id":"fixture-id","client_secret":"fixture-secret","auth_method":"idc"}"#,
        ).unwrap();
        let path = "/accounts/test-key/export";
        let anonymous = Request::builder().method("POST").uri(path)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"format":"key"}"#)).unwrap();
        assert_eq!(app.clone().oneshot(anonymous).await.unwrap().status(), StatusCode::UNAUTHORIZED);

        let response = app.clone().oneshot(req("POST", path, Some(r#"{"format":"key"}"#))).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(json_body(response).await["data"], "ksk_fixture");

        let response = app.clone().oneshot(req("POST", path, Some(r#"{"format":"json"}"#))).await.unwrap();
        let data = json_body(response).await;
        let export = serde_json::from_str::<serde_json::Value>(data["data"].as_str().unwrap()).unwrap();
        assert!(export[0].get("proxy").is_none());
        assert!(export[0].get("refresh_token").is_none());
        let imported = gw_kiro::import::parse_accounts_export(&export).unwrap();
        assert_eq!(imported[0].extra["kiro_api_key"], "ksk_fixture");

        let path = "/accounts/test-oauth/export";
        let response = app.clone().oneshot(req("POST", path, Some(r#"{"format":"json"}"#))).await.unwrap();
        let data = json_body(response).await;
        let export = serde_json::from_str(data["data"].as_str().unwrap()).unwrap();
        let imported = gw_kiro::import::parse_accounts_export(&export).unwrap();
        assert_eq!(imported[0].account_id, "test-oauth");
        assert_eq!(imported[0].extra["refresh_token"], "fixture-refresh");
        assert_eq!(app.oneshot(req("POST", path, Some(r#"{"format":"key"}"#))).await.unwrap().status(), StatusCode::BAD_REQUEST);
    }

    /// 账号列表必须带上**成员边** —— 前端账号页靠它显示"这个号在哪几个组、各排第几",
    /// 也是编辑弹窗做差集的基线。少了它就回到 2026-07-29 那种局面:号看着可用,
    /// 实际只挂在一个没有流量的组里,白放一天没人发现。
    #[tokio::test]
    async fn list_accounts_carries_memberships_in_stable_order() {
        let (app, store) = app();
        for g in ["G0", "ZED", "GLOW"] {
            store.create_group(g, "", "").unwrap();
        }
        store.create_account("kiro-01", "G0", "kiro", 2, "{}").unwrap();
        // 反字典序写入,证明返回顺序来自排序而非插入顺序。
        store.upsert_membership("kiro-01", "ZED", 100).unwrap();
        store.upsert_membership("kiro-01", "GLOW", 0).unwrap();

        let v = json_body(app.clone().oneshot(req("GET", "/accounts", None)).await.unwrap()).await;
        let row = &v.as_array().unwrap()[0];
        assert_eq!(
            row["groups"],
            serde_json::json!([
                { "name": "G0", "priority": 100 },
                { "name": "GLOW", "priority": 0 },
                { "name": "ZED", "priority": 100 },
            ]),
            "组名升序 + 组内优先级逐条对上"
        );

        // 反向断言:删掉一条边,那个组不得再出现。
        assert!(store.remove_membership("kiro-01", "GLOW").unwrap());
        let v = json_body(app.clone().oneshot(req("GET", "/accounts", None)).await.unwrap()).await;
        let groups = v[0]["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert!(
            !groups.iter().any(|g| g["name"] == "GLOW"),
            "已删的成员边不得继续出现在列表里"
        );

        // 顶层 priority(=extra.priority)仍在,但只是导入种子;它与成员边的优先级
        // **不是一回事**,前端不得拿它当排序依据。
        assert_eq!(v[0]["priority"], 100);
    }

    #[tokio::test]
    async fn account_crud_roundtrip_with_redaction() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store.create_group("G1", "", "").unwrap();
        // 创建(带敏感 extra)。
        let body = r#"{"account_id":"kiro-01","group":"G0","max_concurrency":2,
            "extra":{"refresh_token":"rt-secret-12345678","region":"us-east-1"}}"#;
        let resp = app.clone().oneshot(req("POST", "/accounts", Some(body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let v = json_body(resp).await;
        assert_eq!(v["account_id"], "kiro-01");
        assert_eq!(v["group_name"], "G0");
        assert_eq!(v["provider"], "kiro", "缺省 provider = kiro");
        let rt = v["extra"]["refresh_token"].as_str().unwrap();
        assert!(!rt.contains("rt-secret"), "refresh_token 必须脱敏,实际 {rt}");
        assert!(rt.ends_with("5678"), "保尾 4 位便于识别");
        assert_eq!(v["extra"]["region"], "us-east-1", "非敏感字段原样");
        // 库里存的是完整值(worker 要用)。
        let raw = store.get_account("kiro-01").unwrap().unwrap();
        assert!(raw.extra.contains("rt-secret-12345678"));

        // 重复 409;非法 id 400。
        let resp = app.clone().oneshot(req("POST", "/accounts", Some(body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts", Some(r#"{"account_id":"bad id/x"}"#)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 列表也脱敏。
        let resp = app.clone().oneshot(req("GET", "/accounts", None)).await.unwrap();
        let v = json_body(resp).await;
        assert!(!v[0]["extra"]["refresh_token"].as_str().unwrap().contains("rt-secret"));

        // PATCH:禁用 + 换组,extra 不动。
        let resp = app
            .clone()
            .oneshot(req(
                "PATCH",
                "/accounts/kiro-01",
                Some(r#"{"disabled":true,"group_name":"G1"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = json_body(resp).await;
        assert_eq!(v["disabled"], true);
        assert_eq!(v["group_name"], "G1");
        let raw = store.get_account("kiro-01").unwrap().unwrap();
        assert!(raw.extra.contains("rt-secret-12345678"), "PATCH 未传 extra 不得改凭据");

        // PATCH 不存在 404;删除;二次删除 404。
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/ghost", Some(r#"{"disabled":true}"#)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let resp = app.clone().oneshot(req("DELETE", "/accounts/kiro-01", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let resp = app.oneshot(req("DELETE", "/accounts/kiro-01", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn rejects_nonexistent_group() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        // 创建账号挂不存在的组 → 400(防幽灵分组)。
        let resp = app
            .clone()
            .oneshot(req(
                "POST",
                "/accounts",
                Some(r#"{"account_id":"kiro-g","group":"G0-typo"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        // PATCH 到不存在的组同样 400。
        store.create_account("kiro-g", "G0", "kiro", 1, "{}").unwrap();
        let resp = app
            .oneshot(req(
                "PATCH",
                "/accounts/kiro-g",
                Some(r#"{"group_name":"GO"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn patch_extra_masked_sentinel_preserves_original() {
        let (app, store) = app();
        store
            .create_account(
                "kiro-rot",
                "",
                "kiro",
                1,
                r#"{"refresh_token":"rt-original-9999","client_secret":"cs-keep-1234","region":"eu"}"#,
            )
            .unwrap();
        // 模拟前端整块回传:轮换 refresh_token,其余敏感字段还是脱敏形态。
        let body = r#"{"extra":{"refresh_token":"rt-rotated-8888","client_secret":"***1234","region":"eu"}}"#;
        let resp = app
            .oneshot(req("PATCH", "/accounts/kiro-rot", Some(body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let raw = store.get_account("kiro-rot").unwrap().unwrap();
        assert!(raw.extra.contains("rt-rotated-8888"), "新 token 应写入");
        assert!(raw.extra.contains("cs-keep-1234"), "脱敏哨兵字段必须保留原值");
        assert!(!raw.extra.contains("***"), "哨兵本身不得落库");
    }

    #[tokio::test]
    async fn patch_extra_replace_dropping_credentials_rejected() {
        // 2026-09-08 bot2 事故回归:只想补一个字段却用替换语义,凭据被静默抹掉。
        let (app, store) = app();
        store
            .create_account(
                "cur-guard",
                "",
                "cursor",
                1,
                r#"{"access_token":"at-live","refresh_token":"rt-live"}"#,
            )
            .unwrap();
        let resp = app
            .clone()
            .oneshot(req(
                "PATCH",
                "/accounts/cur-guard",
                Some(r#"{"extra":{"pool":"bot"}}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "丢凭据的替换必须 400");
        let raw = store.get_account("cur-guard").unwrap().unwrap();
        assert!(raw.extra.contains("rt-live"), "被拒后 DB 凭据必须原样");
        // 显式确认后才允许清空凭据。
        let resp = app
            .oneshot(req(
                "PATCH",
                "/accounts/cur-guard",
                Some(r#"{"extra":{"pool":"bot"},"allow_credential_drop":true}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let raw = store.get_account("cur-guard").unwrap().unwrap();
        assert!(!raw.extra.contains("rt-live"), "确认后替换生效");
    }

    #[tokio::test]
    async fn patch_extra_merge_preserves_credentials() {
        // 合并模式:只传要补的键,凭据原样保留(部分更新的安全通道)。
        let (app, store) = app();
        store
            .create_account(
                "cur-merge",
                "",
                "cursor",
                1,
                r#"{"access_token":"at-live","refresh_token":"rt-live","region":"us"}"#,
            )
            .unwrap();
        let resp = app
            .oneshot(req(
                "PATCH",
                "/accounts/cur-merge",
                Some(r#"{"extra":{"pool":"bot"},"extra_merge":true}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let extra = store.get_account("cur-merge").unwrap().unwrap().extra;
        let v: serde_json::Value = serde_json::from_str(&extra).unwrap();
        assert_eq!(v["pool"], "bot", "新键并入");
        assert_eq!(v["refresh_token"], "rt-live", "凭据保留");
        assert_eq!(v["region"], "us", "未传字段保留");
    }

    #[tokio::test]
    async fn patch_extra_replace_with_new_credentials_passes_guard() {
        // 正当的凭据轮换(新 extra 自带新凭据)不受守卫影响。
        let (app, store) = app();
        store
            .create_account(
                "cur-rot",
                "",
                "cursor",
                1,
                r#"{"access_token":"at-old","refresh_token":"rt-old","region":"us"}"#,
            )
            .unwrap();
        let resp = app
            .oneshot(req(
                "PATCH",
                "/accounts/cur-rot",
                Some(r#"{"extra":{"access_token":"at-new","refresh_token":"rt-new"}}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let extra = store.get_account("cur-rot").unwrap().unwrap().extra;
        assert!(extra.contains("rt-new"));
        assert!(!extra.contains("region"), "替换语义:未传字段按约定被换掉");
    }

    #[tokio::test]
    async fn redaction_handles_non_ascii_secret() {
        let (app, store) = app();
        store
            .create_account("kiro-cn", "", "kiro", 1, r#"{"password":"秘密口令一二三四"}"#)
            .unwrap();
        // 字节切片会 panic;按字符脱敏必须正常返回(审查 Minimalist#5)。
        let resp = app.oneshot(req("GET", "/accounts", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = json_body(resp).await;
        let masked = v[0]["extra"]["password"].as_str().unwrap();
        assert!(masked.starts_with("***"));
        assert!(masked.contains("一二三四"), "保尾 4 个字符,实际 {masked}");
    }

    #[tokio::test]
    async fn redaction_covers_api_key_fields() {
        let (app, store) = app();
        store
            .create_account("kiro-ak", "", "kiro", 1, r#"{"kiro_api_key":"ksk-super-secret-9999"}"#)
            .unwrap();
        let resp = app.oneshot(req("GET", "/accounts", None)).await.unwrap();
        let v = json_body(resp).await;
        let masked = v[0]["extra"]["kiro_api_key"].as_str().unwrap();
        // kiro_api_key 不含 token/secret/password,必须靠 "key" 规则脱敏,否则明文泄漏。
        assert!(masked.starts_with("***"), "kiro_api_key 必须脱敏,实际 {masked}");
        assert!(!masked.contains("ksk-super-secret"), "明文不得出现:{masked}");
    }

    #[tokio::test]
    async fn import_creates_account_with_machine_id() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        // KiroManager 导出(单 Enterprise 号),json 以字符串形式传入。
        let export = serde_json::json!({
            "version": "1.7.5",
            "accounts": [{
                "email": "newco@example.com",
                "machineId": "a".repeat(64),
                "credentials": {
                    "refreshToken": "rt-export-aaa",
                    "accessToken": "at-export",
                    "clientId": "cid", "clientSecret": "csecret",
                    "region": "us-east-1", "provider": "Enterprise",
                    "profileArn": "arn:aws:codewhisperer:us-east-1:1:profile/X"
                },
                "subscription": {"title": "KIRO POWER"}
            }]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.clone().oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = json_body(resp).await;
        assert_eq!(v["created"], 1);
        assert_eq!(v["items"][0]["account_id"], "newco-example.com");
        assert_eq!(v["items"][0]["has_machine_id"], true);
        // 库里:machineId 等关键字段落库,client_secret/refresh_token 是完整值。
        let row = store.get_account("newco-example.com").unwrap().unwrap();
        assert!(row.extra.contains(&"a".repeat(64)), "machineId 必须落库");
        assert!(row.extra.contains("rt-export-aaa"));
        assert!(row.extra.contains("\"client_secret\":\"csecret\""));
        assert!(row.extra.contains("\"kiro_provider\":\"enterprise\""));
        // 不得映射 auth_method(避免误触发 TokenType 头)。
        assert!(!row.extra.contains("auth_method"));
    }

    #[tokio::test]
    async fn create_with_auto_empty_pool_is_rejected_without_creating_account() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        let body = serde_json::json!({
            "account_id": "auto-empty",
            "group": "G0",
            "egress": "auto"
        })
        .to_string();
        let resp = app
            .oneshot(req("POST", "/accounts", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(
            store.get_account("auto-empty").unwrap().is_none(),
            "空池不得落一个直连账号"
        );
    }

    #[tokio::test]
    async fn create_with_out_of_range_egress_is_rejected_without_creating_account() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store.upsert_settings(r#"{"egress_pool":["http://egress-a"]}"#).unwrap();
        let body = serde_json::json!({
            "account_id": "index-out-of-range",
            "group": "G0",
            "egress": "1"
        })
        .to_string();
        let resp = app
            .oneshot(req("POST", "/accounts", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let view = json_body(resp).await;
        assert!(view["error"]["message"].as_str().unwrap().contains("超出"));
        assert!(store.get_account("index-out-of-range").unwrap().is_none());
    }

    #[tokio::test]
    async fn import_with_auto_empty_pool_is_rejected_without_creating_any_account() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store.upsert_settings(r#"{"egress_pool":[]}"#).unwrap();
        let body = serde_json::json!({
            "group_name": "G0",
            "json": import_json_for(&["empty-a@example.com", "empty-b@example.com"]),
            "egress": "auto"
        })
        .to_string();
        let resp = app
            .oneshot(req("POST", "/accounts/import", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(
            store.list_accounts().unwrap().is_empty(),
            "批量导入空池失败时一个号都不能建"
        );
    }

    #[tokio::test]
    async fn import_with_out_of_range_egress_is_rejected_without_creating_any_account() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store.upsert_settings(r#"{"egress_pool":["http://egress-a"]}"#).unwrap();
        let body = serde_json::json!({
            "group_name": "G0",
            "json": import_json_for(&["index-a@example.com", "index-b@example.com"]),
            "egress": "1"
        })
        .to_string();
        let resp = app
            .oneshot(req("POST", "/accounts/import", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(
            store.list_accounts().unwrap().is_empty(),
            "批量导入索引越界时一个号都不能建"
        );
    }

    #[tokio::test]
    async fn import_auto_assigns_unique_pool_urls_within_one_round() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .upsert_settings(
                r#"{"egress_pool":["http://egress-a","http://egress-b","http://egress-c"]}"#,
            )
            .unwrap();
        let export = serde_json::json!({
            "accounts": [
                {"email": "auto-a@example.com", "machineId": "a".repeat(64),
                 "credentials": {"refreshToken": "rt-a", "provider": "BuilderId"}},
                {"email": "auto-b@example.com", "machineId": "b".repeat(64),
                 "credentials": {"refreshToken": "rt-b", "provider": "BuilderId"}},
                {"email": "auto-c@example.com", "machineId": "c".repeat(64),
                 "credentials": {"refreshToken": "rt-c", "provider": "BuilderId"}}
            ]
        });
        let body = serde_json::json!({
            "group_name": "G0",
            "json": export.to_string(),
            "egress": "auto"
        })
        .to_string();
        let resp = app
            .oneshot(req("POST", "/accounts/import", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view = json_body(resp).await;
        assert_eq!(view["created"], 3);
        let ids = [
            "auto-a-example.com",
            "auto-b-example.com",
            "auto-c-example.com",
        ];
        let proxies: Vec<String> = ids
            .iter()
            .map(|id| {
                let row = store.get_account(id).unwrap().unwrap();
                super::account_proxy(&row.extra).unwrap()
            })
            .collect();
        let unique: std::collections::HashSet<&String> = proxies.iter().collect();
        assert_eq!(
            unique.len(),
            3,
            "同批第一轮三个号必须各用一个出口: {proxies:?}"
        );
        assert!(proxies.iter().all(|proxy| {
            ["http://egress-a", "http://egress-b", "http://egress-c"].contains(&proxy.as_str())
        }));
    }

    #[tokio::test]
    async fn import_with_batch_proxy_sets_proxy_on_new_account() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        let export = serde_json::json!({
            "accounts": [{
                "email": "proxied@example.com",
                "machineId": "b".repeat(64),
                "credentials": {"refreshToken": "rt-x", "provider": "BuilderId"}
            }]
        });
        let body = serde_json::json!({
            "group_name": "G0",
            "json": export.to_string(),
            "batch_proxy": "socks5://user:pass@h:1080",
            "egress": "auto"
        })
        .to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let row = store.get_account("proxied-example.com").unwrap().unwrap();
        assert!(
            row.extra.contains("\"proxy\":\"socks5://user:pass@h:1080\""),
            "批量代理应写进 extra.proxy: {}",
            row.extra
        );
    }

    #[tokio::test]
    async fn update_proxy_url_merges_without_touching_credentials() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account(
                "acc1",
                "G0",
                "kiro",
                2,
                r#"{"refresh_token":"rt-secret","client_secret":"cs"}"#,
            )
            .unwrap();
        // 仅设 proxy_url:不带 extra,凭据必须原样保留。
        let body = serde_json::json!({"proxy_url": "http://p:8888"}).to_string();
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains("\"proxy\":\"http://p:8888\""), "proxy 应写入");
        assert!(row.extra.contains("rt-secret"), "凭据不得被定点合并冲掉");
        assert!(row.extra.contains("\"client_secret\":\"cs\""));
        // proxy_url="" 清除(写入 JSON null,resolver 视作无代理)。
        let body2 = serde_json::json!({"proxy_url": ""}).to_string();
        let resp2 = app
            .oneshot(req("PATCH", "/accounts/acc1", Some(&body2)))
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let row2 = store.get_account("acc1").unwrap().unwrap();
        assert!(row2.extra.contains("\"proxy\":null"), "清除应写 proxy:null: {}", row2.extra);
        assert!(row2.extra.contains("rt-secret"), "清除代理不得动凭据");
    }

    #[tokio::test]
    async fn update_model_allowlist_normalizes_clears_and_rejects() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account(
                "acc1",
                "G0",
                "cursor",
                2,
                r#"{"access_token":"tok-secret"}"#,
            )
            .unwrap();
        // 设置:CSV 输入 → 规范化成小写 JSON 字符串数组落库;凭据原样保留;顶层回显。
        let body =
            serde_json::json!({"model_allowlist": "Default, composer* ;GROK*"}).to_string();
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view: serde_json::Value = json_body(resp).await;
        assert_eq!(
            view["model_allowlist"],
            serde_json::json!(["default", "composer*", "grok*"]),
            "顶层应回显规范化后的数组: {view}"
        );
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(
            row.extra
                .contains(r#""model_allowlist":["default","composer*","grok*"]"#),
            "规范存储必须是小写 JSON 数组: {}",
            row.extra
        );
        assert!(row.extra.contains("tok-secret"), "凭据不得被定点合并冲掉");

        // 非法条目整单 400,库内值不动(fail-closed,不做部分应用)。
        for bad in ["*", "gr*k", "*grok", "grok 4.5!"] {
            let body = serde_json::json!({ "model_allowlist": bad }).to_string();
            let resp = app
                .clone()
                .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad:?} 应被拒绝");
        }
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(
            row.extra.contains(r#""model_allowlist":["default","composer*","grok*"]"#),
            "非法输入被拒后库内值必须不动: {}",
            row.extra
        );

        // 清除:空串 → 写 null(读侧与缺失同义 = 不限),凭据仍在。
        let body = serde_json::json!({"model_allowlist": ""}).to_string();
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(
            row.extra.contains(r#""model_allowlist":null"#),
            "清除应写 model_allowlist:null: {}",
            row.extra
        );
        assert!(row.extra.contains("tok-secret"), "清除白名单不得动凭据");
    }

    /// 驱动形态定点切换:设 `cli` → 落库 + 顶层回显;`""` → 写 null 回线协议;
    /// 认不出的值整单 400 且库内不动(fail-closed:静默收下会让 UI 显示与实际跑的
    /// 驱动不符)。全程不得碰凭据。
    #[tokio::test]
    async fn update_driver_sets_clears_and_rejects_unknown() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account("acc1", "G0", "cursor", 2, r#"{"access_token":"tok-secret"}"#)
            .unwrap();

        // 设 cli。
        let body = serde_json::json!({"driver": "cli"}).to_string();
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view: serde_json::Value = json_body(resp).await;
        assert_eq!(view["driver"], serde_json::json!("cli"), "顶层应回显 cli: {view}");
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""driver":"cli""#), "应落库: {}", row.extra);
        assert!(row.extra.contains("tok-secret"), "凭据不得被定点合并冲掉");

        // 认不出的驱动名:400,库内不动。
        // 注意 `wire` **不在此列**:2026-08-17 CLI 成为默认后它是合法的退出口。
        for bad in ["CLI", "WIRE", "protocol", "subprocess"] {
            let body = serde_json::json!({ "driver": bad }).to_string();
            let resp = app
                .clone()
                .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad:?} 的判定与预期不符");
        }
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""driver":"cli""#), "被拒后库内值必须不动: {}", row.extra);

        // 前后空白照常 trim 收下(不算非法)。
        for ok in ["cli ", " wire"] {
            let body = serde_json::json!({ "driver": ok }).to_string();
            let resp = app
                .clone()
                .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{ok:?} 应被 trim 收下");
        }
        // `wire` = 退回线协议,库里要真的落这个值(读侧据此退出默认驱动)。
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""driver":"wire""#), "wire 应落库: {}", row.extra);

        // 清除:空串 → null(读侧与缺失同义 = **默认**,2026-09-03 起即 inference 直连)。
        let body = serde_json::json!({"driver": ""}).to_string();
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view: serde_json::Value = json_body(resp).await;
        assert!(view["driver"].is_null(), "清除后顶层应回 null: {view}");
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""driver":null"#), "清除应写 null: {}", row.extra);
        assert!(row.extra.contains("tok-secret"), "清除驱动不得动凭据");
    }

    /// 池钉定点切换:设 `bot`/`api` → 落库 + 顶层回显;`""` → 写 null 回缺省(月池);
    /// 认不出的值整单 400 且库内不动(fail-closed,与 driver 同一纪律)。
    /// 全程不得碰凭据。
    #[tokio::test]
    async fn update_pool_sets_clears_and_rejects_unknown() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account("acc1", "G0", "cursor", 2, r#"{"access_token":"tok-secret"}"#)
            .unwrap();

        // 设 bot。
        let body = serde_json::json!({"pool": "bot"}).to_string();
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view: serde_json::Value = json_body(resp).await;
        assert_eq!(view["pool"], serde_json::json!("bot"), "顶层应回显 bot: {view}");
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""pool":"bot""#), "应落库: {}", row.extra);
        assert!(row.extra.contains("tok-secret"), "凭据不得被定点合并冲掉");

        // 认不出的池名:400,库内不动。
        for bad in ["BOT", "auto", "monthly", "sand"] {
            let body = serde_json::json!({ "pool": bad }).to_string();
            let resp = app
                .clone()
                .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad:?} 的判定与预期不符");
        }
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""pool":"bot""#), "被拒后库内值必须不动: {}", row.extra);

        // api 合法,落库。
        let body = serde_json::json!({"pool": " api "}).to_string();
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "前后空白应被 trim 收下");
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""pool":"api""#), "api 应落库: {}", row.extra);

        // 清除:空串 → null(读侧与缺失同义 = 缺省只走月池)。
        let body = serde_json::json!({"pool": ""}).to_string();
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view: serde_json::Value = json_body(resp).await;
        assert!(view["pool"].is_null(), "清除后顶层应回 null: {view}");
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""pool":null"#), "清除应写 null: {}", row.extra);
        assert!(row.extra.contains("tok-secret"), "清除池钉不得动凭据");
    }

    #[test]
    fn normalize_pool_rules() {
        assert_eq!(super::normalize_pool("").unwrap(), serde_json::Value::Null);
        assert_eq!(super::normalize_pool("  ").unwrap(), serde_json::Value::Null);
        assert_eq!(super::normalize_pool("bot").unwrap(), serde_json::json!("bot"));
        assert_eq!(super::normalize_pool(" api ").unwrap(), serde_json::json!("api"));
        assert!(super::normalize_pool("BOT").is_err(), "大小写不宽容:读侧只认小写");
        assert!(super::normalize_pool("auto").is_err(), "auto 不是钉,是月池的一部分");
        assert!(super::normalize_pool("sand").is_err(), "近义词也不收:读侧只认 bot/api");
    }

    async fn patch_acc1(app: &axum::Router, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/acc1", Some(&body.to_string())))
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    /// Kiro 端点定点切换:设 q → 落库 + 顶层回显;大写收下并规范成小写;`""` → 写 null 回默认;
    /// 认不出的值整单 400,同一请求里的并发改动也不落库;全程不碰凭据。
    #[tokio::test]
    async fn update_kiro_endpoint_sets_clears_and_rejects_unknown() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account("acc1", "G0", "kiro", 2, r#"{"refresh_token":"rt-secret"}"#)
            .unwrap();

        let (st, view) = patch_acc1(&app, serde_json::json!({"kiro_endpoint": "auto"})).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(view["kiro_endpoint"], serde_json::json!("auto"), "顶层应回显 auto: {view}");
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""kiro_endpoint":"auto""#), "应落库: {}", row.extra);
        assert!(row.extra.contains("rt-secret"), "凭据不得被定点合并冲掉");

        let (st, view) = patch_acc1(&app, serde_json::json!({"kiro_endpoint": " RESPONSES "})).await;
        assert_eq!(st, StatusCode::OK, "读侧大小写不敏感,写侧收下并规范成小写");
        assert_eq!(view["kiro_endpoint"], serde_json::json!("responses"));

        for bad in ["legacy", "amazonaws", "q.us-east-1.amazonaws.com", "q", "q-rest", "runtime"] {
            let (st, _) = patch_acc1(
                &app,
                serde_json::json!({"kiro_endpoint": bad, "max_concurrency": 9}),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{bad:?} 应被拒");
        }
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""kiro_endpoint":"responses""#), "被拒后端点不动: {}", row.extra);
        assert_eq!(row.max_concurrency, 2, "整单 400:同一请求里的并发改动也不能落库");

        let (st, view) = patch_acc1(&app, serde_json::json!({"kiro_endpoint": ""})).await;
        assert_eq!(st, StatusCode::OK);
        assert!(view["kiro_endpoint"].is_null(), "清除后顶层应回 null: {view}");
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""kiro_endpoint":null"#), "清除应写 null: {}", row.extra);
        assert!(row.extra.contains("rt-secret"));
    }

    #[tokio::test]
    async fn ksk_cli39画像回显且legacy端点在创建更新时拒绝() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account(
                "acc1",
                "G0",
                "kiro",
                2,
                r#"{"kiro_api_key":"ksk_test","kiro_endpoint":"auto"}"#,
            )
            .unwrap();
        let (st, _) = patch_acc1(&app, serde_json::json!({"kiro_endpoint":"q"})).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""kiro_endpoint":"auto""#));

        let create = |endpoint: &str| {
            serde_json::json!({
                "account_id":"acc2",
                "group":"G0",
                "provider":"kiro",
                "extra":{"kiro_api_key":"ksk_test","kiro_endpoint":endpoint}
            })
            .to_string()
        };
        let rejected = app
            .clone()
            .oneshot(req("POST", "/accounts", Some(&create("q-rest"))))
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        assert!(store.get_account("acc2").unwrap().is_none());

        let accepted = app
            .clone()
            .oneshot(req("POST", "/accounts", Some(&create("auto"))))
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::CREATED);
        let bytes = accepted.into_body().collect().await.unwrap().to_bytes();
        let view: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(view["kiro_effective_profile"], "cli_api_key_39");
        assert!(!view.to_string().contains("ksk_test"));
    }

    /// 中档优先目标负载:正数落库回显;0 = 关闭写 null;负数/超上限 400 且不落库;不碰凭据。
    /// 存量 legacy 端点的 ksk_ 号:无关字段的 PATCH 不得被挡;只有真改端点或停用→启用才校验,
    /// 且报错文案必须给出「同一请求里把 kiro_endpoint 置空」的示例。
    #[tokio::test]
    async fn ksk存量legacy端点只在改端点或启用时校验() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account(
                "acc1",
                "G0",
                "kiro",
                2,
                r#"{"kiro_api_key":"ksk_test","kiro_endpoint":"q-rest"}"#,
            )
            .unwrap();

        // 先停用(与端点无关:不得被存量 legacy 字段挡住)。
        let (st, _) = patch_acc1(&app, serde_json::json!({"disabled": true})).await;
        assert_eq!(st, StatusCode::OK, "停用不得被 legacy 端点挡住");

        // 无关字段:并发数 / 备注照常可改。
        let (st, _) = patch_acc1(&app, serde_json::json!({"max_concurrency": 5})).await;
        assert_eq!(st, StatusCode::OK, "改并发数不得被 legacy 端点挡住");
        assert_eq!(store.get_account("acc1").unwrap().unwrap().max_concurrency, 5);

        // 停用 → 启用:必须校验,且文案给出同单清空端点的示例。
        let (st, view) = patch_acc1(&app, serde_json::json!({"disabled": false})).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "启用存量 legacy 号应被拒: {view}");
        let message = view.to_string();
        assert!(
            message.contains("kiro_endpoint") && message.contains("同一请求"),
            "报错文案应给出同单清空端点的示例: {message}"
        );

        // 真改端点:旧取值已不可写(写侧白名单只留 responses / auto / generate),同样 400。
        let (st, view) = patch_acc1(&app, serde_json::json!({"kiro_endpoint": "q-rest"})).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{view}");

        // 同单清空端点后再启用:通过。
        let (st, _) =
            patch_acc1(&app, serde_json::json!({"kiro_endpoint": "", "disabled": false})).await;
        assert_eq!(st, StatusCode::OK, "同单清空端点后应可启用");
    }

    #[tokio::test]
    async fn update_preferred_load_sets_clears_and_rejects_out_of_range() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account("acc1", "G0", "kiro", 3, r#"{"refresh_token":"rt-secret"}"#)
            .unwrap();

        let (_, view) = patch_acc1(&app, serde_json::json!({})).await;
        assert!(view["preferred_load"].is_null(), "没设过应回 null: {view}");

        let (st, view) = patch_acc1(&app, serde_json::json!({"preferred_load": 1.5})).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(view["preferred_load"], serde_json::json!(1.5), "{view}");
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""preferred_load":1.5"#), "应落库: {}", row.extra);
        assert!(row.extra.contains("rt-secret"));

        for bad in [-1.0, 64.5, 1000.0] {
            let (st, _) = patch_acc1(&app, serde_json::json!({"preferred_load": bad})).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{bad} 应被拒");
        }
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""preferred_load":1.5"#), "被拒后不动: {}", row.extra);

        let (st, view) = patch_acc1(&app, serde_json::json!({"preferred_load": 0})).await;
        assert_eq!(st, StatusCode::OK);
        assert!(view["preferred_load"].is_null(), "0 = 关闭,顶层回 null: {view}");
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""preferred_load":null"#), "关闭应写 null: {}", row.extra);
    }

    #[tokio::test]
    async fn update_allow_paid_models_toggles_without_touching_credentials() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account("acc1", "G0", "kiro", 2, r#"{"refresh_token":"rt-secret"}"#)
            .unwrap();
        let (_, view) = patch_acc1(&app, serde_json::json!({})).await;
        assert_eq!(view["allow_paid_models"], serde_json::json!(false), "没设过 = 关");
        let (st, view) = patch_acc1(&app, serde_json::json!({"allow_paid_models": true})).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(view["allow_paid_models"], serde_json::json!(true));
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains(r#""allow_paid_models":true"#), "{}", row.extra);
        assert!(row.extra.contains("rt-secret"));
        let (_, view) = patch_acc1(&app, serde_json::json!({"allow_paid_models": false})).await;
        assert_eq!(view["allow_paid_models"], serde_json::json!(false));
    }

    #[test]
    fn normalize_routing_field_rules() {
        use serde_json::{json, Value};
        assert_eq!(super::normalize_kiro_endpoint("").unwrap(), Value::Null);
        assert_eq!(super::normalize_kiro_endpoint("  ").unwrap(), Value::Null);
        assert!(super::normalize_kiro_endpoint("q").is_err(), "旧端点 q 不再可写");
        assert!(super::normalize_kiro_endpoint("runtime").is_err(), "旧端点 runtime 不再可写");
        assert!(super::normalize_kiro_endpoint("q-rest").is_err(), "旧端点 q-rest 不再可写");
        assert_eq!(super::normalize_kiro_endpoint("Responses").unwrap(), json!("responses"));
        assert_eq!(super::normalize_kiro_endpoint("auto").unwrap(), json!("auto"));
        assert_eq!(super::normalize_kiro_endpoint(" Generate ").unwrap(), json!("generate"));
        assert!(super::normalize_kiro_endpoint("q rest").is_err());
        assert_eq!(super::normalize_preferred_load(0.0).unwrap(), Value::Null);
        assert_eq!(super::normalize_preferred_load(64.0).unwrap(), json!(64.0));
        assert!(super::normalize_preferred_load(-0.5).is_err());
        assert!(super::normalize_preferred_load(f64::NAN).is_err());
        assert!(super::normalize_preferred_load(f64::INFINITY).is_err());
    }

    #[tokio::test]
    async fn kiro_egress_auto_reserves_bound_endpoints() {
        let (_app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .upsert_settings(r#"{"egress_pool":["http://egress-a","http://egress-b","http://u:p@EGRESS-B:80"]}"#)
            .unwrap();
        store
            .create_account_atomic("disabled-1", "G0", "kiro", 2, true, r#"{"proxy":"http://egress-a"}"#)
            .unwrap();

        let mut picker = super::EgressPicker::build(&store, Some("auto")).unwrap();
        let chosen = picker.next_for_provider("kiro").unwrap().unwrap();
        assert_eq!(super::proxy_host_port_key(&chosen).as_deref(), Some("egress-b:80"));
        assert_eq!(picker.next_for_provider("kiro").unwrap_err(), super::KIRO_PROXY_POOL_EXHAUSTED);
    }

    #[tokio::test]
    async fn kiro_rebalance_egress_assigns_only_unused_endpoints() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .upsert_settings(
                r#"{"egress_pool":["http://egress-a","http://egress-b","http://egress-c"]}"#,
            )
            .unwrap();
        store.create_account("pinned-1", "G0", "kiro", 2, r#"{"proxy":"http://egress-a"}"#).unwrap();
        for n in 0..5 {
            store
                .create_account(&format!("direct-{n}"), "G0", "kiro", 2, "{}")
                .unwrap();
        }

        let resp = app
            .oneshot(req("POST", "/accounts/rebalance-egress", Some("{}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view = json_body(resp).await;
        assert_eq!(view["assigned"], 2);
        assert_eq!(view["skipped_kiro_collision"], 3);
        assert_eq!(view["message"], super::KIRO_PROXY_POOL_EXHAUSTED);
        let counts: Vec<u64> = view["distribution"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["count"].as_u64().unwrap())
            .collect();
        assert_eq!(counts, vec![0, 1, 1]);
        for n in 0..5 {
            let row = store.get_account(&format!("direct-{n}")).unwrap().unwrap();
            if let Some(proxy) = super::account_proxy(&row.extra) {
                assert!(["http://egress-b", "http://egress-c"].contains(&proxy.as_str()));
            }
        }
        let pinned = store.get_account("pinned-1").unwrap().unwrap();
        assert_eq!(super::account_proxy(&pinned.extra).as_deref(), Some("http://egress-a"));
    }

    #[tokio::test]
    async fn kiro_proxy_conflict_rejects_manual_create_and_update() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store.create_account("owner", "G0", "kiro", 1, r#"{"proxy":"http://example.test"}"#).unwrap();
        store.create_account("existing", "G0", "kiro", 1, "{}").unwrap();
        for (method, path, body) in [
            ("POST", "/accounts", r#"{"account_id":"new","group":"G0","extra":{"proxy":"http://u:p@EXAMPLE.TEST:80"}}"#),
            ("PATCH", "/accounts/existing", r#"{"proxy_url":"http://u:p@EXAMPLE.TEST:80"}"#),
        ] {
            let response = app.clone().oneshot(req(method, path, Some(body))).await.unwrap();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(json_body(response).await["error"]["message"], super::KIRO_PROXY_IN_USE);
        }
        assert!(store.get_account("new").unwrap().is_none());
        assert_eq!(super::account_proxy(&store.get_account("existing").unwrap().unwrap().extra), None);
    }

    #[tokio::test]
    async fn rebalance_reassign_all_requires_explicit_confirmation() {
        let (app, store) = app();
        store
            .upsert_settings(r#"{"egress_pool":["http://egress-a","http://egress-b"]}"#)
            .unwrap();
        store
            .create_account("full-a", "", "kiro", 2, r#"{"proxy":"http://outside-a"}"#)
            .unwrap();
        store.create_account("full-b", "", "kiro", 2, "{}").unwrap();
        let before: Vec<String> = ["full-a", "full-b"]
            .iter()
            .map(|id| store.get_account(id).unwrap().unwrap().extra)
            .collect();

        let body = serde_json::json!({"only_unassigned": false}).to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/rebalance-egress", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let view = json_body(resp).await;
        assert!(
            view["error"]["message"]
                .as_str()
                .unwrap()
                .contains("全量重铺会更换所有号的出口 IP,需显式确认")
        );
        for (id, extra) in ["full-a", "full-b"].iter().zip(&before) {
            assert_eq!(
                store.get_account(id).unwrap().unwrap().extra,
                *extra,
                "未确认的全量重铺不得改动任何账号"
            );
        }

        let body = serde_json::json!({
            "only_unassigned": false,
            "confirm_reassign_all": true
        })
        .to_string();
        let resp = app
            .oneshot(req("POST", "/accounts/rebalance-egress", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view = json_body(resp).await;
        assert_eq!(view["assigned"], 2);
        let distributed: u64 = view["distribution"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["count"].as_u64().unwrap())
            .sum();
        assert_eq!(distributed, 2, "distribution 必须只合计本次分配数");
        for id in ["full-a", "full-b"] {
            let row = store.get_account(id).unwrap().unwrap();
            let proxy = super::account_proxy(&row.extra).unwrap();
            assert!(["http://egress-a", "http://egress-b"].contains(&proxy.as_str()));
        }
    }


    #[test]
    fn normalize_driver_rules() {
        assert_eq!(super::normalize_driver("").unwrap(), serde_json::Value::Null);
        assert_eq!(super::normalize_driver("  ").unwrap(), serde_json::Value::Null);
        assert_eq!(super::normalize_driver("cli").unwrap(), serde_json::json!("cli"));
        assert_eq!(super::normalize_driver(" cli ").unwrap(), serde_json::json!("cli"));
        // 2026-08-17:CLI 成为默认后,`wire` 是**合法的退出口**(此前它是非法值)。
        assert_eq!(super::normalize_driver("wire").unwrap(), serde_json::json!("wire"));
        assert_eq!(super::normalize_driver(" wire ").unwrap(), serde_json::json!("wire"));
        assert!(super::normalize_driver("CLI").is_err(), "大小写不宽容:读侧只认小写");
        assert!(super::normalize_driver("WIRE").is_err(), "同上");
        assert!(super::normalize_driver("protocol").is_err(), "近义词也不收:读侧只认 wire");
    }

    /// 写侧校验函数的单元口径(与 PATCH 集成测试互补:这里穷举纯函数分支)。
    #[test]
    fn normalize_model_allowlist_rules() {
        // 空 / 纯分隔符 → null(清除)。
        assert_eq!(normalize_model_allowlist("").unwrap(), serde_json::Value::Null);
        assert_eq!(normalize_model_allowlist("  , ; ").unwrap(), serde_json::Value::Null);
        // 规范化:小写、去空白、逗号/分号/空白混合分隔都收。
        assert_eq!(
            normalize_model_allowlist("Default composer*,GROK-4.5;claude-*").unwrap(),
            serde_json::json!(["default", "composer*", "grok-4.5", "claude-*"])
        );
        // 裸 `*`、通配符不在末尾、非法字符 → Err。
        assert!(normalize_model_allowlist("*").is_err());
        assert!(normalize_model_allowlist("default,*").is_err());
        assert!(normalize_model_allowlist("gr*k").is_err());
        assert!(normalize_model_allowlist("*grok").is_err());
        assert!(normalize_model_allowlist("grok!").is_err());
        // 非法条目不许部分应用:一个坏条目拖垮整单。
        assert!(normalize_model_allowlist("default,gr*k,grok*").is_err());
    }

    #[tokio::test]
    async fn update_priority_merges_without_touching_credentials() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account(
                "acc1",
                "G0",
                "kiro",
                2,
                r#"{"refresh_token":"rt-secret","client_secret":"cs"}"#,
            )
            .unwrap();
        // 仅设 priority:不带 extra,凭据必须原样保留;顶层视图应回显新值。
        let body = serde_json::json!({"priority": 30}).to_string();
        let resp = app
            .clone()
            .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let view: serde_json::Value = json_body(resp).await;
        assert_eq!(view["priority"].as_i64(), Some(30), "顶层 priority 应回显: {view}");
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains("\"priority\":30"), "priority 应写入 extra: {}", row.extra);
        assert!(row.extra.contains("rt-secret"), "凭据不得被定点合并冲掉");
        assert!(row.extra.contains("\"client_secret\":\"cs\""));
    }

    #[tokio::test]
    async fn view_defaults_priority_to_100_when_absent() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account("acc1", "G0", "kiro", 2, r#"{"refresh_token":"rt"}"#)
            .unwrap();
        let resp = app
            .oneshot(req("GET", "/accounts", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let list: serde_json::Value = json_body(resp).await;
        assert_eq!(
            list[0]["priority"].as_i64(),
            Some(100),
            "无 extra.priority 时顶层应回落 100: {list}"
        );
    }

    #[tokio::test]
    async fn update_extra_rotation_and_priority_together_both_apply() {
        // 同一 PATCH 同时轮换 token(整块 extra 替换)+ 改 priority(定点合并)。priority 合并
        // 硬编码在整块替换【之后】,即便 extra 里带的是打开弹窗时的旧 priority 快照,最终也应是
        // 新值 —— 锁定这个顺序不变量(审查 Low#3),防未来重排三段顺序静默退化。
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account("acc1", "G0", "kiro", 2, r#"{"refresh_token":"rt-old","priority":100}"#)
            .unwrap();
        let body = serde_json::json!({
            "extra": {"refresh_token": "rt-new", "priority": 100},
            "priority": 30
        })
        .to_string();
        let resp = app
            .oneshot(req("PATCH", "/accounts/acc1", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let row = store.get_account("acc1").unwrap().unwrap();
        assert!(row.extra.contains("rt-new"), "token 应被轮换: {}", row.extra);
        assert!(
            row.extra.contains("\"priority\":30"),
            "priority 定点合并应覆盖旧快照为 30: {}",
            row.extra
        );
    }

    /// PATCH 落库后应立即 poke worker `/sync`,消除"改配置(启用/禁用/换组)后 30s 内
    /// 按号操作(如立即验活)报『没有 worker 持有该账号』"的窗口——与 delete_account 同理。
    #[tokio::test]
    async fn update_account_pokes_workers_for_immediate_sync() {
        use axum::routing::post;
        use axum::Json;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let sync_calls = Arc::new(AtomicUsize::new(0));
        let counter = sync_calls.clone();
        let router = axum::Router::new().route(
            "/sync",
            post(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({ "ok": true }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let worker = gw_core::config::WorkerConfig {
            instance: 0,
            listen: addr.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "".to_string(),
        };

        let (app, store) = app_with_workers(vec![worker]);
        store.create_account("kiro-poke", "", "kiro", 1, "{}").unwrap();

        let resp = app
            .oneshot(req("PATCH", "/accounts/kiro-poke", Some(r#"{"disabled":false}"#)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            sync_calls.load(Ordering::SeqCst),
            1,
            "PATCH 应立即 poke worker /sync,不等 30s 周期同步"
        );
    }

    // === GET /accounts/{id}/models/local 扇出(账号可用模型清单,纯本地)===

    /// 假 worker(真 TCP 端口):GET /accounts/{id}/models/local 按指定状态码 + body 应答,
    /// `delay` 可模拟慢响应。
    async fn spawn_models_local_worker(
        status: u16,
        body: serde_json::Value,
        delay: std::time::Duration,
    ) -> gw_core::config::WorkerConfig {
        use axum::routing::get;
        use axum::Json;
        let router = axum::Router::new().route(
            "/accounts/{id}/models/local",
            get(move || {
                let body = body.clone();
                async move {
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    (axum::http::StatusCode::from_u16(status).unwrap(), Json(body))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        gw_core::config::WorkerConfig {
            instance: 0,
            listen: addr.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "".to_string(),
        }
    }

    async fn get_models_local(app: &axum::Router, id: &str) -> (StatusCode, serde_json::Value) {
        let resp = app
            .clone()
            .oneshot(req("GET", &format!("/accounts/{id}/models/local"), None))
            .await
            .unwrap();
        let status = resp.status();
        (status, json_body(resp).await)
    }

    /// 持有方 200 → 原样透出(账号的模型清单 + 目录外标记)。
    #[tokio::test]
    async fn models_local_fanout_returns_holder_response() {
        let payload = serde_json::json!({
            "account_id": "acc-1",
            "models": [
                {"id": "claude-opus-5", "display_name": "Opus 5", "supported": true,
                 "mark_remaining_secs": null, "available": true},
                {"id": "claude-haiku-4.5", "display_name": "Haiku 4.5", "supported": true,
                 "mark_remaining_secs": 1200, "available": false},
            ],
            "off_catalog_marks": [{"model": "claude-weird-9", "remaining_secs": 300}],
        });
        let w = spawn_models_local_worker(200, payload, std::time::Duration::ZERO).await;
        let (app, _store) = app_with_workers(vec![w]);
        let (status, v) = get_models_local(&app, "acc-1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["models"].as_array().unwrap().len(), 2, "清单应原样透出");
        assert_eq!(v["off_catalog_marks"][0]["model"], "claude-weird-9");
    }

    /// 404 = 不持有 → 问下一个 worker,命中后透出其应答。
    #[tokio::test]
    async fn models_local_fanout_404_falls_through_to_next_worker() {
        let w1 = spawn_models_local_worker(
            404,
            serde_json::json!({"account_id": "acc-2"}),
            std::time::Duration::ZERO,
        )
        .await;
        let w2 = spawn_models_local_worker(
            200,
            serde_json::json!({"account_id": "acc-2", "models": [], "off_catalog_marks": []}),
            std::time::Duration::ZERO,
        )
        .await;
        let (app, _store) = app_with_workers(vec![w1, w2]);
        let (status, v) = get_models_local(&app, "acc-2").await;
        assert_eq!(status, StatusCode::OK, "第一个 404 应续问第二个");
        assert_eq!(v["account_id"], "acc-2");
    }

    /// 所有 worker 都不持有(或没有 worker)→ 404「没有 worker 持有该账号」。
    #[tokio::test]
    async fn models_local_fanout_no_holder_is_404() {
        let w = spawn_models_local_worker(
            404,
            serde_json::json!({"account_id": "acc-3"}),
            std::time::Duration::ZERO,
        )
        .await;
        let (app, _store) = app_with_workers(vec![w]);
        let (status, v) = get_models_local(&app, "acc-3").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(
            v.to_string().contains("没有 worker 持有该账号"),
            "应报无人持有: {v}"
        );
    }

    /// 持有方报错(如 500)→ 透出首个错误,而不是误报「无人持有」。
    #[tokio::test]
    async fn models_local_fanout_surfaces_first_error() {
        let w = spawn_models_local_worker(
            500,
            serde_json::json!({"error": {"message": "目录读取炸了"}}),
            std::time::Duration::ZERO,
        )
        .await;
        let (app, _store) = app_with_workers(vec![w]);
        let (status, v) = get_models_local(&app, "acc-4").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(v.to_string().contains("目录读取炸了"), "错误应透出: {v}");
    }

    /// ⚠️ 回归:真打上游的扇出(quota/models)必须用长超时 client(30s,见
    /// control_plane_http)。worker 应答 > 2s 时,旧的 st.http(2s 管理面 client)会把
    /// 传输超时当成「worker 离线」,扫完误报 404「没有 worker 持有该账号」——直连同一
    /// worker 却是 200。这条用 3s 慢应答的 quota 假 worker 锁死:> 旧超时、< 新超时,
    /// 必须拿到 200。(纯本地的 models/local 扇出相反:它就该用 2s 的 st.http,
    /// 见 models_local_account 注释,故慢应答回归不打在它上面。)
    #[tokio::test]
    async fn quota_fanout_tolerates_slow_worker_beyond_2s() {
        use axum::routing::post;
        use axum::Json;
        let router = axum::Router::new().route(
            "/accounts/{id}/quota",
            post(|| async {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                Json(serde_json::json!({"verified": true, "account_id": "acc-5"}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let w = gw_core::config::WorkerConfig {
            instance: 0,
            listen: addr.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: "".to_string(),
        };
        let (app, _store) = app_with_workers(vec![w]);
        let resp = app
            .oneshot(req("POST", "/accounts/acc-5/quota", None))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "3s 慢应答不得被误判成 worker 离线(旧 2s client 会)"
        );
    }

    #[tokio::test]
    async fn import_smart_merge_backfills_machine_id_keeps_server_token() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        // 已存在账号:有服务器已 roll 的 rt,但无 machineId(正是待修复的老号)。
        store
            .create_account(
                "dave-example.com",
                "G0",
                "kiro",
                1,
                r#"{"refresh_token":"rt-server-rolled","region":"us-east-1"}"#,
            )
            .unwrap();
        // 导入同一号(email 派生同 account_id),带真机 machineId + 旧 rt。
        let export = serde_json::json!({
            "accounts": [{
                "email": "dave@example.com",
                "machineId": "b".repeat(64),
                "credentials": {"refreshToken": "rt-export-STALE", "region": "us-east-1", "provider": "BuilderId"}
            }]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = json_body(resp).await;
        assert_eq!(v["merged"], 1, "已存在 → merged");
        let row = store.get_account("dave-example.com").unwrap().unwrap();
        // machineId 被补上(关键修复)。
        assert!(row.extra.contains(&"b".repeat(64)), "machineId 应补齐");
        // 服务器已 roll 的 rt **不被**导出里的旧 rt 覆盖。
        assert!(row.extra.contains("rt-server-rolled"), "服务器 token 必须保留");
        assert!(!row.extra.contains("rt-export-STALE"), "导出里的旧 rt 不得覆盖");
        // kiro_provider 是新补的字段。
        assert!(row.extra.contains("\"kiro_provider\":\"builderid\""));
    }

    /// 对抗评审 medium#1:区号是耦合字段,合并时不能让 `api_region` 单边落地。
    /// 现账号 `region=eu-central-1` 缺 `api_region`(线上 75 个老号就是这形态),
    /// 重导一份服务区算成 us-east-1 的 JSON → 旧逻辑会补 `api_region=us-east-1`,
    /// 于是 chat(读 api_region)打美国、配额(读 region)打欧洲,两边分家且无报错。
    #[tokio::test]
    async fn import_merge_does_not_split_region_from_api_region() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account(
                "eu-example.com",
                "G0",
                "kiro",
                1,
                r#"{"kiro_api_key":"ksk_live_eu","auth_method":"api_key","region":"eu-central-1"}"#,
            )
            .unwrap();
        // 重导同一个号,但这份 JSON 只带认证区 → 服务区被算成 us-east-1。
        let export = serde_json::json!({
            "accounts": [{
                "email": "eu@example.com",
                "authMethod": "api_key",
                "kiroApiKey": "ksk_live_eu",
                "authRegion": "us-east-1",
            }]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let row = store.get_account("eu-example.com").unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(extra["region"], "eu-central-1", "已有服务区不得被覆盖");
        assert!(
            extra.get("api_region").is_none(),
            "有 region 时不得单独补 api_region,否则 chat 与配额分区不一致: {extra}"
        );
        // 认证区这类非耦合字段照旧可以补。
        assert_eq!(extra["auth_region"], "us-east-1");
    }

    /// 反面:现账号**没有** region 时,重导应把区号整组补齐 —— 这是「不删号自愈」的路径。
    #[tokio::test]
    async fn import_merge_backfills_whole_region_group_when_absent() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account(
                "noregion-example.com",
                "G0",
                "kiro",
                1,
                r#"{"kiro_api_key":"ksk_live_noregion","auth_method":"api_key"}"#,
            )
            .unwrap();
        let export = serde_json::json!({
            "accounts": [{
                "email": "noregion@example.com",
                "authMethod": "api_key",
                "kiroApiKey": "ksk_live_noregion",
                "authRegion": "us-east-1",
                "apiRegion": "eu-central-1",
            }]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let row = store.get_account("noregion-example.com").unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(extra["region"], "eu-central-1", "缺区号的老事故号应被重导修好");
        assert_eq!(extra["api_region"], "eu-central-1", "整组补齐,两边一致");
        assert_eq!(extra["auth_region"], "us-east-1");
    }

    #[tokio::test]
    async fn import_collision_does_not_merge_two_real_accounts() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        // 两个不同真号(不同 userId),email 清洗后撞同一 account_id "a-b-x.com"。
        let export = serde_json::json!({
            "accounts": [
                {"email": "a+b@x.com", "userId": "u-FIRST", "machineId": "a".repeat(64),
                 "credentials": {"refreshToken": "rt-first", "provider": "BuilderId"}},
                {"email": "a-b@x.com", "userId": "u-SECOND", "machineId": "b".repeat(64),
                 "credentials": {"refreshToken": "rt-second", "provider": "BuilderId"}}
            ]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        let v = json_body(resp).await;
        // 两个都要收进来:第二个派生 -2,绝不合并进第一个。
        assert_eq!(v["created"], 2, "撞 ID 的第二个真号要派生新 ID 收下: {v}");
        assert_eq!(v["skipped"], 0);
        let row = store.get_account("a-b-x.com").unwrap().unwrap();
        assert!(row.extra.contains("u-FIRST"), "应是第一个真号");
        assert!(!row.extra.contains("u-SECOND"), "第二个真号绝不能并进来");
        assert!(!row.extra.contains("rt-second"), "第二个号的凭据不得污染第一个");
        let second = store.get_account("a-b-x.com-2").unwrap().unwrap();
        assert!(second.extra.contains("u-SECOND") && second.extra.contains("rt-second"));
    }

    /// 2026-10-16 实案:同一个 gmail 分别用 Google / GitHub 登录 Kiro = 两个真号,
    /// userId 不同、社交号没有 client_id。老逻辑两道判据全不触发 → 整条跳过,
    /// 号白买。现在应派生 -2 收下,且**不得**写 twin_of
    ///(两个真号各有各的 token 链,借链会让两行共用一个上游账号)。
    #[tokio::test]
    async fn import_social_same_email_different_user_id_creates_both_without_twin_of() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        // 已有:GitHub 登录的那只。
        store
            .create_account(
                "dup-gmail.com",
                "G0",
                "kiro",
                1,
                r#"{"refresh_token":"rt-github","user_id":"uid-GITHUB","email":"dup@gmail.com","auth_method":"social","kiro_provider":"github"}"#,
            )
            .unwrap();
        // 导入:同邮箱、Google 登录的那只(userId 不同,无 client_id)。
        let export = serde_json::json!({
            "accounts": [{
                "email": "dup@gmail.com", "userId": "uid-GOOGLE", "provider": "Google",
                "machineId": "e".repeat(64),
                "credentials": {"refreshToken": "rt-google", "region": "us-east-1", "provider": "Google"}
            }]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        let v = json_body(resp).await;
        assert_eq!(v["created"], 1, "Google 那只必须收进来: {v}");
        assert_eq!(v["skipped"], 0, "不得再整条跳过: {v}");
        assert_eq!(v["items"][0]["derived_from"], "dup-gmail.com", "结果里要标出改名来源");
        let second = store.get_account("dup-gmail.com-2").unwrap().unwrap();
        assert!(second.extra.contains("rt-google"), "第二个号的 RT 必须全字段写入");
        assert!(second.extra.contains("uid-GOOGLE"));
        assert!(
            !second.extra.contains("twin_of"),
            "不同上游账号不得记 twin_of(借链会串凭据): {}",
            second.extra
        );
        // 原号不受影响。
        let first = store.get_account("dup-gmail.com").unwrap().unwrap();
        assert!(first.extra.contains("rt-github") && !first.extra.contains("rt-google"));
    }

    /// 重复上号(每天买号的人最常干的事):同一份导出重导,第二次应记 duplicate 而
    /// 不是 skipped —— skipped 要留给「真的没收下」(非法 ID / 派生耗尽),
    /// 两者混在一起面板上分不出哪次是真出问题了。
    #[tokio::test]
    async fn reimporting_same_export_counts_as_duplicate_not_skipped() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        let export = serde_json::json!({
            "accounts": [{
                "email": "again@gmail.com", "userId": "uid-A", "provider": "Github",
                "machineId": "a".repeat(64),
                "credentials": {"refreshToken": "rt-a", "region": "us-east-1", "provider": "Github"}
            }]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let v = json_body(
            app.clone().oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap(),
        )
        .await;
        assert_eq!(v["created"], 1, "首次应创建: {v}");

        // 原封不动再导一次:没有任何可补字段 → duplicate。
        let v = json_body(app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap())
            .await;
        assert_eq!(v["duplicate"], 1, "重复上号应记 duplicate: {v}");
        assert_eq!(v["skipped"], 0, "重复上号不得混进 skipped: {v}");
        assert_eq!(v["created"], 0);
        assert_eq!(v["items"][0]["action"], "duplicate");
    }

    /// 同邮箱的第二个真号已经按 `-2` 收下之后,**再导同一份文件不得继续派生** `-3`、`-4`。
    /// 2026-10-16 上线后实测踩到:那些重复行持有同一个上游账号的凭据、还被分到不同出口,
    /// 正是反关联最怕的形态。判据是 user_id 已在库里 —— 不管它当初是以什么 ID 收的。
    #[tokio::test]
    async fn reimporting_same_email_twin_reuses_derived_row() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account(
                "twin2-gmail.com",
                "G0",
                "kiro",
                1,
                r#"{"refresh_token":"rt-github","user_id":"uid-GITHUB","email":"twin2@gmail.com"}"#,
            )
            .unwrap();
        let export = serde_json::json!({
            "accounts": [{
                "email": "twin2@gmail.com", "userId": "uid-GOOGLE", "provider": "Google",
                "machineId": "e".repeat(64),
                "credentials": {"refreshToken": "rt-google", "region": "us-east-1", "provider": "Google"}
            }]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let v = json_body(
            app.clone().oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap(),
        )
        .await;
        assert_eq!(v["created"], 1, "首次应派生 -2: {v}");
        assert_eq!(v["items"][0]["account_id"], "twin2-gmail.com-2");

        // 再导同一份:应认出 uid-GOOGLE 已在 -2 上,不得派生 -3。
        let v = json_body(
            app.clone().oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap(),
        )
        .await;
        assert_eq!(v["created"], 0, "不得再建新号: {v}");
        assert!(store.get_account("twin2-gmail.com-3").unwrap().is_none(), "不得派生 -3");
        assert_eq!(v["items"][0]["account_id"], "twin2-gmail.com-2", "结果要指向已有那行");
        // 第三次仍然如此(重复上号是常态)。
        let v = json_body(app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap())
            .await;
        assert_eq!(v["created"], 0, "第三次也不得建新号: {v}");
        assert!(store.get_account("twin2-gmail.com-3").unwrap().is_none());
    }

    /// 老导出没带 userId 时,重导同一个号不能被误判成碰撞整条跳过 ——
    /// 必须照常合并,并把缺失的 user_id 补进库里(盲区随日常重复导入自愈)。
    #[tokio::test]
    async fn import_backfills_user_id_when_existing_row_has_none() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account(
                "old-gmail.com",
                "G0",
                "kiro",
                1,
                r#"{"refresh_token":"rt-srv","email":"old@gmail.com","auth_method":"social"}"#,
            )
            .unwrap();
        let export = serde_json::json!({
            "accounts": [{
                "email": "old@gmail.com", "userId": "uid-REAL", "provider": "Github",
                "machineId": "f".repeat(64),
                "credentials": {"refreshToken": "rt-export-STALE", "region": "us-east-1", "provider": "Github"}
            }]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        let v = json_body(resp).await;
        assert_eq!(v["merged"], 1, "同一个号应合并而不是跳过: {v}");
        assert!(store.get_account("old-gmail.com-2").unwrap().is_none(), "不得派生 -2");
        let row = store.get_account("old-gmail.com").unwrap().unwrap();
        assert!(row.extra.contains("uid-REAL"), "缺失的 user_id 要补上: {}", row.extra);
        assert!(row.extra.contains("rt-srv") && !row.extra.contains("rt-export-STALE"));
    }

    /// 孪生号(2026-09-07 实案):同邮箱不同 IdC 注册(client_id 不同)= 不同真号,
    /// 必须派生新 ID 都收进来,并在 extra 里记 twin_of 供借链自愈;
    /// 同 client_id 仅 RT 不同 = 同号旧导出,照旧合并不创新号(防垃圾号)。
    #[tokio::test]
    async fn import_twin_same_email_different_client_id_creates_both() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        // 第一只:eu 区注册。
        store
            .create_account(
                "twin-x.com",
                "G0",
                "kiro",
                1,
                r#"{"refresh_token":"rt-eu","client_id":"cid-EU","email":"twin@x.com"}"#,
            )
            .unwrap();
        // 第二只:同邮箱,us 区注册(client_id 不同)。
        let export = serde_json::json!({
            "accounts": [{
                "email": "twin@x.com", "machineId": "d".repeat(64),
                "credentials": {"refreshToken": "rt-us", "clientId": "cid-US",
                                "clientSecret": "sec-us", "region": "us-east-1", "provider": "Enterprise"}
            }]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.clone().oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = json_body(resp).await;
        assert_eq!(v["created"], 1, "孪生应创建新号: {v}");
        // 新 ID 带 -2 后缀且记 twin_of。
        let twin = store.get_account("twin-x.com-2").unwrap().unwrap();
        assert!(twin.extra.contains("rt-us"), "孪生号的 RT 必须全字段写入");
        assert!(twin.extra.contains("cid-US"), "孪生号的 client_id 写入");
        assert!(twin.extra.contains(r#""twin_of":"twin-x.com""#), "应记 twin_of: {}", twin.extra);
        // 原号不被污染。
        let first = store.get_account("twin-x.com").unwrap().unwrap();
        assert!(first.extra.contains("rt-eu") && !first.extra.contains("rt-us"));

        // 对照:同 client_id、仅 RT 不同(同号旧导出)→ 合并,不创孪生。
        let export = serde_json::json!({
            "accounts": [{
                "email": "twin@x.com",
                "credentials": {"refreshToken": "rt-eu-STALE", "clientId": "cid-EU",
                                "region": "us-east-1", "provider": "Enterprise"}
            }]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        let v = json_body(resp).await;
        assert_eq!(v["created"], 0, "同 client_id 不得创孪生: {v}");
        assert!(store.get_account("twin-x.com-3").unwrap().is_none(), "不得派生 -3");
        let first = store.get_account("twin-x.com").unwrap().unwrap();
        assert!(first.extra.contains("rt-eu"), "旧导出的死 RT 不得覆盖服务器 token");
    }

    #[tokio::test]
    async fn import_merge_never_overwrites_server_token_even_if_missing() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        // 已存在号:有 machineId,但 access_token 为空(待刷新)。
        store
            .create_account(
                "joe-x.com",
                "G0",
                "kiro",
                1,
                &serde_json::json!({"refresh_token":"rt-srv","machine_id":"c".repeat(64),"email":"joe@x.com"}).to_string(),
            )
            .unwrap();
        // 导入带 access_token —— 但 token 是"仅创建"字段,合并不得写入(消除覆盖竞态)。
        let export = serde_json::json!({"accounts": [{
            "email": "joe@x.com",
            "credentials": {"refreshToken": "rt-export", "accessToken": "at-export-STALE",
                            "region": "us-east-1", "provider": "BuilderId"}
        }]});
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        let v = json_body(resp).await;
        let row = store.get_account("joe-x.com").unwrap().unwrap();
        assert!(!row.extra.contains("at-export-STALE"), "access_token 合并时不得写入");
        assert!(!row.extra.contains("rt-export"), "refresh_token 合并时不得覆盖");
        assert!(row.extra.contains("rt-srv"), "服务器 token 保留");
        // 但非 token 身份字段(region/kiro_provider)正常补齐。
        assert!(row.extra.contains("\"kiro_provider\":\"builderid\""));
        assert_eq!(v["merged"], 1);
    }

    #[tokio::test]
    async fn import_rejects_nonexistent_group_and_bad_json() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        // 不存在的组 → 400。
        let body = serde_json::json!({"group_name": "GHOST", "json": "{}"}).to_string();
        let resp = app.clone().oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        // 非 KiroManager 格式(无 accounts)→ 400。
        let body = serde_json::json!({"group_name": "G0", "json": "{\"version\":\"x\"}"}).to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn reset_validates_id_and_404s_without_workers() {
        let (app, _) = app();
        // 非法 id → 400(不发起任何扇出)。
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/bad%2Fid/reset", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        // 无 worker 在线 → 404(运行态只存在于 worker 内存,无人持有即无可重置)。
        let resp = app
            .oneshot(req("POST", "/accounts/k1/reset", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn refresh_validates_id_and_404s_without_workers() {
        let (app, _) = app();
        // 非法 id → 400(不发起任何扇出)。
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/bad%2Fid/refresh", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        // 无 worker 在线 → 404(token 刷新发生在 worker 内存的选号池,无人持有即无可刷新)。
        let resp = app
            .oneshot(req("POST", "/accounts/k1/refresh", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn refresh_requires_admin_token() {
        let (app, _) = app();
        let r = Request::builder()
            .method("POST")
            .uri("/accounts/k1/refresh")
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.oneshot(r).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn quota_validates_id_and_404s_without_workers() {
        let (app, _) = app();
        // 非法 id → 400(不发起任何扇出)。
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/bad%2Fid/quota", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        // 无 worker 在线 → 404(配额查询发生在持有方 worker,无人持有即无可验)。
        let resp = app
            .oneshot(req("POST", "/accounts/k1/quota", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn quota_requires_admin_token() {
        let (app, _) = app();
        let r = Request::builder()
            .method("POST")
            .uri("/accounts/k1/quota")
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.oneshot(r).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn runtime_with_no_workers_returns_empty() {
        let (app, _) = app();
        let resp = app.oneshot(req("GET", "/accounts/runtime", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = json_body(resp).await;
        assert_eq!(v.as_array().unwrap().len(), 0);
    }

    // ── claude-dario 创建账号 ────────────────────────────────────────────────

    /// 提供合法 .credentials.json → 账号 extra 含 access_token,provider=claude-dario,
    /// device_id / account_uuid 为 36 字符 UUID。
    #[tokio::test]
    async fn create_dario_account_parses_credentials_json() {
        let (app, store) = app();
        let creds_json =
            r#"{"claudeAiOauth":{"accessToken":"at-test-tok","refreshToken":"rt-test-tok","expiresAt":1780531200000}}"#;
        let body = serde_json::json!({
            "account_id": "dario-01",
            "provider": "claude-dario",
            "credentials_json": creds_json,
            "max_concurrency": 1
        })
        .to_string();
        let resp = app.clone().oneshot(req("POST", "/accounts", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED, "应 201 Created");
        let v = json_body(resp).await;
        assert_eq!(v["provider"], "claude-dario", "provider 必须保留");

        // 库里存的是完整 extra(worker 要用)。
        let raw = store.get_account("dario-01").unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&raw.extra).unwrap();
        assert_eq!(extra["access_token"], "at-test-tok", "access_token 须并入");
        assert_eq!(extra["refresh_token"], "rt-test-tok", "refresh_token 须并入");

        // device_id / account_uuid 自动生成,必须是 36 字符的 UUID。
        let dev = extra["device_id"].as_str().expect("device_id 存在");
        let uid = extra["account_uuid"].as_str().expect("account_uuid 存在");
        assert_eq!(dev.len(), 36, "device_id 应为 UUID(36 字符),实际: {dev}");
        assert_eq!(uid.len(), 36, "account_uuid 应为 UUID(36 字符),实际: {uid}");
        assert_eq!(dev.chars().filter(|&c| c == '-').count(), 4, "UUID 应含 4 个连字符");
    }

    /// provider=claude-dario 但 credentials_json 为空 → 账号仍创建成功,
    /// device_id / account_uuid 依旧自动生成(操作者可稍后通过 PATCH 补凭据)。
    #[tokio::test]
    async fn create_dario_account_without_credentials_json_still_creates() {
        let (app, store) = app();
        let body = serde_json::json!({
            "account_id": "dario-02",
            "provider": "claude-dario"
        })
        .to_string();
        let resp = app.clone().oneshot(req("POST", "/accounts", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let raw = store.get_account("dario-02").unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&raw.extra).unwrap();
        let dev = extra["device_id"].as_str().expect("device_id 存在");
        assert_eq!(dev.len(), 36, "无凭证时也应生成 device_id");
    }

    /// credentials_json 格式非法 → 400,账号不落库。
    #[tokio::test]
    async fn create_dario_account_bad_credentials_json_returns_400() {
        let (app, store) = app();
        let body = serde_json::json!({
            "account_id": "dario-bad",
            "provider": "claude-dario",
            "credentials_json": r#"{"not_valid": true}"#
        })
        .to_string();
        let resp = app.clone().oneshot(req("POST", "/accounts", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "应 400");
        let resp_json = json_body(resp).await;
        let msg = resp_json["error"]["message"].as_str().unwrap_or("");
        assert!(msg.contains("credentials.json"), "错误信息应提及 credentials.json,实际: {msg}");
        assert!(store.get_account("dario-bad").unwrap().is_none(), "账号不得落库");
    }

    /// 操作者在 extra 里显式填了 device_id → 不覆盖(entry.or_insert_with 语义)。
    #[tokio::test]
    async fn create_dario_account_does_not_overwrite_explicit_device_id() {
        let (app, store) = app();
        let creds_json = r#"{"claudeAiOauth":{"accessToken":"at2","refreshToken":"rt2","expiresAt":1780531200000}}"#;
        let body = serde_json::json!({
            "account_id": "dario-03",
            "provider": "claude-dario",
            "credentials_json": creds_json,
            "extra": { "device_id": "my-explicit-device-id-0000000000000" }
        })
        .to_string();
        let resp = app.clone().oneshot(req("POST", "/accounts", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let raw = store.get_account("dario-03").unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&raw.extra).unwrap();
        assert_eq!(
            extra["device_id"].as_str().unwrap(),
            "my-explicit-device-id-0000000000000",
            "显式 device_id 不得被覆盖"
        );
    }

    // === OAuth 上号生命周期(B3 审查补测)===
    // 假 worker(真 TCP 端口):/health 报指定 provider;/oauth/exchange 按指定 HTTP 码 + body 应答;
    // /sync 恒 200(complete 成功后 best-effort 调用)。覆盖 start 预检 + complete 扇出/落库/会话保留语义。
    pub(super) async fn spawn_fake_worker(
        group: &str,
        provider: &str,
        exchange_status: u16,
        exchange_body: serde_json::Value,
    ) -> gw_core::config::WorkerConfig {
        use axum::routing::{get, post};
        use axum::Json;
        let provider = provider.to_string();
        let body = exchange_body;
        let router = axum::Router::new()
            .route(
                "/health",
                get(move || {
                    let p = provider.clone();
                    async move { Json(serde_json::json!({ "provider": p })) }
                }),
            )
            .route(
                "/oauth/exchange",
                post(move |_b: Json<serde_json::Value>| {
                    let body = body.clone();
                    async move {
                        (axum::http::StatusCode::from_u16(exchange_status).unwrap(), Json(body))
                    }
                }),
            )
            .route("/sync", post(|| async { Json(serde_json::json!({ "ok": true })) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        gw_core::config::WorkerConfig {
            instance: 0,
            listen: addr.to_string(),
            egress: gw_core::config::EgressConfig::Direct,
            account_group: group.to_string(),
        }
    }
    // CHUNK_ANCHOR_OAUTH_TESTS

    /// start 后从响应取 (status, authorize_url, state)。
    pub(super) async fn start(app: &axum::Router, account_id: &str, group: &str) -> (StatusCode, serde_json::Value) {
        let body = serde_json::json!({ "account_id": account_id, "group": group }).to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/start", Some(&body)))
            .await
            .unwrap();
        let status = resp.status();
        (status, json_body(resp).await)
    }

    /// complete 调用(code 可含 `#state`)。
    pub(super) async fn complete(app: &axum::Router, state: &str, code: &str) -> (StatusCode, serde_json::Value) {
        let body = serde_json::json!({ "state": state, "code": code }).to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/complete", Some(&body)))
            .await
            .unwrap();
        let status = resp.status();
        (status, json_body(resp).await)
    }

    /// 空组(无 worker)→ start 阶段即 400,**在浏览器 consent 之前**失败(审查 Architect B2:
    /// 不让操作员登录半天才在 complete 撞死路)。
    #[tokio::test]
    async fn oauth_start_rejects_group_without_worker_before_consent() {
        let (app, _store) = app_with_workers(vec![]);
        let (status, _v) = start(&app, "dario-x", "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "无 worker 的组应在 start 即拒");
    }

    #[tokio::test]
    async fn oauth_start_rejects_node_and_pool_conflict() {
        let worker = spawn_fake_worker(
            "DARIO",
            "claude-dario",
            200,
            serde_json::json!({ "access_token": "at", "refresh_token": "rt" }),
        )
        .await;
        let (app, store) = app_with_workers(vec![worker]);
        store.create_group("DARIO", "", "").unwrap();

        let body = serde_json::json!({
            "account_id": "dario-node-pool-conflict",
            "group": "DARIO",
            "node": "sub-node-1",
            "egress": "pool:p-jp"
        })
        .to_string();
        let resp = app
            .oneshot(req("POST", "/accounts/oauth/start", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn oauth_complete_strips_injected_egress_proxy_and_node_keys() {
        let worker = spawn_fake_worker(
            "DARIO",
            "claude-dario",
            200,
            serde_json::json!({
                "access_token": "at-clean",
                "refresh_token": "rt-clean",
                "proxy": "http://evil:pw@198.51.100.99:8080",
                "egress_lease_id": "lease-injected",
                "egress_proxy_id": "proxy-injected",
                "egress_geo": { "country_code": "XX" },
                "egress_extra_injected": "bad",
                "dario_node": "evil-node"
            }),
        )
        .await;
        let (app, store) = app_with_workers(vec![worker]);
        store.create_group("DARIO", "", "").unwrap();

        let (s1, v1) = start(&app, "dario-h4-clean", "DARIO").await;
        assert_eq!(s1, StatusCode::OK, "oauth start failed: {v1}");
        let state = v1["state"].as_str().unwrap();

        let (s2, v2) = complete(&app, state, "code-abc").await;
        assert_eq!(s2, StatusCode::CREATED, "oauth complete failed: {v2}");

        let row = store.get_account("dario-h4-clean").unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(extra["refresh_token"], serde_json::json!("rt-clean"));
        assert_eq!(extra["access_token"], serde_json::json!("at-clean"));
        assert!(extra.get("proxy").is_none());
        assert!(extra.get("egress_lease_id").is_none());
        assert!(extra.get("egress_proxy_id").is_none());
        assert!(extra.get("egress_geo").is_none());
        assert!(extra.get("egress_extra_injected").is_none());
        assert!(extra.get("dario_node").is_none());
    }

    #[tokio::test]
    async fn oauth_and_cursor_start_reject_out_of_range_egress_without_creating_accounts() {
        let worker = spawn_fake_worker("", "claude-dario", 200, serde_json::json!({})).await;
        let (app, store) = app_with_workers(vec![worker]);
        store.upsert_settings(r#"{"egress_pool":["http://egress-a"]}"#).unwrap();

        let oauth_body = serde_json::json!({
            "account_id": "oauth-index-out-of-range",
            "egress": "1"
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/start", Some(&oauth_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let view = json_body(resp).await;
        assert!(view["error"]["message"].as_str().unwrap().contains("超出"));

        let cursor_body = serde_json::json!({
            "account_id": "cursor-index-out-of-range",
            "egress": "1"
        })
        .to_string();
        let resp = app
            .oneshot(req("POST", "/accounts/cursor/login/start", Some(&cursor_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let view = json_body(resp).await;
        assert!(view["error"]["message"].as_str().unwrap().contains("超出"));
        assert!(store.list_accounts().unwrap().is_empty());
    }

    #[cfg(feature = "codex")]
    #[tokio::test]
    async fn codex_oauth_start_preview_commit_with_optional_id_and_conflict_retry() {
        let worker = spawn_fake_worker(
            "CODEX",
            "codex",
            200,
            serde_json::json!({
                "access_token": "at_codex_1",
                "refresh_token": "rt_codex_fresh_001",
                "id_token": "id_codex_1",
                "expires_at": "2026-12-25T00:00:00Z",
                "last_refresh": "2026-12-20T00:00:00Z",
                "chatgpt_account_id": "ws-codex-001",
                "email": "alice@example.com",
                "plan_type": "plus",
                "subscription_title": "Plus",
                "proxy": "http://injected:bad@1.2.3.4:9999"
            }),
        )
        .await;
        let (app, store) = app_with_workers(vec![worker]);
        store.create_group("CODEX", "", "").unwrap();
        store
            .create_account(
                "taken-codex-id",
                "CODEX",
                "codex",
                1,
                r#"{"proxy":"http://10.0.0.99:8080","refresh_token":"rt_other"}"#,
            )
            .unwrap();

        // 1) start：不传 account_id，手填 HTTP 代理
        let start_body = serde_json::json!({
            "group": "CODEX",
            "proxy": "http://u1:secretpass@10.0.0.10:8080"
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/start", Some(&start_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v1 = json_body(resp).await;
        assert_eq!(v1["provider"], "codex");
        assert_eq!(v1["direct_mint_only"], false);
        assert_eq!(v1["resolved_proxy"], "http://u1:***@10.0.0.10:8080");
        let auth_url = v1["authorize_url"].as_str().unwrap();
        assert!(auth_url.starts_with("https://auth.openai.com/oauth/authorize?"));
        assert!(auth_url.contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"));
        assert!(auth_url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback"));
        assert!(auth_url.contains("originator=codex-tui"));
        assert!(!v1.to_string().contains("secretpass"));
        let state = v1["state"].as_str().unwrap().to_string();

        // 2) complete with preview: true & full callback URL
        let cb = format!("http://127.0.0.1:1455/auth/callback?code=ac_test_1&state={state}");
        let complete_body = serde_json::json!({
            "state": state,
            "code": cb,
            "preview": true
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/complete", Some(&complete_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let preview = json_body(resp).await;
        assert_eq!(preview["preview"], true);
        assert_eq!(preview["can_commit"], true);
        assert_eq!(preview["credentials"]["refresh_token"], "rt_codex_fresh_001");
        assert_eq!(preview["credentials"]["email"], "alice@example.com");
        assert_eq!(preview["credentials"]["chatgpt_account_id"], "ws-codex-001");
        assert_eq!(preview["credentials"]["auth_json"]["auth_mode"], "chatgpt");
        assert_eq!(
            preview["credentials"]["auth_json"]["tokens"]["refresh_token"],
            "rt_codex_fresh_001"
        );
        let suggested = preview["suggested_account_id"].as_str().unwrap();
        assert!(suggested.starts_with("codex-alice.example.com-"));
        let commit_token = preview["commit_token"].as_str().unwrap().to_string();
        // 预览阶段绝不落库
        assert_eq!(store.list_accounts().unwrap().len(), 1);

        // 3) commit 撞已有 account_id -> 409，且保留预览会话供改名重试
        let conflict_body = serde_json::json!({
            "commit_token": commit_token,
            "account_id": "taken-codex-id"
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/commit", Some(&conflict_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        // 4) 改名后再次 commit -> 201 Created，且已冻结 codex_* 身份、剥离 worker 注入的 proxy
        let ok_body = serde_json::json!({
            "commit_token": commit_token,
            "account_id": suggested
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/commit", Some(&ok_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let created_row = store.get_account(suggested).unwrap().unwrap();
        assert_eq!(created_row.provider, "codex");
        let extra: serde_json::Value = serde_json::from_str(&created_row.extra).unwrap();
        assert_eq!(extra["refresh_token"], "rt_codex_fresh_001");
        assert_eq!(extra["proxy"], "http://u1:secretpass@10.0.0.10:8080");
        assert_eq!(extra["chatgpt_account_id"], "ws-codex-001");
        assert!(extra.get("codex_os_type").and_then(|v| v.as_str()).is_some());
        assert!(extra.get("codex_timezone").and_then(|v| v.as_str()).is_some());

        // 5) 单次消费：再次 commit 返回 400
        let resp = app
            .oneshot(req("POST", "/accounts/oauth/commit", Some(&ok_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[cfg(feature = "codex")]
    #[tokio::test]
    async fn codex_oauth_direct_mint_only_previews_rt_but_blocks_commit() {
        let worker = spawn_fake_worker(
            "CODEX",
            "codex",
            200,
            serde_json::json!({
                "access_token": "at_direct_1",
                "refresh_token": "rt_direct_only_123",
                "id_token": "id_direct_1",
                "chatgpt_account_id": "ws-direct-1"
            }),
        )
        .await;
        let (app, store) = app_with_workers(vec![worker]);
        store.create_group("CODEX", "", "").unwrap();

        // 未给代理且未 allow_direct -> fail-closed 400
        let body_no_direct = serde_json::json!({ "group": "CODEX", "egress": "direct" }).to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/start", Some(&body_no_direct)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 显式 allow_direct: true -> 允许仅刷 RT
        let body_direct = serde_json::json!({
            "group": "CODEX",
            "egress": "direct",
            "allow_direct": true
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/start", Some(&body_direct)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v1 = json_body(resp).await;
        assert_eq!(v1["direct_mint_only"], true);
        let state = v1["state"].as_str().unwrap().to_string();

        // preview=false 被前置拒绝且不消耗会话
        let bad_complete = serde_json::json!({ "state": state, "code": "ac_direct" }).to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/complete", Some(&bad_complete)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // preview=true 成功拿到 RT，但 can_commit=false
        let ok_complete = serde_json::json!({
            "state": state,
            "code": format!("ac_direct#{state}"),
            "preview": true
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/complete", Some(&ok_complete)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let preview = json_body(resp).await;
        assert_eq!(preview["can_commit"], false);
        assert_eq!(preview["credentials"]["refresh_token"], "rt_direct_only_123");
        let commit_token = preview["commit_token"].as_str().unwrap().to_string();

        // 尝试强制 commit -> fail-closed 400 且不落库
        let commit_body = serde_json::json!({
            "commit_token": commit_token,
            "account_id": "codex-should-not-save"
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/commit", Some(&commit_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(store.list_accounts().unwrap().is_empty());

        // discard 清空预览
        let discard_body = serde_json::json!({ "commit_token": commit_token }).to_string();
        let resp = app
            .oneshot(req("POST", "/accounts/oauth/discard", Some(&discard_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let disc = json_body(resp).await;
        assert_eq!(disc["discarded"], true);
    }

    #[cfg(feature = "codex")]
    #[tokio::test]
    async fn codex_oauth_preview_discard_releases_egress_pool_lease() {
        use axum::extract::Path;
        use axum::routing::{delete, post};
        use axum::Json;
        use std::sync::{Arc, Mutex};
        let released: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let released_srv = Arc::clone(&released);

        let egress_router = axum::Router::new()
            .route(
                "/api/v1/leases/acquire",
                post(|| async {
                    Json(serde_json::json!({
                        "lease": {
                            "id": "lease-codex-preview-1",
                            "proxy_id": "p-codex-jp1",
                            "consumer": "caio",
                            "provider": "codex",
                            "account_id": null,
                            "exclusivity": "exclusive_per_provider",
                            "status": "active",
                            "created_at": "2026-12-20T00:00:00Z",
                            "renewed_at": "2026-12-20T00:00:00Z"
                        },
                        "proxy": {
                            "id": "p-codex-jp1",
                            "host": "198.51.100.77",
                            "port": 8080,
                            "has_auth": false,
                            "redacted_url": "http://198.51.100.77:8080",
                            "declared_protocol": "http",
                            "supported_protocols": ["http"],
                            "preferred_protocol": "http",
                            "status": "healthy",
                            "exit_ip": "198.51.100.77",
                            "ip_type": "residential",
                            "stability": "static",
                            "anonymity": "elite",
                            "confidence": "high",
                            "max_leases": 1,
                            "geo": { "country_code": "JP", "city": "Tokyo", "iana_timezone": "Asia/Tokyo" }
                        },
                        "mode": "direct",
                        "proxy_url": "http://198.51.100.77:8080",
                        "geo": { "country_code": "JP", "city": "Tokyo", "iana_timezone": "Asia/Tokyo" }
                    }))
                }),
            )
            .route(
                "/api/v1/leases/{id}",
                delete(move |Path(id): Path<String>| {
                    let released = Arc::clone(&released_srv);
                    async move {
                        released.lock().unwrap().push(id);
                        StatusCode::NO_CONTENT
                    }
                }),
            );
        let egress_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let egress_addr = egress_listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(egress_listener, egress_router).await.unwrap();
        });

        let worker = spawn_fake_worker(
            "CODEX",
            "codex",
            200,
            serde_json::json!({
                "access_token": "at_pool_1",
                "refresh_token": "rt_pool_discard_1",
                "id_token": "id_pool_1",
                "chatgpt_account_id": "ws-pool-1"
            }),
        )
        .await;
        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_group("CODEX", "", "").unwrap();
        let mut ecfg = gw_core::config::EgressServiceConfig::default();
        ecfg.url = format!("http://{egress_addr}");
        ecfg.token = "test-egress-token".into();
        ecfg.consumer = "caio".into();
        let egress_client = crate::admin::egress_pool::EgressPoolClient::from_config(&ecfg);
        let st = crate::admin::AdminState::new(
            Arc::new(crate::admin::tests_support::TOKEN.into()),
            store.clone(),
            vec![worker],
            gw_core::config::SystemConfig::default(),
        )
        .with_egress_pool(egress_client);
        let app = crate::admin::admin_api_router(st);

        let start_body = serde_json::json!({
            "group": "CODEX",
            "egress": "pool:p-codex-jp1"
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/start", Some(&start_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v1 = json_body(resp).await;
        let state = v1["state"].as_str().unwrap().to_string();

        let complete_body = serde_json::json!({
            "state": state,
            "code": format!("ac_pool#{state}"),
            "preview": true
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/complete", Some(&complete_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let preview = json_body(resp).await;
        assert_eq!(preview["egress_from_pool"], true);
        let commit_token = preview["commit_token"].as_str().unwrap().to_string();
        assert!(released.lock().unwrap().is_empty(), "预览期尚未放弃，暂持租约应保留");

        // 点击「不上号，关闭」-> 立即释放 gw-egress 租约且不写 DB
        let discard_body = serde_json::json!({ "commit_token": commit_token }).to_string();
        let resp = app
            .oneshot(req("POST", "/accounts/oauth/discard", Some(&discard_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            *released.lock().unwrap(),
            vec!["lease-codex-preview-1".to_string()],
            "放弃预览必须立即释放暂持的代理池租约"
        );
        assert!(store.list_accounts().unwrap().is_empty());
    }

    #[cfg(feature = "codex")]
    #[tokio::test]
    async fn codex_oauth_commit_rebinds_egress_lease_to_final_account_id() {
        use axum::extract::Path;
        use axum::routing::{delete, post};
        use axum::Json;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let seq = Arc::new(AtomicUsize::new(0));
        let seq_srv = Arc::clone(&seq);
        let acquired_bodies: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let acquired_srv = Arc::clone(&acquired_bodies);
        let released: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let released_srv = Arc::clone(&released);

        let egress_router = axum::Router::new()
            .route(
                "/api/v1/leases/acquire",
                post(move |Json(body): Json<serde_json::Value>| {
                    let seq = Arc::clone(&seq_srv);
                    let acquired = Arc::clone(&acquired_srv);
                    async move {
                        acquired.lock().unwrap().push(body.clone());
                        let n = seq.fetch_add(1, Ordering::SeqCst) + 1;
                        let aid = body.get("account_id").cloned().unwrap_or(serde_json::Value::Null);
                        Json(serde_json::json!({
                            "lease": {
                                "id": format!("lease-rebind-{n}"),
                                "proxy_id": "p-codex-jp2",
                                "consumer": "caio",
                                "provider": "codex",
                                "account_id": aid,
                                "exclusivity": "exclusive_per_provider",
                                "status": "active",
                                "created_at": "2026-12-20T00:00:00Z",
                                "renewed_at": "2026-12-20T00:00:00Z"
                            },
                            "proxy": {
                                "id": "p-codex-jp2",
                                "host": "198.51.100.88",
                                "port": 8080,
                                "has_auth": false,
                                "redacted_url": "http://198.51.100.88:8080",
                                "declared_protocol": "http",
                                "supported_protocols": ["http"],
                                "preferred_protocol": "http",
                                "status": "healthy",
                                "exit_ip": "198.51.100.88",
                                "ip_type": "residential",
                                "stability": "static",
                                "anonymity": "elite",
                                "confidence": "high",
                                "max_leases": 1,
                                "geo": { "country_code": "JP", "city": "Tokyo", "iana_timezone": "Asia/Tokyo" }
                            },
                            "mode": "direct",
                            "proxy_url": "http://198.51.100.88:8080",
                            "geo": { "country_code": "JP", "city": "Tokyo", "iana_timezone": "Asia/Tokyo" }
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/leases/{id}",
                delete(move |Path(id): Path<String>| {
                    let released = Arc::clone(&released_srv);
                    async move {
                        released.lock().unwrap().push(id);
                        StatusCode::NO_CONTENT
                    }
                }),
            );
        let egress_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let egress_addr = egress_listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(egress_listener, egress_router).await.unwrap();
        });

        let worker = spawn_fake_worker(
            "CODEX",
            "codex",
            200,
            serde_json::json!({
                "access_token": "at_rb_1",
                "refresh_token": "rt_rb_1",
                "id_token": "id_rb_1",
                "chatgpt_account_id": "ws-rb-1",
                "email": "rebind@example.com"
            }),
        )
        .await;
        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_group("CODEX", "", "").unwrap();
        let mut ecfg = gw_core::config::EgressServiceConfig::default();
        ecfg.url = format!("http://{egress_addr}");
        ecfg.token = "test-egress-token".into();
        ecfg.consumer = "caio".into();
        let egress_client = crate::admin::egress_pool::EgressPoolClient::from_config(&ecfg);
        let st = crate::admin::AdminState::new(
            Arc::new(crate::admin::tests_support::TOKEN.into()),
            store.clone(),
            vec![worker],
            gw_core::config::SystemConfig::default(),
        )
        .with_egress_pool(egress_client);
        let app = crate::admin::admin_api_router(st);

        // 1) start 时留空 account_id -> 租约 lease-rebind-1 的 account_id 为 null
        let start_body = serde_json::json!({ "group": "CODEX", "egress": "pool:p-codex-jp2" }).to_string();
        let v1 = json_body(app.clone().oneshot(req("POST", "/accounts/oauth/start", Some(&start_body))).await.unwrap()).await;
        let state = v1["state"].as_str().unwrap().to_string();

        // 2) complete preview
        let complete_body = serde_json::json!({ "state": state, "code": format!("ac_rb#{state}"), "preview": true }).to_string();
        let preview = json_body(app.clone().oneshot(req("POST", "/accounts/oauth/complete", Some(&complete_body))).await.unwrap()).await;
        let commit_token = preview["commit_token"].as_str().unwrap().to_string();

        // 3) commit 指定最终 account_id -> 释放 lease-rebind-1 并在同节点 p-codex-jp2 上签发归属 codex-rebound 的 lease-rebind-2
        let commit_body = serde_json::json!({ "commit_token": commit_token, "account_id": "codex-rebound" }).to_string();
        let resp = app.oneshot(req("POST", "/accounts/oauth/commit", Some(&commit_body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(*released.lock().unwrap(), vec!["lease-rebind-1".to_string()]);
        let acqs = acquired_bodies.lock().unwrap();
        assert_eq!(acqs.len(), 2);
        assert_eq!(acqs[1]["account_id"], "codex-rebound");
        assert_eq!(acqs[1]["preferred_proxy_id"], "p-codex-jp2");
        let row = store.get_account("codex-rebound").unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(extra["egress_lease_id"], "lease-rebind-2");
        assert_eq!(extra["codex_timezone"], "Asia/Tokyo");
    }

    #[cfg(feature = "codex")]
    #[tokio::test]
    async fn codex_oauth_reauth_clears_rt_dead_fp_and_rejects_workspace_mismatch() {
        let worker_mismatch = spawn_fake_worker(
            "CODEX_BAD",
            "codex",
            200,
            serde_json::json!({
                "access_token": "at_new",
                "refresh_token": "rt_new_mismatch",
                "id_token": "id_new",
                "chatgpt_account_id": "ws-different"
            }),
        )
        .await;
        let worker_ok = spawn_fake_worker(
            "CODEX_OK",
            "codex",
            200,
            serde_json::json!({
                "access_token": "at_reauthed",
                "refresh_token": "rt_reauthed_new",
                "id_token": "id_reauthed",
                "chatgpt_account_id": "ws-orig-1",
                "expires_at": "2026-12-30T00:00:00Z"
            }),
        )
        .await;
        let (app, store) = app_with_workers(vec![worker_mismatch, worker_ok]);
        store.create_group("CODEX_BAD", "", "").unwrap();
        store.create_group("CODEX_OK", "", "").unwrap();
        store
            .create_account(
                "codex-reauth-bad",
                "CODEX_BAD",
                "codex",
                1,
                r#"{"proxy":"http://10.0.1.1:8080","refresh_token":"rt_old_1","chatgpt_account_id":"ws-orig-bad","rt_dead_fp":"deadfp1"}"#,
            )
            .unwrap();
        store
            .create_account(
                "codex-reauth-ok",
                "CODEX_OK",
                "codex",
                1,
                r#"{"proxy":"http://10.0.1.2:8080","refresh_token":"rt_old_2","chatgpt_account_id":"ws-orig-1","codex_os_type":"Mac OS","rt_dead_fp":"deadfp2"}"#,
            )
            .unwrap();

        // 1) workspace 不匹配 -> 409
        let start_bad = serde_json::json!({ "account_id": "codex-reauth-bad", "reauth": true }).to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/start", Some(&start_bad)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let s_bad = json_body(resp).await["state"].as_str().unwrap().to_string();
        let (st_bad, _) = complete(&app, &s_bad, &format!("ac_1#{s_bad}")).await;
        assert_eq!(st_bad, StatusCode::CONFLICT);

        // 2) workspace 匹配 -> 200 OK，更新凭据、保留 proxy/codex_os_type、自动清掉 rt_dead_fp
        let start_ok = serde_json::json!({ "account_id": "codex-reauth-ok", "reauth": true }).to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/start", Some(&start_ok)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let s_ok = json_body(resp).await["state"].as_str().unwrap().to_string();
        let (st_ok, _) = complete(&app, &s_ok, &format!("ac_2#{s_ok}")).await;
        assert_eq!(st_ok, StatusCode::OK);
        let row = store.get_account("codex-reauth-ok").unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(extra["refresh_token"], "rt_reauthed_new");
        assert_eq!(extra["proxy"], "http://10.0.1.2:8080");
        assert_eq!(extra["codex_os_type"], "Mac OS");
        assert!(extra.get("rt_dead_fp").is_none(), "续签换新 RT 后应自动清除 rt_dead_fp");
    }

    #[tokio::test]
    async fn claude_dario_oauth_preview_then_commit_works() {
        let worker = spawn_fake_worker(
            "DARIO",
            "claude-dario",
            200,
            serde_json::json!({
                "access_token": "at_dario_prev",
                "refresh_token": "rt_dario_prev",
                "expires_at": "2026-12-25T00:00:00Z"
            }),
        )
        .await;
        let (app, store) = app_with_workers(vec![worker]);
        store.create_group("DARIO", "", "").unwrap();

        let start_body = serde_json::json!({ "group": "DARIO" }).to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/start", Some(&start_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let state = json_body(resp).await["state"].as_str().unwrap().to_string();

        let complete_body = serde_json::json!({
            "state": state,
            "code": format!("dario_code#{state}"),
            "preview": true
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/complete", Some(&complete_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let preview = json_body(resp).await;
        assert_eq!(preview["provider"], "claude-dario");
        assert_eq!(preview["can_commit"], true);
        assert_eq!(preview["credentials"]["refresh_token"], "rt_dario_prev");
        assert_eq!(
            preview["credentials"]["auth_json"]["claudeAiOauth"]["refreshToken"],
            "rt_dario_prev"
        );
        // P2-2: expiresAt 必须为 Unix 毫秒整数且可被 gw_dario::parse_cc_credentials 无损回环解析
        let exp_ms = preview["credentials"]["auth_json"]["claudeAiOauth"]["expiresAt"]
            .as_i64()
            .expect("claudeAiOauth.expiresAt 应为 Unix 毫秒整数");
        assert_eq!(exp_ms, 1_798_156_800_000);
        let exported_str = serde_json::to_string(&preview["credentials"]["auth_json"]).unwrap();
        let parsed_back = gw_dario::parse_cc_credentials(&exported_str).unwrap();
        assert_eq!(
            parsed_back.get("expires_at").and_then(|v| v.as_str()),
            Some("2026-12-25T00:00:00Z")
        );
        assert!(store.list_accounts().unwrap().is_empty());

        // P2-4: claude-dario 手动代理在 start 阶段即拒绝 socks5:// 与无 scheme 代理
        let bad_socks = serde_json::json!({
            "group": "DARIO",
            "proxy": "socks5://127.0.0.1:1080"
        })
        .to_string();
        let resp_bad = app
            .clone()
            .oneshot(req("POST", "/accounts/oauth/start", Some(&bad_socks)))
            .await
            .unwrap();
        assert_eq!(resp_bad.status(), StatusCode::BAD_REQUEST);

        let commit_body = serde_json::json!({
            "commit_token": preview["commit_token"].as_str().unwrap(),
            "account_id": "dario-preview-saved"
        })
        .to_string();
        let resp = app
            .oneshot(req("POST", "/accounts/oauth/commit", Some(&commit_body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let row = store.get_account("dario-preview-saved").unwrap().unwrap();
        assert_eq!(row.provider, "claude-dario");
    }

    // ── Cursor 官方登录流 ───────────────────────────────────────────────────

    async fn cursor_start(
        app: &axum::Router,
        account_id: &str,
        group: &str,
    ) -> (StatusCode, serde_json::Value) {
        let body = serde_json::json!({ "account_id": account_id, "group": group }).to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/cursor/login/start", Some(&body)))
            .await
            .unwrap();
        let status = resp.status();
        (status, json_body(resp).await)
    }

    async fn cursor_poll(app: &axum::Router, flow_id: &str) -> (StatusCode, serde_json::Value) {
        let body = serde_json::json!({ "flow_id": flow_id }).to_string();
        let resp = app
            .clone()
            .oneshot(req("POST", "/accounts/cursor/login/poll", Some(&body)))
            .await
            .unwrap();
        let status = resp.status();
        (status, json_body(resp).await)
    }

    /// start 是纯本地的:不探 worker、不发上游请求,所以空组也该成功 ——
    /// 与 dario 不同(那个必须由目标 worker 铸 token,故 start 就要求组里有 worker)。
    #[tokio::test]
    async fn cursor_login_start_returns_url_without_touching_upstream() {
        let (app, _store) = app_with_workers(vec![]);
        let (status, v) = cursor_start(&app, "cursor-a", "").await;
        assert_eq!(status, StatusCode::OK);
        let url = v["login_url"].as_str().unwrap();
        assert!(url.starts_with("https://cursor.com/loginDeepControl"));
        assert!(url.contains("challenge="));
        assert!(url.contains("mode=login"));
        assert!(!v["flow_id"].as_str().unwrap().is_empty());
        assert!(v["poll_interval_sec"].as_u64().unwrap() >= 1);
    }

    /// ⚠️ 安全红线:PKCE verifier **绝不能出现在响应里**(它一旦泄漏,PKCE 就白做了)。
    #[tokio::test]
    async fn cursor_login_start_never_leaks_verifier() {
        let (app, _store) = app_with_workers(vec![]);
        let (_s, v) = cursor_start(&app, "cursor-b", "").await;
        let flow_id = v["flow_id"].as_str().unwrap().to_string();
        let verifier = {
            let m = crate::admin::accounts::cursor_pending().lock().unwrap();
            m.get(&flow_id).unwrap().flow.verifier.clone()
        };
        assert_eq!(verifier.len(), 43, "verifier 应是 base64url(32B)");
        let whole = serde_json::to_string(&v).unwrap();
        assert!(!whole.contains(&verifier), "响应体泄漏了 verifier");
        assert!(!whole.contains("verifier"), "响应里连字段名都不该有");
    }

    /// 重名要在**操作员打开浏览器之前**就挡掉(照 dario 的教训:别让人登完才撞 409)。
    #[tokio::test]
    async fn cursor_login_start_rejects_duplicate_before_browser() {
        let (app, store) = app_with_workers(vec![]);
        store
            .create_account("cursor-dup", "", "cursor", 2, "{}")
            .unwrap();
        let (status, _v) = cursor_start(&app, "cursor-dup", "").await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn cursor_login_start_validates_account_id() {
        let (app, _store) = app_with_workers(vec![]);
        let (status, _v) = cursor_start(&app, "bad id!", "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// 未知/过期 flow_id → 400,且**不打上游**。
    #[tokio::test]
    async fn cursor_login_poll_rejects_unknown_flow() {
        let (app, _store) = app_with_workers(vec![]);
        let (status, v) = cursor_poll(&app, "no-such-flow").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(v.to_string().contains("过期") || v.to_string().contains("无效"));
    }

    /// 瞬时失败(网络抖动/上游不可达)**不能**清掉会话 —— 轮询天然要问很多次,
    /// 这是与 dario `take_pending`(单次取出即删)最关键的差异。
    ///
    /// 断言的是**行为契约**而非全局表内容:会话表是进程级 `OnceLock`,同一二进制里
    /// `..._sessions_are_bounded` 会灌满它并淘汰最旧项,直接查表会与那条打架(踩过)。
    /// 所以连 poll 两次,断言第二次**不是** 400「会话已过期」。
    #[tokio::test]
    async fn cursor_login_transient_failure_keeps_session() {
        let (app, _store) = app_with_workers(vec![]);
        let (_s, v) = cursor_start(&app, "cursor-keep", "").await;
        let flow_id = v["flow_id"].as_str().unwrap().to_string();
        let (first, _b1) = cursor_poll(&app, &flow_id).await;
        let (second, _b2) = cursor_poll(&app, &flow_id).await;
        // 无外网 → 两次都 502;有外网 → 两次都 200 pending。无论哪种,
        // 第二次都不该变 400(那意味着第一次把会话吃掉了)。
        assert_ne!(
            second,
            StatusCode::BAD_REQUEST,
            "第一次 poll 之后会话就没了(first={first}),后续轮询全废"
        );
        assert_eq!(first, second, "同一会话连续两次 poll 的结果应一致");
    }

    /// 会话表有硬上限:灌满后淘汰**最旧**的,内存有界。
    ///
    /// 用自己的 map 测 `cursor_make_room`,**不碰进程级全局表** —— 在全局表里灌
    /// 64 个会话会挤掉并发跑的其它测试的会话,那种 flaky 极难定位(为此排查了四轮)。
    #[test]
    fn cursor_login_room_making_evicts_oldest_and_bounds_memory() {
        use std::collections::HashMap;
        let mut m: HashMap<String, crate::admin::accounts::PendingCursorLogin> = HashMap::new();
        let cap = 4usize;
        // 灌 cap+6 个,每个 created_at 递增(靠 sleep 太慢,直接构造递增时刻)
        let base = std::time::Instant::now();
        for i in 0..(cap + 6) {
            crate::admin::accounts::cursor_make_room(&mut m, cap);
            m.insert(
                format!("flow-{i}"),
                crate::admin::accounts::PendingCursorLogin {
                    flow: gw_cursor::login::start(),
                    proxy: None,
                    egress_lease: None,
                    account_id: format!("a{i}"),
                    group: String::new(),
                    max_concurrency: 2,
                    priority: 100,
                    // 越晚插入的越新
                    created_at: base + std::time::Duration::from_millis(i as u64),
                },
            );
            assert!(m.len() <= cap, "第 {i} 轮后 {} 个,超过上限 {cap}", m.len());
        }
        // 留下的必须是**最新**那批,最旧的已被淘汰
        assert!(!m.contains_key("flow-0"), "最旧的应被淘汰");
        assert!(m.contains_key(&format!("flow-{}", cap + 5)), "最新的应留下");
    }

    #[tokio::test]
    async fn cursor_login_endpoints_require_auth() {
        for path in ["/accounts/cursor/login/start", "/accounts/cursor/login/poll"] {
            let (app, _) = app();
            let r = Request::builder()
                .method("POST")
                .uri(path)
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                app.oneshot(r).await.unwrap().status(),
                StatusCode::UNAUTHORIZED,
                "{path} 必须鉴权"
            );
        }
    }
    // CHUNK_ANCHOR_CURSOR_LOGIN_TESTS
    // CHUNK_ANCHOR_OAUTH_TESTS2

    /// start 命中真实 claude-dario 组 → 返回 authorize_url + state。
    #[tokio::test]
    async fn oauth_start_returns_authorize_url_for_dario_group() {
        let w = spawn_fake_worker("G0", "claude-dario", 200, serde_json::json!({})).await;
        let (app, store) = app_with_workers(vec![w]);
        store.create_group("G0", "", "").unwrap();
        let (status, v) = start(&app, "dario-ok", "G0").await;
        assert_eq!(status, StatusCode::OK);
        let url = v["authorize_url"].as_str().unwrap();
        assert!(url.starts_with("https://claude.ai/oauth/authorize?"), "authorize_url: {url}");
        assert!(url.contains("code_challenge_method=S256"));
        assert!(!v["state"].as_str().unwrap_or("").is_empty(), "必须返回 state");
    }

    /// 非 claude-dario 组(如 kiro)→ start 即 400(OAuth 上号仅支持 dario)。
    #[tokio::test]
    async fn oauth_start_rejects_non_dario_group() {
        let w = spawn_fake_worker("G0", "kiro", 200, serde_json::json!({})).await;
        let (app, store) = app_with_workers(vec![w]);
        store.create_group("G0", "", "").unwrap();
        let (status, _v) = start(&app, "k-1", "G0").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "非 dario 组应拒");
    }

    /// 贴回串自带的 `#state` 与会话 state 不符 → 400,且**不消费**会话(可用正确 code 重试)。
    #[tokio::test]
    async fn oauth_complete_state_mismatch_does_not_consume_session() {
        let tokens = serde_json::json!({
            "access_token": "at-1", "refresh_token": "rt-1", "expires_at": "2026-06-04T01:00:00Z"
        });
        let w = spawn_fake_worker("G0", "claude-dario", 200, tokens).await;
        let (app, store) = app_with_workers(vec![w]);
        store.create_group("G0", "", "").unwrap();
        let (_s, v) = start(&app, "dario-mm", "G0").await;
        let state = v["state"].as_str().unwrap().to_string();
        // 贴回 code 带错误的 #state → 400,会话保留。
        let (status, _v) = complete(&app, &state, "thecode#totally-wrong-state").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "state 不匹配应拒");
        // 用正确 code(无 #state)重试 → 成功,证明上一步没消费会话。
        let (status2, _v2) = complete(&app, &state, "thecode").await;
        assert_eq!(status2, StatusCode::CREATED, "会话应仍在,重试成功");
        assert!(store.get_account("dario-mm").unwrap().is_some());
    }

    /// 成功换码 → 账号以 claude-dario 入库,自动补稳定身份 device_id/account_uuid(36 字符 UUID)。
    #[tokio::test]
    async fn oauth_complete_success_creates_dario_account_with_identity() {
        let tokens = serde_json::json!({
            "access_token": "at-onboard-123",
            "refresh_token": "rt-onboard-456",
            "expires_at": "2026-06-04T01:00:00Z"
        });
        let w = spawn_fake_worker("G0", "claude-dario", 200, tokens).await;
        let (app, store) = app_with_workers(vec![w]);
        store.create_group("G0", "", "").unwrap();
        let (_s, v) = start(&app, "dario-new", "G0").await;
        let state = v["state"].as_str().unwrap().to_string();
        let (status, _v) = complete(&app, &state, "validcode").await;
        assert_eq!(status, StatusCode::CREATED);
        let row = store.get_account("dario-new").unwrap().unwrap();
        assert_eq!(row.provider, "claude-dario");
        assert_eq!(row.group_name, "G0");
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(extra["access_token"], "at-onboard-123", "库存完整 token");
        assert_eq!(extra["refresh_token"], "rt-onboard-456");
        assert_eq!(extra["device_id"].as_str().unwrap().len(), 36, "自动生成 device_id UUID");
        assert_eq!(extra["account_uuid"].as_str().unwrap().len(), 36);
    }
    // CHUNK_ANCHOR_OAUTH_TESTS3

    /// 成功换码后 state 单次消费:同一 state 二次 complete → 会话已被取走 → 400。
    #[tokio::test]
    async fn oauth_complete_consumes_state_once_on_success() {
        let tokens = serde_json::json!({
            "access_token": "at-1", "refresh_token": "rt-1", "expires_at": "2026-06-04T01:00:00Z"
        });
        let w = spawn_fake_worker("G0", "claude-dario", 200, tokens).await;
        let (app, store) = app_with_workers(vec![w]);
        store.create_group("G0", "", "").unwrap();
        let (_s, v) = start(&app, "dario-once", "G0").await;
        let state = v["state"].as_str().unwrap().to_string();
        let (s1, _) = complete(&app, &state, "code-1").await;
        assert_eq!(s1, StatusCode::CREATED);
        // 二次用同 state(且账号已存在)→ 会话已消费 → 400(过期/无效),而非 CONFLICT。
        let (s2, _) = complete(&app, &state, "code-2").await;
        assert_eq!(s2, StatusCode::BAD_REQUEST, "state 应单次消费");
    }

    /// 换码前撞重名 409:dario 会话**保留**(审查 Skeptic A1,同 main);删掉冲突账号后同一 state 重试即成功。
    /// (google-plan 走 #3 的 M6.7:409 直接消费失效,见 google_plan_tests。)
    #[tokio::test]
    async fn oauth_complete_duplicate_id_preserves_session_for_retry() {
        let tokens = serde_json::json!({
            "access_token": "at-9", "refresh_token": "rt-9", "expires_at": "2026-06-04T01:00:00Z"
        });
        let w = spawn_fake_worker("G0", "claude-dario", 200, tokens).await;
        let (app, store) = app_with_workers(vec![w]);
        store.create_group("G0", "", "").unwrap();
        let (_s, v) = start(&app, "dario-dup", "G0").await;
        let state = v["state"].as_str().unwrap().to_string();
        // start 之后、complete 之前,另一路创建了同名账号(模拟并发)。
        store.create_account("dario-dup", "G0", "claude-dario", 2, "{}").unwrap();
        // complete → 重名 409,但会话保留。
        let (s1, _) = complete(&app, &state, "thecode").await;
        assert_eq!(s1, StatusCode::CONFLICT, "重名应 409");
        // 删掉冲突账号后,同一会话用同一 state 重试 → 成功(证明会话未被销毁)。
        let resp = app.clone().oneshot(req("DELETE", "/accounts/dario-dup", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let (s2, _) = complete(&app, &state, "thecode").await;
        assert_eq!(s2, StatusCode::CREATED, "会话应被保留,重试成功");
    }

    /// 上游拒换码(worker 应答非 2xx,如 code 已失效)→ code 已被上游消费,重试无益 →
    /// 会话**消费**不再保留(防留可重放凭据),错误透出。
    #[tokio::test]
    async fn oauth_complete_upstream_reject_consumes_session() {
        let err = serde_json::json!({"error": {"message": "invalid_grant"}});
        let w = spawn_fake_worker("G0", "claude-dario", 400, err).await;
        let (app, store) = app_with_workers(vec![w]);
        store.create_group("G0", "", "").unwrap();
        let (_s, v) = start(&app, "dario-rej", "G0").await;
        let state = v["state"].as_str().unwrap().to_string();
        let (s1, _) = complete(&app, &state, "expiredcode").await;
        assert!(s1.is_client_error() || s1.is_server_error(), "上游拒应透出错误,实际 {s1}");
        assert!(store.get_account("dario-rej").unwrap().is_none(), "失败不得落库");
        // 同一 state 重试 → 会话已消费 → 400(不可重放)。
        let (s2, _) = complete(&app, &state, "expiredcode").await;
        assert_eq!(s2, StatusCode::BAD_REQUEST, "上游拒后会话应已消费");
    }

    // ── 新建普通 Kiro 号默认走 responses 端点(2026-12-19) ──

    /// 导入不带 `kiro_endpoint` 的普通号 → 新建时 extra 落 `responses`
    /// (缺省 = 旧 runtime 协议,正是要消灭的默认值)。
    #[tokio::test]
    async fn import_new_kiro_account_defaults_to_responses_endpoint() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        let export = serde_json::json!({
            "accounts": [{
                "email": "endpoint-default@example.com",
                "credentials": {"refreshToken": "rt-default", "region": "us-east-1", "provider": "BuilderId"}
            }]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let row = store.get_account("endpoint-default-example.com").unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(extra["kiro_endpoint"], "responses", "新建普通号默认走 responses: {extra}");
    }

    /// 输入显式给了 `kiro_endpoint` → 原样保留,不被默认值覆盖。
    #[tokio::test]
    async fn import_keeps_explicit_kiro_endpoint() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        let export = serde_json::json!([{
            "email": "endpoint-explicit@example.com",
            "refresh_token": "rt-explicit",
            "kiro_endpoint": "q"
        }]);
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let row = store.get_account("endpoint-explicit-example.com").unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(extra["kiro_endpoint"], "q", "显式端点必须原样保留: {extra}");
    }

    /// 判重命中已有号(已有号 `kiro_endpoint` 缺省)→ 仍缺省:端点只对新建生效,
    /// 导入侧给新号补的默认值不得顺着「只补缺失字段」灌进老号。
    #[tokio::test]
    async fn import_merge_does_not_touch_existing_endpoint() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        // 已有号的 account_id 是导入侧清洗后的形态(邮箱里的 @ 变 -),否则判重命不中。
        store
            .create_account(
                "legacy-endpoint-example.com",
                "G0",
                "kiro",
                1,
                r#"{"refresh_token":"rt-server-rolled","region":"us-east-1"}"#,
            )
            .unwrap();
        let export = serde_json::json!({
            "accounts": [{
                "email": "legacy-endpoint@example.com",
                "machineId": "c".repeat(64),
                "credentials": {"refreshToken": "rt-export-STALE", "region": "us-east-1", "provider": "BuilderId"}
            }]
        });
        let body = serde_json::json!({"group_name": "G0", "json": export.to_string()}).to_string();
        let resp = app.oneshot(req("POST", "/accounts/import", Some(&body))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = json_body(resp).await;
        assert_eq!(v["merged"], 1, "应走合并路径: {v}");
        let row = store.get_account("legacy-endpoint-example.com").unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert!(
            extra.get("kiro_endpoint").is_none(),
            "已有号的端点一律不动: {extra}"
        );
        // 其余缺失字段照旧补齐(证明走的是合并路径而不是整条跳过)。
        assert!(row.extra.contains(&"c".repeat(64)), "machineId 应补齐");
    }

    /// `ksk_` API Key 导入不写 `kiro_endpoint`:它恒走 CLI 3.9.0 画像,不看这个字段。
    #[tokio::test]
    async fn import_apikeys_does_not_write_kiro_endpoint() {
        let (app, store) = app();
        store.create_group("G0", "", "").unwrap();
        let body = serde_json::json!({
            "group_name": "G0",
            "keys": "ksk_TESTONLY_NOT_A_REAL_KEY_0001"
        })
        .to_string();
        let resp = app
            .oneshot(req("POST", "/accounts/import-apikeys", Some(&body)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let rows = store.list_accounts().unwrap();
        assert_eq!(rows.len(), 1, "应建出 1 个 apikey 号");
        let extra: serde_json::Value = serde_json::from_str(&rows[0].extra).unwrap();
        assert!(
            extra.get("kiro_endpoint").is_none(),
            "ksk_ 号不得写 kiro_endpoint: {extra}"
        );
    }
}

#[cfg(test)]
#[path = "google_plan_tests.rs"]
mod google_plan_tests;
