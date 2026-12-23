//! Kilo Gateway (ChatGPT SIWC / BYOK) 管理面一键 Device Code 上号、原位续签与凭据边界校验。
//!
//! 严格对齐 2026-12-21 `kilo v7.9.0` 实测基线与专属出口铁律：
//! - 发起 Device Code (`POST /kilo/device-auth/start`) 与轮询换码/目录验证 (`POST /kilo/device-auth/poll`)
//!   全程通过 `gw-kilo` 纯 Rust Bun 1.4.4 TLS 传输栈 + 账号专属出口代理执行（严禁绕经 `reqwest` 或宿主直连）；
//! - 未配置专属代理且未显式确认 `allow_direct: true` 时一律 fail-closed 400 拒绝；
//! - `poll` 成功换得 `kilo_rt_*` 后，使用同一 `DpopKey` 换发 `kilo-gateway` AT 并调用 `/api/v1/models`
//!   实测核验 `hasUserByokAvailable == true` 的 OpenAI 模型数；**若为 0 则 fail-closed 拒绝入池**，防误烧付费余额；
//! - 任何失败、超时、拒绝、淘汰或落库冲突路径均释放暂持的 `gw-egress` 永久租约；
//! - 所有日志与响应严格脱敏，绝不泄漏 `device_code`、`refresh_token`、`dpop_key`、`access_token` 或带密码代理 URL。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use gw_core::store::AccountPatch;
use gw_store::{
    AccountExtraEdit, CreateAccountOutcome, EgressAdminUpdateOptions, ExpectedAccountEgressState,
    UpdateAccountOutcome,
};
use gw_kilo::auth::{
    exchange_refresh_token_for_audience, fetch_profile, fetch_profile_basic, format_rfc3339_utc,
    now_unix, poll_device_token, start_device_authorization, AuthExchangeError, DevicePollOutcome,
    DEFAULT_PROFILE_URL, DEFAULT_UTS_BASE_URL, RESOURCE_KILO_GATEWAY, SCOPE_KILO_GATEWAY,
};
use gw_kilo::dpop::DpopKey;
use gw_kilo::models::{fetch_account_models_catalog, DEFAULT_MODELS_URL};
use gw_kilo::transport::{AccountTransportPool, TransportConfig};
use serde::Deserialize;

use super::accounts::{
    account_proxy, acquire_from_pool_selection, api_error, poke_workers_sync, redacted_view,
    release_acquired_opt, release_lease_id_opt, require_real_group, spawn_release_abandoned_leases,
    validate_account_id, EgressPicker,
};
use super::egress_pool::{
    parse_pool_selection, scrub_userinfo_in_text, AcquiredLease, EXTRA_EGRESS_GEO,
    EXTRA_EGRESS_LEASE_ID, EXTRA_EGRESS_PROXY_ID,
};
use super::{internal_error, redact_proxy_url, validate_proxy_url, AdminState};

/// 内存中最大同时待完成 Device Code 会话数，防恶意或遗忘会话撑爆内存。
const MAX_PENDING_SESSIONS: usize = 64;
/// 单个 Device Code 会话在管理面内存中的最大存活时长上限（即便上游返回更长）。
const MAX_SESSION_TTL_SECS: u64 = 900;
/// 内存中最大同时待确认 RT 预览会话数（对应「通过指定出口刷 RT」两段式流程）。
const MAX_PENDING_PREVIEWS: usize = 64;
/// 单个 RT 预览会话存活时长（10 分钟，与 OAuth 预览流程对齐）。
const PREVIEW_TTL_SECS: u64 = 600;
/// 账号允许的 `max_concurrency` 上限。
const MAX_KILO_CONCURRENCY: i64 = 64;

/// 仅测试环境可注入的 Kilo 控制面端点与自签 CA 覆盖（生产永远走官方 HTTPS 端点）。
#[cfg(test)]
#[derive(Clone)]
pub struct KiloAdminConfig {
    pub uts_base_url: String,
    pub models_url: String,
    pub profile_url: String,
    pub tls_roots_override: Option<rustls_aws::RootCertStore>,
}

pub const KILO_LINKED_CODEX_ACCOUNT_ID: &str = "linked_codex_account_id";
pub const KILO_LINKED_GPT_EMAIL: &str = "linked_gpt_email";
pub const KILO_LINKED_GPT_PLAN: &str = "linked_gpt_plan";
pub const KILO_LINKED_GPT_NOTE: &str = "linked_gpt_note";
pub const KILO_BYOK_VERIFIED_AT: &str = "byok_verified_at";
pub const KILO_BYOK_MODEL_COUNT: &str = "byok_model_count";
pub const KILO_HAS_GPT_6_3_ASTRA: &str = "has_gpt_6_3_astra";
pub const KILO_BYOK_MODELS_PREVIEW: &str = "byok_models_preview";

struct PendingKiloDeviceSession {
    device_code: String,
    dpop_key_b64: String,
    machine_id: String,
    proxy_url: Option<String>,
    transport_pool: Arc<AccountTransportPool>,
    existing_org: Option<String>,
    acquired_lease: Option<AcquiredLease>,
    egress_explicitly_changed: bool,
    expected_created_at: Option<i64>,
    expected_primary_lease_id: Option<String>,
    expected_gp_lease_id: Option<String>,
    expected_existing_proxy: Option<String>,
    account_id: Option<String>,
    group: String,
    max_concurrency: i64,
    priority: Option<i64>,
    reauth: bool,
    linked_codex_account_id: Option<Option<String>>,
    linked_gpt_email: Option<Option<String>>,
    linked_gpt_plan: Option<Option<String>>,
    linked_gpt_note: Option<Option<String>>,
    interval: u64,
    created_at: Instant,
    expires_at: Instant,
    in_flight: bool,
    finalizing: bool,
    discarded: bool,
}

/// 待确认入池的 Kilo RT + DPoP 预览会话（刷出凭据暂存内存，支持只复制 RT/DPoP 不上号、或确认上号）。
struct PendingKiloPreview {
    extra_map: serde_json::Map<String, serde_json::Value>,
    acquired_lease: Option<AcquiredLease>,
    proxy_url: Option<String>,
    account_id: Option<String>,
    suggested_account_id: String,
    group: String,
    max_concurrency: i64,
    can_commit: bool,
    commit_block_reason: Option<String>,
    byok_model_count: usize,
    has_gpt_6_3_astra: bool,
    byok_public_ids: Vec<String>,
    created_at: Instant,
    expires_at: Instant,
}

impl std::fmt::Debug for PendingKiloPreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingKiloPreview")
            .field("extra_map", &"[REDACTED]")
            .field("proxy_url", &self.proxy_url.as_deref().map(redact_proxy_url))
            .field("has_lease", &self.acquired_lease.is_some())
            .field("account_id", &self.account_id)
            .field("suggested_account_id", &self.suggested_account_id)
            .field("group", &self.group)
            .field("can_commit", &self.can_commit)
            .field("byok_model_count", &self.byok_model_count)
            .finish_non_exhaustive()
    }
}

/// 实例级 Kilo Device Code 待完成会话表（`.0` = 待授权会话，`.1` = 待确认 RT 预览会话；挂在 `AdminState` 上避免并行测试串味）。
#[derive(Default)]
pub(crate) struct KiloPendingSessionStore(
    Mutex<HashMap<String, PendingKiloDeviceSession>>,
    Mutex<HashMap<String, PendingKiloPreview>>,
);

/// 取消安全守卫 1：确保 `poll_device_auth` 在任意 `.await` 处被客户端断连/Drop 时，
/// 立即复位 `sess.in_flight = false`，彻底杜绝会话永久卡死 `409 Conflict` 与槽位/租约泄漏。
struct PollInFlightGuard {
    st: AdminState,
    session_id: String,
    active: bool,
}

impl PollInFlightGuard {
    fn new(st: AdminState, session_id: String) -> Self {
        Self {
            st,
            session_id,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PollInFlightGuard {
    fn drop(&mut self) {
        if self.active {
            if let RestoreIdleOutcome::Discarded(Some(lease_id)) =
                restore_session_idle(&self.st.kilo_pending_sessions, &self.session_id, None)
            {
                spawn_release_abandoned_leases(
                    &self.st,
                    vec![lease_id],
                    "kilo_device_auth_poll_drop_discarded",
                );
            }
        }
    }
}

/// 取消安全守卫 3：保护一组待释放的 `gw-egress` 租约 ID（如 `/discard` 或 `restore_session_idle` 路径）。
/// 逐条在 `.await` 完成后再从尾部弹出；若 Future 在网络 I/O 中途被取消，Drop 将剩余租约全部交由后台可靠队列释放。
struct LeaseIdsRollbackGuard {
    st: AdminState,
    lease_ids: Vec<String>,
    context: &'static str,
}

impl LeaseIdsRollbackGuard {
    fn new(st: AdminState, lease_ids: Vec<String>, context: &'static str) -> Self {
        Self {
            st,
            lease_ids,
            context,
        }
    }

    async fn release_all_now(&mut self, context: &str) {
        while let Some(lid) = self.lease_ids.last().cloned() {
            super::egress_pool::release_lease_durable(&self.st, &lid, context).await;
            self.lease_ids.pop();
        }
    }
}

impl Drop for LeaseIdsRollbackGuard {
    fn drop(&mut self) {
        if !self.lease_ids.is_empty() {
            let remaining = std::mem::take(&mut self.lease_ids);
            spawn_release_abandoned_leases(&self.st, remaining, self.context);
        }
    }
}

/// 取消安全守卫 2：在 `start_device_auth` 与 `poll_device_auth` 持有未落库 `gw-egress` 租约期间，
/// 若 Future 被提前 Drop/取消，自动后台可靠释放租约；仅在转移进 `KiloPendingSessionStore` 或 SQLite 原子落库后解除。
struct LeaseRollbackGuard {
    st: AdminState,
    lease: Option<AcquiredLease>,
    context: &'static str,
}

impl LeaseRollbackGuard {
    fn new(st: AdminState, lease: Option<AcquiredLease>, context: &'static str) -> Self {
        Self { st, lease, context }
    }

    fn set(&mut self, lease: AcquiredLease) {
        self.lease = Some(lease);
    }

    fn as_ref(&self) -> Option<&AcquiredLease> {
        self.lease.as_ref()
    }

    fn take(&mut self) -> Option<AcquiredLease> {
        self.lease.take()
    }

    async fn release_now(&mut self, context: &str) {
        // 保持 `self.lease` 在 `.await` 期间仍处于武装状态：若 Future 在释放网络 I/O 中途被取消，
        // `Drop` 会继续通过后台可靠队列释放（远端 DELETE 幂等），避免半途取消导致租约泄漏。
        if let Some(lease) = self.lease.as_ref() {
            release_acquired_opt(&self.st, Some(lease), context).await;
            self.lease = None;
        }
    }
}

impl Drop for LeaseRollbackGuard {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            spawn_release_abandoned_leases(&self.st, vec![lease.lease_id], self.context);
        }
    }
}

impl std::fmt::Debug for PendingKiloDeviceSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingKiloDeviceSession")
            .field("device_code", &"[REDACTED]")
            .field("dpop_key", &"[REDACTED]")
            .field("machine_id", &self.machine_id)
            .field(
                "proxy_url",
                &self.proxy_url.as_deref().map(redact_proxy_url),
            )
            .field("has_lease", &self.acquired_lease.is_some())
            .field("account_id", &self.account_id)
            .field("group", &self.group)
            .field("reauth", &self.reauth)
            .field("in_flight", &self.in_flight)
            .finish_non_exhaustive()
    }
}

pub fn router() -> Router<AdminState> {
    Router::new()
        .route("/kilo/device-auth/start", post(start_device_auth))
        .route("/kilo/device-auth/poll", post(poll_device_auth))
        .route("/kilo/device-auth/commit", post(commit_device_auth))
        .route("/kilo/device-auth/discard", post(discard_device_auth))
}

/// 清理内存中已过期的待完成 Kilo Device Code 会话与待确认 RT 预览会话，返回需释放的 `gw-egress` 租约 ID。
pub(crate) fn sweep_expired_pending_leases(st: &AdminState) -> Vec<String> {
    let mut released = {
        let mut map = st
            .kilo_pending_sessions
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        sweep_expired_locked(&mut map)
    };
    {
        let mut previews = st
            .kilo_pending_sessions
            .1
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        released.extend(sweep_expired_previews_locked(&mut previews));
    }
    released
}

fn sweep_expired_previews_locked(map: &mut HashMap<String, PendingKiloPreview>) -> Vec<String> {
    let now = Instant::now();
    let mut released = Vec::new();
    map.retain(|_, preview| {
        if now >= preview.expires_at {
            if let Some(lease) = &preview.acquired_lease {
                released.push(lease.lease_id.clone());
            }
            false
        } else {
            true
        }
    });
    released
}

fn insert_preview(
    st: &AdminState,
    commit_token: String,
    preview: PendingKiloPreview,
) -> Vec<String> {
    let mut map = st
        .kilo_pending_sessions
        .1
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut evicted = sweep_expired_previews_locked(&mut map);
    while map.len() >= MAX_PENDING_PREVIEWS {
        // 优先淘汰不可提交（无持租约）的旧预览，避免只读预览挤掉持有代理池租约的可提交预览。
        let oldest_key = map
            .iter()
            .min_by_key(|(_, p)| (p.can_commit, p.created_at))
            .map(|(k, _)| k.clone());
        let Some(k) = oldest_key else {
            break;
        };
        if let Some(old) = map.remove(&k) {
            if let Some(lease) = old.acquired_lease {
                evicted.push(lease.lease_id);
            }
        }
    }
    if let Some(replaced) = map.insert(commit_token, preview) {
        if let Some(lease) = replaced.acquired_lease {
            evicted.push(lease.lease_id);
        }
    }
    evicted
}

fn take_preview_with_evicted(
    st: &AdminState,
    commit_token: &str,
) -> (Option<PendingKiloPreview>, Vec<String>) {
    let mut map = st
        .kilo_pending_sessions
        .1
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let evicted = sweep_expired_previews_locked(&mut map);
    let taken = map.remove(commit_token);
    (taken, evicted)
}

/// 终态错误响应：携带 `"terminal": true`，告知前端该 Device Code 会话已在服务端清除，
/// 即使 HTTP 状态码为 `502 Bad Gateway` 也必须立即停止轮询并向操作员展示真实原因（避免下一拍 404 覆盖）。
fn api_error_terminal(status: StatusCode, msg: &str) -> axum::response::Response {
    (
        status,
        Json(serde_json::json!({
            "type": "error",
            "terminal": true,
            "error": { "message": msg },
        })),
    )
        .into_response()
}

fn reinsert_preview(st: &AdminState, commit_token: String, preview: PendingKiloPreview) {
    if Instant::now() >= preview.expires_at {
        if let Some(lease) = preview.acquired_lease {
            spawn_release_abandoned_leases(st, vec![lease.lease_id], "kilo_preview_reinsert_expired");
        }
        return;
    }
    let evicted = insert_preview(st, commit_token, preview);
    spawn_release_abandoned_leases(st, evicted, "kilo_preview_reinsert_evicted");
}

fn sweep_expired_locked(map: &mut HashMap<String, PendingKiloDeviceSession>) -> Vec<String> {
    let now = Instant::now();
    let mut released = Vec::new();
    map.retain(|_, sess| {
        if !sess.in_flight && now >= sess.expires_at {
            if let Some(lease) = &sess.acquired_lease {
                released.push(lease.lease_id.clone());
            }
            false
        } else {
            true
        }
    });
    released
}

fn resolve_endpoints(st: &AdminState) -> (String, String, String) {
    #[cfg(test)]
    if let Some(cfg) = &st.kilo_admin_config {
        return (
            cfg.uts_base_url.clone(),
            cfg.models_url.clone(),
            cfg.profile_url.clone(),
        );
    }
    let _ = st;
    (
        DEFAULT_UTS_BASE_URL.to_owned(),
        DEFAULT_MODELS_URL.to_owned(),
        DEFAULT_PROFILE_URL.to_owned(),
    )
}

fn build_ephemeral_transport(
    st: &AdminState,
    proxy_url: Option<String>,
    pool_ctx: Option<(&str, &Arc<AccountTransportPool>)>,
) -> TransportConfig {
    #[allow(unused_mut)]
    let mut cfg = TransportConfig {
        proxy_url,
        connect_timeout: Duration::from_secs(15),
        ttfb_timeout: Duration::from_secs(30),
        body_read_timeout: Duration::from_secs(30),
        idle_timeout: Duration::from_secs(60),
        account_id: pool_ctx.map(|(k, _)| k.to_owned()),
        pool: pool_ctx.map(|(_, p)| Arc::clone(p)),
        ..TransportConfig::default()
    };
    #[cfg(test)]
    if let Some(admin_cfg) = &st.kilo_admin_config {
        cfg.tls_roots_override = admin_cfg.tls_roots_override.clone();
    }
    let _ = st;
    cfg
}

/// 通知全部 worker 重置指定 Kilo 账号的运行态（清冷却/失败计数/协议守卫拦截，对齐 Codex/Google-Plan/Dario reauth）。
async fn poke_workers_reset_account(st: &AdminState, account_id: &str) {
    let fanout = st.workers.iter().map(|w| {
        let http = st.http.clone();
        let url = format!("http://{}/accounts/{}/reset", w.listen, account_id);
        let instance = w.instance;
        async move {
            if let Err(e) = http.post(&url).send().await {
                tracing::debug!(instance, "kilo reauth reset 扇出失败(worker 离线?): {e}");
            }
        }
    });
    futures::future::join_all(fanout).await;
}

/// 校验独立 `kilo` 账号的凭据字段（供 `POST /accounts` 与 `PATCH /accounts/{id}` 共用）。
///
/// 规则：
/// - `require_creds == true`（新建）：`refresh_token` 必填且禁止 `***`；`dpop_key` 必填且必须能解码为合法 ES256 PKCS#8 私钥；
/// - `require_creds == false`（PATCH）：禁止静默清空 `refresh_token`/`dpop_key`（除非 `allow_credential_drop == true`），
///   禁止在无既有凭据时传 `***` 占位；若传新 `dpop_key` 则当场校验私钥格式；
/// - 若存在非空 `machine_id`，校验为合法 UUID；
/// - 若存在非空 `proxy`，用 `gw_kilo::transport::validate_proxy_url` 二次核验协议兼容性。
pub(super) fn validate_kilo_extra(
    effective: &serde_json::Map<String, serde_json::Value>,
    incoming: Option<&serde_json::Map<String, serde_json::Value>>,
    existing: Option<&serde_json::Map<String, serde_json::Value>>,
    require_creds: bool,
    allow_credential_drop: bool,
) -> Result<(), String> {
    let has_existing = |key: &str| {
        existing
            .and_then(|m| m.get(key))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
    };
    let check_dpop = |raw: &str| -> Result<(), String> {
        let t = raw.trim();
        if t.is_empty() {
            return Err("dpop_key 不能为空（需要 base64 PKCS#8 ES256 私钥）".to_owned());
        }
        DpopKey::from_pkcs8_b64(t)
            .map(|_| ())
            .map_err(|e| format!("dpop_key 格式无效（需要 base64 PKCS#8 ES256 私钥）: {e}"))
    };

    if require_creds {
        let rt = effective
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if rt.len() < 16 || rt.starts_with("***") {
            return Err("kilo 账号缺少有效的 refresh_token（长度至少 16 字节且新建时禁止掩码占位 ***）".to_owned());
        }
        let dk = effective
            .get("dpop_key")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        check_dpop(dk)?;
    } else if let Some(inc) = incoming {
        for key in ["dpop_key", "refresh_token"] {
            if let Some(v) = inc.get(key) {
                if v.is_null() {
                    if !allow_credential_drop {
                        return Err(format!(
                            "不可清空 kilo 账号的 {key}；确需清空请显式传 allow_credential_drop: true"
                        ));
                    }
                } else {
                    let Some(s) = v.as_str() else {
                        return Err(format!("{key} 必须为字符串"));
                    };
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        if !allow_credential_drop {
                            return Err(format!(
                                "不可清空 kilo 账号的 {key}；确需清空请显式传 allow_credential_drop: true"
                            ));
                        }
                    } else if s.starts_with("***") {
                        // 仅按原始前缀识别掩码哨兵（与 gw-store / compute_effective_extra 同口径），
                        // 防止 `" ***garbage"` 绕过校验被原样写入 SQLite 破坏凭据。
                        if !has_existing(key) {
                            return Err(format!("当前账号无既有 {key}，禁止传入掩码占位 ***"));
                        }
                    } else if trimmed.starts_with("***") {
                        return Err(format!("{key} 掩码占位 *** 前不得含空白字符"));
                    } else if key == "dpop_key" {
                        check_dpop(trimmed)?;
                    } else if trimmed.len() < 16 {
                        return Err("kilo 账号 refresh_token 长度至少 16 字节".to_owned());
                    }
                }
            }
        }
    }

    if !require_creds && !allow_credential_drop {
        for key in ["dpop_key", "refresh_token"] {
            if has_existing(key) {
                let eff_nonempty = effective
                    .get(key)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                if !eff_nonempty {
                    return Err(format!(
                        "不可清空 kilo 账号的 {key}；确需清空请显式传 allow_credential_drop: true"
                    ));
                }
            }
        }
    }

    if let Some(mid_val) = effective.get("machine_id") {
        if !mid_val.is_null() {
            let Some(mid) = mid_val.as_str() else {
                return Err("kilo 账号 extra.machine_id 必须为 UUID 字符串".to_owned());
            };
            let trimmed = mid.trim();
            if !trimmed.is_empty() && uuid::Uuid::parse_str(trimmed).is_err() {
                return Err("kilo 账号 extra.machine_id 必须为合法 UUID 格式".to_owned());
            }
        }
    }

    if let Some(proxy_val) = effective.get("proxy").and_then(|v| v.as_str()) {
        let trimmed = proxy_val.trim();
        if !trimmed.is_empty() && !trimmed.contains("***") {
            gw_kilo::transport::validate_proxy_url(trimmed)
                .map_err(|e| format!("kilo 账号 proxy 无效: {e}"))?;
        }
    }

    Ok(())
}

fn normalize_gpt_plan(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pro" => Ok("pro"),
        "plus" => Ok("plus"),
        "go" => Ok("go"),
        "team" => Ok("team"),
        other => Err(format!(
            "kilo 关联 GPT 套餐取值无效: {other:?}（仅支持 pro / plus / go / team 或空值清除）"
        )),
    }
}

fn validate_linked_codex_target(
    codex_id: &str,
    store: Option<&gw_store::SqliteStore>,
) -> Result<String, String> {
    let trimmed = codex_id.trim();
    validate_account_id(trimmed).map_err(|e| format!("linked_codex_account_id 格式无效: {e}"))?;
    if let Some(store) = store {
        match store.get_account(trimmed) {
            Ok(Some(row)) if row.provider == "codex" => {}
            Ok(Some(row)) => {
                return Err(format!(
                    "linked_codex_account_id `{trimmed}` 的 provider 为 `{}`，不是 codex 账号",
                    row.provider
                ));
            }
            Ok(None) => {
                return Err(format!(
                    "linked_codex_account_id `{trimmed}` 不存在（请先确认该 Codex 账号已入池）"
                ));
            }
            Err(e) => return Err(format!("校验 linked_codex_account_id 失败: {e}")),
        }
    }
    Ok(trimmed.to_owned())
}

/// 校验并归一化 Kilo 账号的可选 GPT 关联元数据（`linked_codex_account_id` / `linked_gpt_email` /
/// `linked_gpt_plan` / `linked_gpt_note`），空串或 `null` 表示清除。
pub(super) fn validate_and_normalize_kilo_gpt_link_fields(
    incoming: Option<&mut serde_json::Map<String, serde_json::Value>>,
    store: Option<&gw_store::SqliteStore>,
    remove_when_cleared: bool,
) -> Result<(), String> {
    let Some(map) = incoming else {
        return Ok(());
    };

    if let Some(val) = map.get(KILO_LINKED_CODEX_ACCOUNT_ID).cloned() {
        if val.is_null() {
            if remove_when_cleared {
                map.remove(KILO_LINKED_CODEX_ACCOUNT_ID);
            }
        } else {
            let Some(s) = val.as_str() else {
                return Err("linked_codex_account_id 必须为字符串或 null".to_owned());
            };
            let trimmed = s.trim();
            if trimmed.is_empty() {
                if remove_when_cleared {
                    map.remove(KILO_LINKED_CODEX_ACCOUNT_ID);
                } else {
                    map.insert(KILO_LINKED_CODEX_ACCOUNT_ID.into(), serde_json::Value::Null);
                }
            } else {
                let valid = validate_linked_codex_target(trimmed, store)?;
                map.insert(KILO_LINKED_CODEX_ACCOUNT_ID.into(), serde_json::json!(valid));
            }
        }
    }

    if let Some(val) = map.get(KILO_LINKED_GPT_EMAIL).cloned() {
        if val.is_null() {
            if remove_when_cleared {
                map.remove(KILO_LINKED_GPT_EMAIL);
            }
        } else {
            let Some(s) = val.as_str() else {
                return Err("linked_gpt_email 必须为字符串或 null".to_owned());
            };
            let trimmed = s.trim();
            if trimmed.is_empty() {
                if remove_when_cleared {
                    map.remove(KILO_LINKED_GPT_EMAIL);
                } else {
                    map.insert(KILO_LINKED_GPT_EMAIL.into(), serde_json::Value::Null);
                }
            } else if trimmed.chars().count() > 256 {
                return Err("linked_gpt_email 长度不能超过 256 字符".to_owned());
            } else {
                map.insert(KILO_LINKED_GPT_EMAIL.into(), serde_json::json!(trimmed));
            }
        }
    }

    if let Some(val) = map.get(KILO_LINKED_GPT_PLAN).cloned() {
        if val.is_null() {
            if remove_when_cleared {
                map.remove(KILO_LINKED_GPT_PLAN);
            }
        } else {
            let Some(s) = val.as_str() else {
                return Err("linked_gpt_plan 必须为字符串或 null".to_owned());
            };
            let trimmed = s.trim();
            if trimmed.is_empty() {
                if remove_when_cleared {
                    map.remove(KILO_LINKED_GPT_PLAN);
                } else {
                    map.insert(KILO_LINKED_GPT_PLAN.into(), serde_json::Value::Null);
                }
            } else {
                let norm = normalize_gpt_plan(trimmed)?;
                map.insert(KILO_LINKED_GPT_PLAN.into(), serde_json::json!(norm));
            }
        }
    }

    if let Some(val) = map.get(KILO_LINKED_GPT_NOTE).cloned() {
        if val.is_null() {
            if remove_when_cleared {
                map.remove(KILO_LINKED_GPT_NOTE);
            }
        } else {
            let Some(s) = val.as_str() else {
                return Err("linked_gpt_note 必须为字符串或 null".to_owned());
            };
            let trimmed = s.trim();
            if trimmed.is_empty() {
                if remove_when_cleared {
                    map.remove(KILO_LINKED_GPT_NOTE);
                } else {
                    map.insert(KILO_LINKED_GPT_NOTE.into(), serde_json::Value::Null);
                }
            } else if trimmed.chars().count() > 500 {
                return Err("linked_gpt_note 长度不能超过 500 字符".to_owned());
            } else {
                map.insert(KILO_LINKED_GPT_NOTE.into(), serde_json::json!(trimmed));
            }
        }
    }

    Ok(())
}

#[derive(Deserialize)]
pub struct StartDeviceAuthBody {
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    max_concurrency: Option<i64>,
    #[serde(default)]
    priority: Option<i64>,
    #[serde(default)]
    proxy: Option<String>,
    #[serde(default)]
    egress: Option<String>,
    /// H1 fail-closed 保护：未配置专属代理时必须显式传 `allow_direct: true`，否则 400 拒绝。
    #[serde(default)]
    allow_direct: Option<bool>,
    /// `true` 表示对已有 `kilo` 账号执行原位续签（保留 `machine_id` 与既有出口代理，除非显式更换）。
    #[serde(default)]
    reauth: Option<bool>,
    /// 可选关联池内 `codex`（GPT）账号 ID；`Some("")` 表示显式清除，`None` 表示不改动。
    #[serde(default)]
    linked_codex_account_id: Option<String>,
    /// 可选池外登记的关联 GPT 邮箱。
    #[serde(default)]
    linked_gpt_email: Option<String>,
    /// 可选池外登记的关联 GPT 套餐（`pro` / `plus` / `go` / `team`）。
    #[serde(default)]
    linked_gpt_plan: Option<String>,
    /// 可选关联 GPT 备注。
    #[serde(default)]
    linked_gpt_note: Option<String>,
}

impl std::fmt::Debug for StartDeviceAuthBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartDeviceAuthBody")
            .field("account_id", &self.account_id)
            .field("group", &self.group)
            .field("max_concurrency", &self.max_concurrency)
            .field("priority", &self.priority)
            .field("proxy", &self.proxy.as_deref().map(redact_proxy_url))
            .field("egress", &self.egress)
            .field("allow_direct", &self.allow_direct)
            .field("reauth", &self.reauth)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
pub struct PollDeviceAuthBody {
    session_id: String,
    /// 可选在轮询落库时补填或覆盖 `account_id`（仅非 `reauth` 模式允许；`reauth` 固定原账号）。
    #[serde(default)]
    account_id: Option<String>,
    /// `true` = 两段式「刷 RT 预览」模式：授权成功后仅返还明文 RT + DPoP 私钥 + 完整 JSON 与 BYOK 核验结果，
    /// 暂不写入 SQLite；操作员可复制后放弃关闭（`/discard` 释放租约），或调用 `/commit` 正式上号。
    #[serde(default)]
    preview: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct CommitDeviceAuthBody {
    commit_token: String,
    #[serde(default)]
    account_id: Option<String>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    max_concurrency: Option<i64>,
    #[serde(default)]
    priority: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct DiscardDeviceAuthBody {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    commit_token: Option<String>,
}

/// `POST /kilo/device-auth/start` —— 经绑定出口发起 Kilo UTS Device Code 授权。
async fn start_device_auth(
    State(st): State<AdminState>,
    Json(body): Json<StartDeviceAuthBody>,
) -> axum::response::Response {
    let reauth = body.reauth == Some(true);
    let account_id = body
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if let Some(ref aid) = account_id {
        if let Err(msg) = validate_account_id(aid) {
            return api_error(StatusCode::BAD_REQUEST, msg);
        }
    }

    let mut existing_machine_id: Option<String> = None;
    let mut existing_org: Option<String> = None;
    let mut existing_proxy: Option<String> = None;
    let mut expected_created_at: Option<i64> = None;
    let mut expected_primary_lease_id: Option<String> = None;
    let mut expected_gp_lease_id: Option<String> = None;
    let mut expected_existing_proxy: Option<String> = None;
    let mut target_group = body.group.as_deref().unwrap_or("").trim().to_owned();

    if reauth {
        let Some(ref aid) = account_id else {
            return api_error(
                StatusCode::BAD_REQUEST,
                "reauth 模式必须提供目标 account_id",
            );
        };
        let row = match st.store.get_account(aid) {
            Ok(Some(r)) => r,
            Ok(None) => return api_error(StatusCode::NOT_FOUND, "目标 kilo 账号不存在"),
            Err(e) => return internal_error(e),
        };
        if row.provider != "kilo" {
            return api_error(
                StatusCode::BAD_REQUEST,
                &format!("账号 `{aid}` 的 provider 为 `{}`，不是 kilo 账号", row.provider),
            );
        }
        target_group = row.group_name;
        expected_created_at = Some(row.created_at);
        existing_proxy = account_proxy(&row.extra);
        expected_existing_proxy = existing_proxy.clone();
        if let Ok(serde_json::Value::Object(map)) = serde_json::from_str(&row.extra) {
            existing_machine_id = map
                .get("machine_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| uuid::Uuid::parse_str(s).is_ok())
                .map(ToOwned::to_owned);
            existing_org = map
                .get("organization_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            expected_primary_lease_id = map
                .get(EXTRA_EGRESS_LEASE_ID)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            expected_gp_lease_id = map
                .get(super::egress_pool::EXTRA_GP_EGRESS_LEASE_ID)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
    } else {
        if let Err(resp) = require_real_group(&st, &target_group) {
            return resp;
        }
        if let Some(ref aid) = account_id {
            match st.store.get_account(aid) {
                Ok(Some(_)) => {
                    return api_error(
                        StatusCode::CONFLICT,
                        "account_id 已存在（如需续签请传 reauth: true）",
                    );
                }
                Ok(None) => {}
                Err(e) => return internal_error(e),
            }
        }
    }

    let max_concurrency = body.max_concurrency.unwrap_or(2);
    if !(1..=MAX_KILO_CONCURRENCY).contains(&max_concurrency) {
        return api_error(
            StatusCode::BAD_REQUEST,
            &format!("max_concurrency 须在 1–{MAX_KILO_CONCURRENCY} 之间"),
        );
    }

    // 校验可选 GPT 关联字段（在发起外部 /device_authorization 与租约申请前 fail-closed 拦截）
    let linked_codex_account_id: Option<Option<String>> = match body.linked_codex_account_id {
        None => None,
        Some(raw) => {
            let t = raw.trim();
            if t.is_empty() {
                Some(None)
            } else {
                match validate_linked_codex_target(t, Some(&st.store)) {
                    Ok(valid) => Some(Some(valid)),
                    Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
                }
            }
        }
    };
    let linked_gpt_email: Option<Option<String>> = match body.linked_gpt_email {
        None => None,
        Some(raw) => {
            let t = raw.trim();
            if t.is_empty() {
                Some(None)
            } else if t.chars().count() > 256 {
                return api_error(StatusCode::BAD_REQUEST, "linked_gpt_email 长度不能超过 256 字符");
            } else {
                Some(Some(t.to_owned()))
            }
        }
    };
    let linked_gpt_plan: Option<Option<String>> = match body.linked_gpt_plan {
        None => None,
        Some(raw) => {
            let t = raw.trim();
            if t.is_empty() {
                Some(None)
            } else {
                match normalize_gpt_plan(t) {
                    Ok(norm) => Some(Some(norm.to_owned())),
                    Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
                }
            }
        }
    };
    let linked_gpt_note: Option<Option<String>> = match body.linked_gpt_note {
        None => None,
        Some(raw) => {
            let t = raw.trim();
            if t.is_empty() {
                Some(None)
            } else if t.chars().count() > 500 {
                return api_error(StatusCode::BAD_REQUEST, "linked_gpt_note 长度不能超过 500 字符");
            } else {
                Some(Some(t.to_owned()))
            }
        }
    };

    let explicit_proxy = body
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let explicit_egress = body
        .egress
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if explicit_proxy.is_some() && explicit_egress.is_some() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "proxy 与 egress 选择器不能同时提供",
        );
    }

    let egress_explicitly_changed = explicit_proxy.is_some() || explicit_egress.is_some();
    let mut lease_guard =
        LeaseRollbackGuard::new(st.clone(), None, "kilo_device_auth_start_cancelled");
    let resolved_proxy: Option<String> = if let Some(raw_proxy) = explicit_proxy {
        match validate_proxy_url(raw_proxy) {
            Ok(valid) => {
                if let Err(e) = gw_kilo::transport::validate_proxy_url(&valid) {
                    return api_error(
                        StatusCode::BAD_REQUEST,
                        &format!("kilo 代理 URL 无效: {e}"),
                    );
                }
                Some(valid)
            }
            Err(msg) => return api_error(StatusCode::BAD_REQUEST, msg),
        }
    } else if let Some(pool_sel_res) = parse_pool_selection(explicit_egress) {
        let pool_sel = match pool_sel_res {
            Ok(sel) => sel,
            Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
        };
        match acquire_from_pool_selection(&st, &pool_sel, "kilo", account_id.as_deref()).await {
            Ok(acq) => {
                let url = acq.proxy_url.clone();
                lease_guard.set(acq);
                if let Err(e) = gw_kilo::transport::validate_proxy_url(&url) {
                    lease_guard
                        .release_now("kilo_device_auth_invalid_pool_proxy")
                        .await;
                    return api_error(
                        StatusCode::BAD_GATEWAY,
                        &format!("代理池返回了不受支持的代理 URL: {e}"),
                    );
                }
                Some(url)
            }
            Err(resp) => return resp,
        }
    } else if let Some(egress_str) = explicit_egress {
        let mut picker = match EgressPicker::build(&st.store, Some(egress_str)) {
            Ok(p) => p,
            Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
        };
        match picker.next_for_provider("kilo") {
            Ok(Some(url)) => {
                if let Err(e) = gw_kilo::transport::validate_proxy_url(&url) {
                    return api_error(
                        StatusCode::BAD_REQUEST,
                        &format!("egress_pool 代理 URL 无效: {e}"),
                    );
                }
                Some(url)
            }
            Ok(None) => None,
            Err(msg) => return api_error(StatusCode::BAD_REQUEST, &msg),
        }
    } else if reauth {
        existing_proxy
    } else {
        None
    };

    if resolved_proxy.is_none() && body.allow_direct != Some(true) {
        lease_guard
            .release_now("kilo_device_auth_direct_blocked")
            .await;
        return api_error(
            StatusCode::BAD_REQUEST,
            "Kilo 上号默认要求绑定专属出口代理（proxy 或 egress=pool:<id>）；确需服务器直连请显式传 allow_direct: true",
        );
    }

    let (dpop_key_b64, _dpop_key) = match DpopKey::generate() {
        Ok(k) => k,
        Err(e) => {
            lease_guard
                .release_now("kilo_device_auth_dpop_gen_err")
                .await;
            return internal_error(format!("生成 Kilo ES256 DPoP 密钥失败: {e}"));
        }
    };
    let machine_id = existing_machine_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let (uts_base_url, _models_url, _profile_url) = resolve_endpoints(&st);
    // 为本次 Device Code 会话创建独立传输连接池，使 /device_authorization 与后续全部 5s /token 轮询及收尾复用同一 TLS 1.3 长连接。
    let session_id = uuid::Uuid::new_v4().to_string();
    let session_pool = Arc::new(AccountTransportPool::new());
    let transport_cfg = build_ephemeral_transport(
        &st,
        resolved_proxy.clone(),
        Some((session_id.as_str(), &session_pool)),
    );

    let auth_resp = match start_device_authorization(&uts_base_url, &transport_cfg).await {
        Ok(r) => r,
        Err(e) => {
            lease_guard.release_now("kilo_device_auth_start_err").await;
            return api_error(
                StatusCode::BAD_GATEWAY,
                &format!(
                    "发起 Kilo Device Authorization 失败: {}",
                    scrub_userinfo_in_text(&e.message)
                ),
            );
        }
    };

    let ttl_secs = auth_resp.expires_in.clamp(30, MAX_SESSION_TTL_SECS);
    let interval = auth_resp.interval.clamp(2, 30);
    let now = Instant::now();
    let egress_summary = resolved_proxy
        .as_deref()
        .map(redact_proxy_url)
        .unwrap_or_else(|| "direct".to_owned());

    let insert_result = {
        let mut map = st
            .kilo_pending_sessions
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut evicted = sweep_expired_locked(&mut map);
        while map.len() >= MAX_PENDING_SESSIONS {
            let oldest_key = map
                .iter()
                .filter(|(_, s)| !s.in_flight)
                .min_by_key(|(_, s)| s.created_at)
                .map(|(k, _)| k.clone());
            let Some(k) = oldest_key else {
                break;
            };
            if let Some(old) = map.remove(&k) {
                if let Some(lease) = old.acquired_lease {
                    evicted.push(lease.lease_id);
                }
            }
        }
        if map.len() >= MAX_PENDING_SESSIONS {
            Err(evicted)
        } else {
            let acquired_lease = lease_guard.take();
            map.insert(
                session_id.clone(),
                PendingKiloDeviceSession {
                    device_code: auth_resp.device_code,
                    dpop_key_b64,
                    machine_id,
                    proxy_url: resolved_proxy,
                    transport_pool: session_pool,
                    existing_org,
                    acquired_lease,
                    egress_explicitly_changed,
                    expected_created_at,
                    expected_primary_lease_id,
                    expected_gp_lease_id,
                    expected_existing_proxy,
                    account_id,
                    group: target_group,
                    max_concurrency,
                    priority: body.priority,
                    reauth,
                    linked_codex_account_id,
                    linked_gpt_email,
                    linked_gpt_plan,
                    linked_gpt_note,
                    interval,
                    created_at: now,
                    expires_at: now + Duration::from_secs(ttl_secs),
                    in_flight: false,
                    finalizing: false,
                    discarded: false,
                },
            );
            Ok(evicted)
        }
    };
    let evicted_leases = match insert_result {
        Ok(evicted) => evicted,
        Err(evicted) => {
            spawn_release_abandoned_leases(&st, evicted, "kilo_device_auth_evicted");
            lease_guard.release_now("kilo_device_auth_full").await;
            return api_error(
                StatusCode::TOO_MANY_REQUESTS,
                "待完成的 Kilo Device Code 会话过多，请稍后再试",
            );
        }
    };
    spawn_release_abandoned_leases(&st, evicted_leases, "kilo_device_auth_sweep");

    Json(serde_json::json!({
        "session_id": session_id,
        "user_code": auth_resp.user_code,
        "verification_uri": auth_resp.verification_uri,
        "verification_uri_complete": auth_resp.verification_uri_complete,
        "expires_in": ttl_secs,
        "interval": interval,
        "egress": egress_summary,
        "reauth": reauth,
    }))
    .into_response()
}

enum RestoreIdleOutcome {
    /// 会话已正常复位 `in_flight = false`，等待下一拍轮询。
    Restored,
    /// 会话已被 `/discard` 标记放弃或已进入 `finalizing` 消费阶段：已从表移除，附带待释放的 `gw-egress` 租约 ID（若有）。
    Discarded(Option<String>),
}

/// 轮询失败/完成前确保恢复 `in_flight` 标志（若在途期间已被 `/discard` 标记放弃或已进入 `finalizing` 消费阶段，
/// 则直接移除并返回 `Discarded(Option<lease_id>)`，彻底区分「无租约的已取消会话」与「正常复位」）。
fn restore_session_idle(
    sessions: &KiloPendingSessionStore,
    session_id: &str,
    new_interval: Option<u64>,
) -> RestoreIdleOutcome {
    let mut map = sessions.0.lock().unwrap_or_else(|e| e.into_inner());
    let should_remove = map
        .get(session_id)
        .is_some_and(|s| s.discarded || s.finalizing);
    if should_remove {
        let lid = map
            .remove(session_id)
            .and_then(|s| s.acquired_lease.map(|l| l.lease_id));
        return RestoreIdleOutcome::Discarded(lid);
    }
    if let Some(sess) = map.get_mut(session_id) {
        sess.in_flight = false;
        if let Some(iv) = new_interval {
            sess.interval = iv;
        }
    }
    RestoreIdleOutcome::Restored
}

fn take_session(
    sessions: &KiloPendingSessionStore,
    session_id: &str,
) -> Option<PendingKiloDeviceSession> {
    let mut map = sessions.0.lock().unwrap_or_else(|e| e.into_inner());
    map.remove(session_id)
}

fn sanitize_email_to_account_id(email: &str) -> Option<String> {
    let local = email.trim().split('@').next().unwrap_or("").trim();
    let cleaned: String = local
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() {
        return None;
    }
    let candidate = format!("kilo-{trimmed}");
    let truncated: String = candidate.chars().take(64).collect();
    validate_account_id(&truncated).ok().map(|()| truncated)
}

/// `POST /kilo/device-auth/poll` —— 轮询 Device Code，确认后校验 BYOK 目录并原子落库。
async fn poll_device_auth(
    State(st): State<AdminState>,
    Json(body): Json<PollDeviceAuthBody>,
) -> axum::response::Response {
    let session_id = body.session_id.trim().to_owned();
    if session_id.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "缺少 session_id");
    }

    let override_account_id = body
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if let Some(ref aid) = override_account_id {
        if let Err(msg) = validate_account_id(aid) {
            return api_error(StatusCode::BAD_REQUEST, msg);
        }
    }

    enum PollAcquire {
        Ready {
            device_code: String,
            dpop_b64: String,
            machine_id: String,
            proxy_url: Option<String>,
            transport_pool: Arc<AccountTransportPool>,
            existing_org: Option<String>,
            interval: u64,
            remaining_secs: u64,
            reauth: bool,
        },
        NotFound,
        InFlight,
        Expired(Option<AcquiredLease>),
    }

    let (evicted, acquire) = {
        let mut map = st
            .kilo_pending_sessions
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 先检查目标会话是否已过期或已放弃，返回精确的 410 Gone（status="expired"），再清扫其余过期会话。
        let res = match map.get_mut(&session_id) {
            None => PollAcquire::NotFound,
            Some(sess) if sess.in_flight => PollAcquire::InFlight,
            Some(sess) if sess.discarded || Instant::now() >= sess.expires_at => {
                let expired = map.remove(&session_id);
                PollAcquire::Expired(expired.and_then(|s| s.acquired_lease))
            }
            Some(sess) => {
                sess.in_flight = true;
                PollAcquire::Ready {
                    device_code: sess.device_code.clone(),
                    dpop_b64: sess.dpop_key_b64.clone(),
                    machine_id: sess.machine_id.clone(),
                    proxy_url: sess.proxy_url.clone(),
                    transport_pool: Arc::clone(&sess.transport_pool),
                    existing_org: sess.existing_org.clone(),
                    interval: sess.interval,
                    remaining_secs: sess
                        .expires_at
                        .saturating_duration_since(Instant::now())
                        .as_secs(),
                    reauth: sess.reauth,
                }
            }
        };
        let evicted = sweep_expired_locked(&mut map);
        (evicted, res)
    };
    spawn_release_abandoned_leases(&st, evicted, "kilo_device_auth_poll_sweep");

    let (
        device_code,
        dpop_b64,
        machine_id,
        proxy_url,
        transport_pool,
        existing_org,
        interval,
        remaining_secs,
        reauth,
    ) = match acquire {
        PollAcquire::NotFound => {
            return api_error(StatusCode::NOT_FOUND, "Device Code 会话不存在或已过期");
        }
        PollAcquire::InFlight => {
            return api_error(
                StatusCode::CONFLICT,
                "该会话已有轮询请求正在进行中，请稍候重试",
            );
        }
        PollAcquire::Expired(lease) => {
            let mut guard = LeaseRollbackGuard::new(
                st.clone(),
                lease,
                "kilo_device_auth_expired_cancelled",
            );
            guard.release_now("kilo_device_auth_expired").await;
            return (
                StatusCode::GONE,
                Json(serde_json::json!({
                    "status": "expired",
                    "error": "Device Code 会话已过期，请重新发起",
                })),
            )
                .into_response();
        }
        PollAcquire::Ready {
            device_code,
            dpop_b64,
            machine_id,
            proxy_url,
            transport_pool,
            existing_org,
            interval,
            remaining_secs,
            reauth,
        } => (
            device_code,
            dpop_b64,
            machine_id,
            proxy_url,
            transport_pool,
            existing_org,
            interval,
            remaining_secs,
            reauth,
        ),
    };
    let preview_mode = body.preview == Some(true);
    // 取消安全守卫：任意 `.await` 中断均自动复位 `in_flight = false`（若中途被 discard 则自动释放租约）。
    let mut in_flight_guard = PollInFlightGuard::new(st.clone(), session_id.clone());

    if preview_mode && reauth {
        in_flight_guard.disarm();
        if let RestoreIdleOutcome::Discarded(Some(lid)) =
            restore_session_idle(&st.kilo_pending_sessions, &session_id, None)
        {
            let mut g = LeaseIdsRollbackGuard::new(
                st.clone(),
                vec![lid],
                "kilo_preview_reauth_discarded_cancelled",
            );
            g.release_all_now("kilo_preview_reauth_discarded").await;
        }
        return api_error(
            StatusCode::BAD_REQUEST,
            "reauth 原位续签模式不支持预览，请直接完成续签",
        );
    }

    let dpop_key = match DpopKey::from_pkcs8_b64(&dpop_b64) {
        Ok(k) => k,
        Err(e) => {
            in_flight_guard.disarm();
            if let Some(s) = take_session(&st.kilo_pending_sessions, &session_id) {
                let mut guard = LeaseRollbackGuard::new(
                    st.clone(),
                    s.acquired_lease,
                    "kilo_dpop_decode_err_cancelled",
                );
                guard.release_now("kilo_dpop_decode_err").await;
            }
            return internal_error(format!("恢复会话 DPoP 密钥失败: {e}"));
        }
    };

    let (uts_base_url, models_url, profile_url) = resolve_endpoints(&st);
    let transport_cfg = build_ephemeral_transport(
        &st,
        proxy_url.clone(),
        Some((session_id.as_str(), &transport_pool)),
    );

    let outcome = match poll_device_token(&uts_base_url, &device_code, &dpop_key, &transport_cfg)
        .await
    {
        Ok(o) => o,
        Err(e) => {
            in_flight_guard.disarm();
            if let RestoreIdleOutcome::Discarded(lid_opt) =
                restore_session_idle(&st.kilo_pending_sessions, &session_id, None)
            {
                if let Some(lid) = lid_opt {
                    let mut g = LeaseIdsRollbackGuard::new(
                        st.clone(),
                        vec![lid],
                        "kilo_poll_err_discarded_cancelled",
                    );
                    g.release_all_now("kilo_poll_err_discarded").await;
                }
                return (
                    StatusCode::GONE,
                    Json(serde_json::json!({
                        "status": "expired",
                        "error": "Device Code 会话已取消",
                    })),
                )
                    .into_response();
            }
            return api_error(
                StatusCode::BAD_GATEWAY,
                &format!(
                    "轮询 Kilo /token 失败: {}",
                    scrub_userinfo_in_text(&e.message)
                ),
            );
        }
    };

    let initial_tok = match outcome {
        DevicePollOutcome::Pending => {
            in_flight_guard.disarm();
            if let RestoreIdleOutcome::Discarded(lid_opt) =
                restore_session_idle(&st.kilo_pending_sessions, &session_id, None)
            {
                if let Some(lid) = lid_opt {
                    let mut g = LeaseIdsRollbackGuard::new(
                        st.clone(),
                        vec![lid],
                        "kilo_poll_pending_discarded_cancelled",
                    );
                    g.release_all_now("kilo_poll_pending_discarded").await;
                }
                return (
                    StatusCode::GONE,
                    Json(serde_json::json!({
                        "status": "expired",
                        "error": "Device Code 会话已取消",
                    })),
                )
                    .into_response();
            }
            return Json(serde_json::json!({
                "status": "pending",
                "interval": interval,
                "expires_in_remaining": remaining_secs,
            }))
            .into_response();
        }
        DevicePollOutcome::SlowDown { retry_after_secs } => {
            let next_interval = (interval + 5)
                .max(retry_after_secs.unwrap_or(0))
                .min(60);
            in_flight_guard.disarm();
            if let RestoreIdleOutcome::Discarded(lid_opt) =
                restore_session_idle(&st.kilo_pending_sessions, &session_id, Some(next_interval))
            {
                if let Some(lid) = lid_opt {
                    let mut g = LeaseIdsRollbackGuard::new(
                        st.clone(),
                        vec![lid],
                        "kilo_poll_slowdown_discarded_cancelled",
                    );
                    g.release_all_now("kilo_poll_slowdown_discarded").await;
                }
                return (
                    StatusCode::GONE,
                    Json(serde_json::json!({
                        "status": "expired",
                        "error": "Device Code 会话已取消",
                    })),
                )
                    .into_response();
            }
            return Json(serde_json::json!({
                "status": "slow_down",
                "interval": next_interval,
                "expires_in_remaining": remaining_secs,
            }))
            .into_response();
        }
        DevicePollOutcome::Expired => {
            in_flight_guard.disarm();
            if let Some(s) = take_session(&st.kilo_pending_sessions, &session_id) {
                let mut guard = LeaseRollbackGuard::new(
                    st.clone(),
                    s.acquired_lease,
                    "kilo_device_code_expired_cancelled",
                );
                guard.release_now("kilo_device_code_expired").await;
            }
            return (
                StatusCode::GONE,
                Json(serde_json::json!({
                    "status": "expired",
                    "error": "Device Code 已过期，请重新发起",
                })),
            )
                .into_response();
        }
        DevicePollOutcome::Denied => {
            in_flight_guard.disarm();
            if let Some(s) = take_session(&st.kilo_pending_sessions, &session_id) {
                let mut guard = LeaseRollbackGuard::new(
                    st.clone(),
                    s.acquired_lease,
                    "kilo_device_code_denied_cancelled",
                );
                guard.release_now("kilo_device_code_denied").await;
            }
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "status": "denied",
                    "error": "用户拒绝了设备授权",
                })),
            )
                .into_response();
        }
        DevicePollOutcome::Approved(tok) => tok,
    };

    // 已经获得授权，先在锁内标记 `finalizing = true` 并保留会话在 `.0` 中（同时保持 `in_flight_guard` 武装）：
    // 1. 若在随后 3 跳外部 HTTPS 期间收到 `/discard { session_id }`，可命中该会话并标记 `discarded = true`，
    //    在即将写库或插入预览前原子中止，绝不静默覆写 reauth 账号或泄漏孤儿预览/租约；
    // 2. 若 Future 在 3 跳网络 I/O 中途被客户端断连 Drop，`PollInFlightGuard::drop` 见到 `finalizing == true`
    //    会直接移除会话并后台释放租约，既防租约泄漏也防已消费的 device_code 被二次轮询。
    enum FinalizeAcquire {
        Ready,
        NotFound,
        Discarded(Option<AcquiredLease>),
    }
    let finalize_state = {
        let mut map = st
            .kilo_pending_sessions
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match map.get_mut(&session_id) {
            None => FinalizeAcquire::NotFound,
            Some(sess) if sess.discarded => {
                let removed = map.remove(&session_id);
                FinalizeAcquire::Discarded(removed.and_then(|s| s.acquired_lease))
            }
            Some(sess) => {
                sess.finalizing = true;
                FinalizeAcquire::Ready
            }
        }
    };
    match finalize_state {
        FinalizeAcquire::NotFound => {
            in_flight_guard.disarm();
            return api_error_terminal(StatusCode::NOT_FOUND, "Device Code 会话已失效");
        }
        FinalizeAcquire::Discarded(lease) => {
            in_flight_guard.disarm();
            let mut lease_guard = LeaseRollbackGuard::new(
                st.clone(),
                lease,
                "kilo_device_auth_discarded_in_flight_cancelled",
            );
            lease_guard
                .release_now("kilo_device_auth_discarded_in_flight")
                .await;
            return (
                StatusCode::GONE,
                Json(serde_json::json!({
                    "status": "expired",
                    "error": "Device Code 会话已被放弃",
                })),
            )
                .into_response();
        }
        FinalizeAcquire::Ready => {}
    }

    let release_finalizing_session = |st: &AdminState, session_id: &str| {
        let lease = take_session(&st.kilo_pending_sessions, session_id)
            .and_then(|s| s.acquired_lease);
        LeaseRollbackGuard::new(st.clone(), lease, "kilo_device_auth_finalize_err_cancelled")
    };

    let refresh_token = match initial_tok
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(rt) => rt.to_owned(),
        None => {
            in_flight_guard.disarm();
            let mut lease_guard = release_finalizing_session(&st, &session_id);
            lease_guard.release_now("kilo_missing_rt").await;
            return api_error_terminal(
                StatusCode::BAD_GATEWAY,
                "Kilo /token 授权响应缺少 refresh_token，已中止入池",
            );
        }
    };

    // 对齐官方 kilo v7.9.0 登录后伴随序列（R1 #25-#28 / R2 #23-#26 / R4 #10-#13）：
    // 1. 先以刚拿到的 kilo-api 内存 AT 调 `GET /api/profile`（Accept: */*）与 `GET /api/profile?client_context=v1`（Accept: application/json）；
    // 2. 再以同一对 DPoP 密钥与同一代理，换发 kilo-gateway 受众 AT（严禁把 kilo-api AT 当 gateway AT 落库）；
    // 3. 最后拉取 `/api/v1/models` 核验 BYOK。
    let _ = fetch_profile_basic(&profile_url, &initial_tok.access_token, &transport_cfg).await;
    let profile = fetch_profile(&profile_url, &initial_tok.access_token, &transport_cfg)
        .await
        .ok();
    let profile_email = profile
        .as_ref()
        .and_then(|p| p.user.as_ref())
        .and_then(|u| u.email.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let profile_org = profile
        .as_ref()
        .and_then(|p| p.resolve_organization_id(if reauth { existing_org.as_deref() } else { None }));

    let (gw_tok, gw_jwt) = match exchange_refresh_token_for_audience(
        &uts_base_url,
        &refresh_token,
        &dpop_key,
        RESOURCE_KILO_GATEWAY,
        SCOPE_KILO_GATEWAY,
        "kilo-gateway",
        &transport_cfg,
    )
    .await
    {
        Ok(res) => res,
        Err(AuthExchangeError::ContractDrift { code, field }) => {
            in_flight_guard.disarm();
            let mut lease_guard = release_finalizing_session(&st, &session_id);
            lease_guard.release_now("kilo_gw_at_drift").await;
            return api_error_terminal(
                StatusCode::BAD_GATEWAY,
                &format!("Kilo gateway 令牌契约漂移 ({code} / {field})，已 fail-closed 中止入池"),
            );
        }
        Err(AuthExchangeError::Upstream(e)) => {
            in_flight_guard.disarm();
            let mut lease_guard = release_finalizing_session(&st, &session_id);
            lease_guard.release_now("kilo_gw_at_err").await;
            return api_error_terminal(
                StatusCode::BAD_GATEWAY,
                &format!(
                    "换发 kilo-gateway 令牌失败: {}",
                    scrub_userinfo_in_text(&e.message)
                ),
            );
        }
    };

    // 实测 `/api/v1/models` 核验该号已绑定 ChatGPT SIWC BYOK。
    // - 直接落库模式：校验失败或 0 BYOK 模型一律 fail-closed 拒收入池；
    // - 预览模式（`preview: true`，用于指定代理出口刷 RT）：即便尚未绑定 BYOK 或目录检查瞬断，
    //   仍返还刚刷出的 RT + DPoP 凭据供复制，但将 `can_commit: false` 并立即释放代理池租约，严禁误入池。
    let models_check = fetch_account_models_catalog(
        &models_url,
        &gw_tok.access_token,
        profile_org.as_deref(),
        &transport_cfg,
    )
    .await;

    // 3 跳上游网络 I/O 全部结束：此刻原子取出 `sess` 并复查 `sess.discarded`，将租约移交 `LeaseRollbackGuard`。
    in_flight_guard.disarm();
    let Some(mut sess) = take_session(&st.kilo_pending_sessions, &session_id) else {
        return api_error_terminal(StatusCode::NOT_FOUND, "Device Code 会话已失效");
    };
    let mut lease_guard = LeaseRollbackGuard::new(
        st.clone(),
        sess.acquired_lease.take(),
        "kilo_device_auth_poll_cancelled",
    );
    if sess.discarded {
        lease_guard
            .release_now("kilo_device_auth_discarded_during_finalize")
            .await;
        return (
            StatusCode::GONE,
            Json(serde_json::json!({
                "status": "expired",
                "error": "Device Code 会话已被放弃",
            })),
        )
            .into_response();
    }

    let (parsed_models_opt, commit_block_reason): (Option<gw_kilo::models::ParsedModelsCatalog>, Option<String>) =
        match models_check {
            Ok((parsed, _summary)) => {
                if parsed.byok_models.is_empty() {
                    if !preview_mode {
                        lease_guard.release_now("kilo_byok_empty").await;
                        return api_error_terminal(
                            StatusCode::BAD_REQUEST,
                            "该 Kilo 账号尚未在 /byok 绑定可用的 OpenAI ChatGPT BYOK 订阅（hasUserByokAvailable=true 的 OpenAI 模型数为 0），已拒绝入池以防误扣付费余额",
                        );
                    }
                    (
                        Some(parsed),
                        Some(
                            "该 Kilo 账号尚未在 /byok 绑定可用的 OpenAI ChatGPT BYOK 订阅（hasUserByokAvailable=true 的 OpenAI 模型数为 0），禁止写入号池以防误扣付费余额；您仍可复制上方 RT + DPoP 凭据"
                                .to_owned(),
                        ),
                    )
                } else {
                    (Some(parsed), None)
                }
            }
            Err(e) => {
                let scrubbed = scrub_userinfo_in_text(&e.message);
                if !preview_mode {
                    lease_guard.release_now("kilo_models_verify_err").await;
                    return api_error_terminal(
                        StatusCode::BAD_GATEWAY,
                        &format!("校验 Kilo BYOK 模型目录失败: {scrubbed}"),
                    );
                }
                (
                    None,
                    Some(format!(
                        "校验 Kilo BYOK 模型目录失败（{scrubbed}），禁止写入号池；您仍可复制上方 RT + DPoP 凭据"
                    )),
                )
            }
        };

    let now = now_unix();
    let exp_unix = gw_jwt
        .exp
        .unwrap_or_else(|| now.saturating_add(gw_tok.expires_in.min(i64::MAX as u64) as i64));
    let expires_at_rfc3339 = format_rfc3339_utc(exp_unix);
    let auth_issued_at_rfc3339 = format_rfc3339_utc(now);
    let byok_model_count = parsed_models_opt
        .as_ref()
        .map(|p| p.byok_models.len())
        .unwrap_or(0);
    let byok_public_ids: Vec<String> = parsed_models_opt
        .as_ref()
        .map(|p| {
            p.byok_models
                .iter()
                .take(50)
                .map(|m| m.public_id.clone())
                .collect()
        })
        .unwrap_or_default();
    let has_gpt_6_3_astra = parsed_models_opt.as_ref().is_some_and(|p| {
        p.byok_models
            .iter()
            .any(|m| m.wire_id.eq_ignore_ascii_case("openai/gpt-6.3-astra"))
    });

    let mut extra_map = serde_json::Map::new();
    extra_map.insert("refresh_token".into(), serde_json::json!(refresh_token));
    extra_map.insert("dpop_key".into(), serde_json::json!(sess.dpop_key_b64));
    extra_map.insert("machine_id".into(), serde_json::json!(machine_id));
    extra_map.insert(
        "access_token".into(),
        serde_json::json!(gw_tok.access_token),
    );
    extra_map.insert(
        "expires_at".into(),
        serde_json::json!(expires_at_rfc3339),
    );
    extra_map.insert(
        "auth_issued_at".into(),
        serde_json::json!(auth_issued_at_rfc3339),
    );
    if parsed_models_opt.is_some() {
        extra_map.insert(
            KILO_BYOK_VERIFIED_AT.into(),
            serde_json::json!(auth_issued_at_rfc3339),
        );
        extra_map.insert(
            KILO_BYOK_MODEL_COUNT.into(),
            serde_json::json!(byok_model_count),
        );
        extra_map.insert(
            KILO_HAS_GPT_6_3_ASTRA.into(),
            serde_json::json!(has_gpt_6_3_astra),
        );
        let preview_models: Vec<String> = byok_public_ids.iter().take(12).cloned().collect();
        extra_map.insert(
            KILO_BYOK_MODELS_PREVIEW.into(),
            serde_json::json!(preview_models),
        );
    }
    if let Some(opt_id) = sess.linked_codex_account_id {
        match opt_id {
            Some(v) => {
                extra_map.insert(KILO_LINKED_CODEX_ACCOUNT_ID.into(), serde_json::json!(v));
            }
            None if reauth => {
                extra_map.insert(KILO_LINKED_CODEX_ACCOUNT_ID.into(), serde_json::Value::Null);
            }
            None => {}
        }
    }
    if let Some(opt_email) = sess.linked_gpt_email {
        match opt_email {
            Some(v) => {
                extra_map.insert(KILO_LINKED_GPT_EMAIL.into(), serde_json::json!(v));
            }
            None if reauth => {
                extra_map.insert(KILO_LINKED_GPT_EMAIL.into(), serde_json::Value::Null);
            }
            None => {}
        }
    }
    if let Some(opt_plan) = sess.linked_gpt_plan {
        match opt_plan {
            Some(v) => {
                extra_map.insert(KILO_LINKED_GPT_PLAN.into(), serde_json::json!(v));
            }
            None if reauth => {
                extra_map.insert(KILO_LINKED_GPT_PLAN.into(), serde_json::Value::Null);
            }
            None => {}
        }
    }
    if let Some(opt_note) = sess.linked_gpt_note {
        match opt_note {
            Some(v) => {
                extra_map.insert(KILO_LINKED_GPT_NOTE.into(), serde_json::json!(v));
            }
            None if reauth => {
                extra_map.insert(KILO_LINKED_GPT_NOTE.into(), serde_json::Value::Null);
            }
            None => {}
        }
    }
    if let Some(sub) = gw_jwt.sub.filter(|s| !s.trim().is_empty()) {
        extra_map.insert("kilo_sub".into(), serde_json::json!(sub));
    }
    if let Some(email) = profile_email {
        extra_map.insert("email".into(), serde_json::json!(email));
    }
    if let Some(org) = profile_org {
        extra_map.insert("organization_id".into(), serde_json::json!(org));
    } else if reauth
        && profile
            .as_ref()
            .and_then(|p| p.client_context.as_ref())
            .is_some()
    {
        // 仅当 Profile 完整返回 clientContext 且确认无 lockedOrganizationId/可用组织时，才显式清除旧组织 ID。
        extra_map.insert("organization_id".into(), serde_json::Value::Null);
    }
    if let Some(lease) = lease_guard.as_ref() {
        lease.apply_to_extra(&mut extra_map, false, false);
    } else if reauth && sess.egress_explicitly_changed {
        // reauth 显式切换到静态代理或 direct：显式清除旧 gw-egress 租约元数据（gw-store 会物理移除 null 键），
        // 且 direct 时清掉旧 proxy。
        extra_map.insert(EXTRA_EGRESS_LEASE_ID.into(), serde_json::Value::Null);
        extra_map.insert(EXTRA_EGRESS_PROXY_ID.into(), serde_json::Value::Null);
        extra_map.insert(EXTRA_EGRESS_GEO.into(), serde_json::Value::Null);
        match sess.proxy_url {
            Some(ref p) => {
                extra_map.insert("proxy".into(), serde_json::json!(p));
            }
            None => {
                extra_map.insert("proxy".into(), serde_json::Value::Null);
            }
        }
    } else if !reauth {
        // 新建账号（静态代理 / egress=auto / direct）绝不写入 null 服务端租约键；
        // reauth 且未显式更换出口时不回写旧 proxy，避免覆盖并发管理员 PATCH 过的出口。
        if let Some(ref p) = sess.proxy_url {
            extra_map.insert("proxy".into(), serde_json::json!(p));
        }
    }
    if let Some(pri) = sess.priority {
        extra_map.insert("priority".into(), serde_json::json!(pri));
    }

    if reauth {
        let Some(ref target_id) = sess.account_id else {
            lease_guard.release_now("kilo_reauth_no_id").await;
            return internal_error("reauth 会话缺少 account_id");
        };
        let existing_row = match st.store.get_account(target_id) {
            Ok(Some(r)) => r,
            Ok(None) => {
                lease_guard.release_now("kilo_reauth_missing").await;
                return api_error_terminal(StatusCode::NOT_FOUND, "目标 kilo 账号已不存在");
            }
            Err(e) => {
                lease_guard.release_now("kilo_reauth_read_err").await;
                return internal_error(e);
            }
        };
        if existing_row.provider != "kilo" {
            lease_guard.release_now("kilo_reauth_wrong_provider").await;
            return api_error_terminal(
                StatusCode::BAD_REQUEST,
                &format!(
                    "账号 `{target_id}` 的 provider 已变为 `{}`，不是 kilo 账号",
                    existing_row.provider
                ),
            );
        }
        if account_proxy(&existing_row.extra) != sess.expected_existing_proxy {
            lease_guard.release_now("kilo_reauth_proxy_conflict").await;
            return api_error_terminal(
                StatusCode::CONFLICT,
                "目标 kilo 账号的出口代理在续签期间已发生并发变更，请重新发起续签",
            );
        }
        // 核验新授权账号的 `kilo_sub` 与原账号一致，防止浏览器误登其他 Kilo 号覆盖原号（串用 machine_id 与代理出口）。
        let existing_sub = serde_json::from_str::<serde_json::Value>(&existing_row.extra)
            .ok()
            .and_then(|v| {
                v.get("kilo_sub")
                    .and_then(|s| s.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            });
        let new_sub = extra_map
            .get("kilo_sub")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(old_sub) = existing_sub.as_deref() {
            if new_sub != Some(old_sub) {
                lease_guard.release_now("kilo_reauth_sub_mismatch").await;
                return api_error_terminal(
                    StatusCode::CONFLICT,
                    "本次授权登录的 Kilo 账号身份 (kilo_sub) 与原账号不一致或缺失，已拒绝覆盖以防跨号串用 machine_id 与代理出口",
                );
            }
        }
        let patch_json = match serde_json::to_string(&extra_map) {
            Ok(s) => s,
            Err(e) => {
                lease_guard.release_now("kilo_reauth_ser_err").await;
                return internal_error(e);
            }
        };
        let patch = AccountPatch {
            extra: Some(patch_json),
            ..AccountPatch::default()
        };
        let expected_state = sess
            .expected_created_at
            .map(|created_at| ExpectedAccountEgressState {
                created_at,
                primary_lease_id: sess.expected_primary_lease_id.clone(),
                gp_lease_id: sess.expected_gp_lease_id.clone(),
            });
        let opts = EgressAdminUpdateOptions {
            unbind_google_plan: false,
            expected_state,
            enqueue_outbox: true,
        };
        match st.store.update_account_admin_atomic(
            target_id,
            &patch,
            Some(AccountExtraEdit::Merge),
            false,
            &opts,
        ) {
            Ok((UpdateAccountOutcome::Ok, lease_diff)) => {
                // 新租约已正式落库归属该账号，解除取消回滚守卫。
                let _ = lease_guard.take();
                // 先通知 worker 同步新凭据/新出口并重置账号运行态（清冷却/失败计数/守卫隔离），
                // 再释放旧租约（防在途 worker 仍使用刚释放的旧租约）。
                poke_workers_sync(&st).await;
                poke_workers_reset_account(&st, target_id).await;
                release_lease_id_opt(
                    &st,
                    lease_diff.released_primary_lease_id.as_deref(),
                    "kilo_reauth_replaced_lease",
                )
                .await;
                let account_view = match st.store.get_account(target_id) {
                    Ok(Some(row)) => redacted_view(row, None),
                    _ => serde_json::json!({ "account_id": target_id }),
                };
                return Json(serde_json::json!({
                    "status": "approved",
                    "reauth": true,
                    "account": account_view,
                    "byok_model_count": byok_model_count,
                    "has_gpt_6_3_astra": has_gpt_6_3_astra,
                    "byok_models": byok_public_ids,
                }))
                .into_response();
            }
            Ok((UpdateAccountOutcome::NotFound, _)) => {
                lease_guard.release_now("kilo_reauth_not_found").await;
                return api_error_terminal(StatusCode::NOT_FOUND, "目标 kilo 账号已不存在");
            }
            Ok((UpdateAccountOutcome::LeaseConflict, _)) => {
                lease_guard.release_now("kilo_reauth_lease_conflict").await;
                return api_error_terminal(
                    StatusCode::CONFLICT,
                    "目标 kilo 账号的出口/租约状态在续签期间已发生并发变更，请刷新后重试",
                );
            }
            Ok((_, _)) => {
                lease_guard.release_now("kilo_reauth_rejected").await;
                return api_error_terminal(StatusCode::CONFLICT, "更新 kilo 账号被拒绝");
            }
            Err(e) => {
                lease_guard.release_now("kilo_reauth_write_err").await;
                return internal_error(e);
            }
        }
    }

    let suggested_account_id = override_account_id
        .clone()
        .or_else(|| sess.account_id.clone())
        .or_else(|| {
            extra_map
                .get("email")
                .and_then(|v| v.as_str())
                .and_then(sanitize_email_to_account_id)
        })
        .unwrap_or_else(|| {
            let suffix = &uuid::Uuid::new_v4().simple().to_string()[..8];
            format!("kilo-{suffix}")
        });

    if preview_mode {
        let can_commit = commit_block_reason.is_none();
        if !can_commit {
            // 不可入池时立即释放暂持代理池租约，但仍将明文 RT + DPoP 返给操作员复制。
            lease_guard.release_now("kilo_preview_cannot_commit").await;
        }
        let egress_from_pool = lease_guard.as_ref().is_some();
        let redacted_proxy = sess.proxy_url.as_deref().map(redact_proxy_url);
        let egress_summary = redacted_proxy
            .clone()
            .unwrap_or_else(|| "direct".to_owned());

        let email_val = extra_map
            .get("email")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let org_val = extra_map
            .get("organization_id")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let sub_val = extra_map
            .get("kilo_sub")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);

        let auth_json = serde_json::json!({
            "provider": "kilo",
            "refresh_token": refresh_token,
            "dpop_key": sess.dpop_key_b64,
            "machine_id": machine_id,
            "access_token": gw_tok.access_token,
            "expires_at": expires_at_rfc3339,
            "auth_issued_at": auth_issued_at_rfc3339,
            "email": email_val,
            "organization_id": org_val,
            "kilo_sub": sub_val,
        });
        let credentials_json = serde_json::json!({
            "refresh_token": refresh_token,
            "dpop_key": sess.dpop_key_b64,
            "machine_id": machine_id,
            "access_token": gw_tok.access_token,
            "expires_at": expires_at_rfc3339,
            "auth_issued_at": auth_issued_at_rfc3339,
            "email": email_val,
            "organization_id": org_val,
            "kilo_sub": sub_val,
            "auth_json": auth_json,
        });

        let commit_token = uuid::Uuid::new_v4().to_string();
        let now_inst = Instant::now();
        let held_lease = lease_guard.take();
        let evicted = insert_preview(
            &st,
            commit_token.clone(),
            PendingKiloPreview {
                extra_map,
                acquired_lease: held_lease,
                proxy_url: sess.proxy_url,
                account_id: override_account_id.or(sess.account_id),
                suggested_account_id: suggested_account_id.clone(),
                group: sess.group.clone(),
                max_concurrency: sess.max_concurrency,
                can_commit,
                commit_block_reason: commit_block_reason.clone(),
                byok_model_count,
                has_gpt_6_3_astra,
                byok_public_ids: byok_public_ids.clone(),
                created_at: now_inst,
                expires_at: now_inst + Duration::from_secs(PREVIEW_TTL_SECS),
            },
        );
        spawn_release_abandoned_leases(&st, evicted, "kilo_preview_evicted");

        return Json(serde_json::json!({
            "status": "preview",
            "preview": true,
            "commit_token": commit_token,
            "expires_in_sec": PREVIEW_TTL_SECS,
            "provider": "kilo",
            "group": sess.group,
            "account_id": suggested_account_id,
            "suggested_account_id": suggested_account_id,
            "max_concurrency": sess.max_concurrency,
            "can_commit": can_commit,
            "commit_block_reason": commit_block_reason,
            "proxy": redacted_proxy,
            "egress": egress_summary,
            "egress_from_pool": egress_from_pool,
            "byok_model_count": byok_model_count,
            "has_gpt_6_3_astra": has_gpt_6_3_astra,
            "byok_models": byok_public_ids,
            "credentials": credentials_json,
        }))
        .into_response();
    }

    let final_account_id = suggested_account_id;

    let extra_json = match serde_json::to_string(&extra_map) {
        Ok(s) => s,
        Err(e) => {
            lease_guard.release_now("kilo_create_ser_err").await;
            return internal_error(e);
        }
    };

    match st.store.create_account_atomic(
        &final_account_id,
        &sess.group,
        "kilo",
        sess.max_concurrency,
        false,
        &extra_json,
    ) {
        Ok(CreateAccountOutcome::Created) => {
            // 新租约已正式落库归属该账号，解除取消回滚守卫。
            let _ = lease_guard.take();
            poke_workers_sync(&st).await;
            let account_view = match st.store.get_account(&final_account_id) {
                Ok(Some(row)) => redacted_view(row, None),
                _ => serde_json::json!({ "account_id": final_account_id }),
            };
            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "status": "approved",
                    "reauth": false,
                    "account": account_view,
                    "byok_model_count": byok_model_count,
                    "has_gpt_6_3_astra": has_gpt_6_3_astra,
                    "byok_models": byok_public_ids,
                })),
            )
                .into_response()
        }
        Ok(CreateAccountOutcome::AlreadyExists) => {
            lease_guard.release_now("kilo_create_conflict").await;
            api_error_terminal(
                StatusCode::CONFLICT,
                &format!("account_id `{final_account_id}` 已存在"),
            )
        }
        Ok(_) => {
            lease_guard.release_now("kilo_create_rejected").await;
            api_error_terminal(StatusCode::CONFLICT, "创建 kilo 账号被拒绝")
        }
        Err(e) => {
            lease_guard.release_now("kilo_create_db_err").await;
            internal_error(e)
        }
    }
}

/// `POST /kilo/device-auth/commit` —— 将预览中的 Kilo RT + DPoP 凭据正式落库入池 + `/sync`。
/// 参数错误或 `account_id` 冲突时保留预览会话与暂持代理租约，允许改名重试且不丢失刚刷出的凭据。
async fn commit_device_auth(
    State(st): State<AdminState>,
    Json(body): Json<CommitDeviceAuthBody>,
) -> axum::response::Response {
    let token = body.commit_token.trim().to_owned();
    if token.is_empty() || token.chars().any(|c| c.is_control()) {
        return api_error(StatusCode::BAD_REQUEST, "commit_token 为空或包含非法控制字符");
    }
    let (taken, swept) = take_preview_with_evicted(&st, &token);
    spawn_release_abandoned_leases(&st, swept, "kilo_preview_expired");
    let Some(mut preview) = taken else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "预览会话已过期或已处理（超过 10 分钟或已提交/放弃），请重新发起授权",
        );
    };
    // 立即将暂持租约纳入取消安全守卫，覆盖整个 commit 流程（含 rebind 网络 I/O），
    // 任意客户端断连/Drop 均可靠释放，绝不泄漏租约；可重试冲突路径则显式交还 preview 重新入表。
    let mut lease_guard = LeaseRollbackGuard::new(
        st.clone(),
        preview.acquired_lease.take(),
        "kilo_commit_cancelled",
    );
    let restore_preview = |st: &AdminState,
                           token: String,
                           mut preview: PendingKiloPreview,
                           lease_guard: &mut LeaseRollbackGuard| {
        preview.acquired_lease = lease_guard.take();
        reinsert_preview(st, token, preview);
    };

    if !preview.can_commit {
        let reason = preview
            .commit_block_reason
            .clone()
            .unwrap_or_else(|| "当前预览会话不支持直接上号".to_owned());
        restore_preview(&st, token, preview, &mut lease_guard);
        return api_error(StatusCode::BAD_REQUEST, &reason);
    }

    let final_account_id = body
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| preview.account_id.clone())
        .unwrap_or_else(|| preview.suggested_account_id.clone());
    if let Err(msg) = validate_account_id(&final_account_id) {
        restore_preview(&st, token, preview, &mut lease_guard);
        return api_error(StatusCode::BAD_REQUEST, msg);
    }

    let final_concurrency = body.max_concurrency.unwrap_or(preview.max_concurrency);
    if !(1..=MAX_KILO_CONCURRENCY).contains(&final_concurrency) {
        restore_preview(&st, token, preview, &mut lease_guard);
        return api_error(
            StatusCode::BAD_REQUEST,
            &format!("max_concurrency 须在 1–{MAX_KILO_CONCURRENCY} 之间"),
        );
    }

    let final_group = body
        .group
        .as_deref()
        .map(str::trim)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| preview.group.clone());
    if let Err(resp) = require_real_group(&st, &final_group) {
        restore_preview(&st, token, preview, &mut lease_guard);
        return resp;
    }

    match st.store.get_account(&final_account_id) {
        Ok(Some(_)) => {
            restore_preview(&st, token, preview, &mut lease_guard);
            return api_error(
                StatusCode::CONFLICT,
                "account_id 已存在，请修改账号 ID 后重试（凭据预览已保留）",
            );
        }
        Ok(None) => {}
        Err(e) => {
            restore_preview(&st, token, preview, &mut lease_guard);
            return internal_error(e);
        }
    }

    // 代理池租约归属对齐：若 start 时未填 account_id 或提交时改名，在同一 proxy_id 上原位重绑租约并核验同节点同 host:port。
    let needs_lease_rebind = lease_guard
        .as_ref()
        .is_some_and(|acq| acq.account_id.as_deref() != Some(final_account_id.as_str()));
    if needs_lease_rebind {
        let Some(client) = st.egress_pool.as_ref() else {
            restore_preview(&st, token, preview, &mut lease_guard);
            return api_error(
                StatusCode::BAD_GATEWAY,
                "外部代理池客户端不可用，无法同步租约账号归属，请稍后重试",
            );
        };
        let old_acq = lease_guard.as_ref().unwrap().clone();
        if let Err(err) = client.release_lease(&old_acq.lease_id).await {
            restore_preview(&st, token, preview, &mut lease_guard);
            return err.into_api_response();
        }
        // 旧租约已确认释放，先从 guard 取出避免取消时重复释放旧 lease_id。
        let _ = lease_guard.take();
        let protocol = super::egress_pool::required_proxy_protocol("kilo");
        match client
            .acquire_permanent_direct(
                "kilo",
                Some(&final_account_id),
                Some(&old_acq.proxy_id),
                protocol,
                Some(&st.store),
            )
            .await
        {
            Ok(new_acq) => {
                // 立即纳入取消安全守卫，防止 `!same_node` 释放期间断连泄漏新租约。
                let new_proxy_url = new_acq.proxy_url.clone();
                let new_proxy_id = new_acq.proxy_id.clone();
                let new_hp = super::egress_pool::proxy_url_host_port(&new_proxy_url);
                let old_hp = super::egress_pool::proxy_url_host_port(&old_acq.proxy_url);
                let same_node = new_proxy_id == old_acq.proxy_id
                    && new_hp.is_some()
                    && new_hp == old_hp
                    && gw_kilo::transport::validate_proxy_url(&new_proxy_url).is_ok();
                lease_guard.set(new_acq);
                if !same_node {
                    lease_guard.release_now("kilo_commit_rebind_mismatch").await;
                    preview.can_commit = false;
                    preview.commit_block_reason = Some(
                        "原代理池节点重绑账号 ID 后出口发生变化，已拒绝上号以保证同 IP 约束；您仍可复制上方 RT + DPoP 凭据"
                            .to_owned(),
                    );
                    restore_preview(&st, token, preview, &mut lease_guard);
                    return api_error(
                        StatusCode::CONFLICT,
                        "原代理池节点重绑账号 ID 后出口发生变化，已拒绝上号（凭据预览已保留）",
                    );
                }
                if let Some(acq) = lease_guard.as_ref() {
                    acq.apply_to_extra(&mut preview.extra_map, false, false);
                }
                preview.proxy_url = Some(new_proxy_url);
            }
            Err(err) => {
                preview.can_commit = false;
                preview.commit_block_reason = Some(format!(
                    "原代理池节点重绑账号 ID 失败（{}），无法保证与换码同一出口；您仍可复制上方 RT + DPoP 凭据",
                    err.message()
                ));
                restore_preview(&st, token, preview, &mut lease_guard);
                return api_error(
                    StatusCode::CONFLICT,
                    &format!(
                        "原代理池节点重绑账号 ID 失败（{}），无法保证同出口上号（凭据预览已保留）",
                        err.message()
                    ),
                );
            }
        }
    }

    // 在局部副本上写入本次提交的 priority，避免并发 AlreadyExists 冲突回退 preview 时污染原预览快照。
    let mut commit_extra_map = preview.extra_map.clone();
    if let Some(pri) = body.priority {
        commit_extra_map.insert("priority".into(), serde_json::json!(pri));
    }

    let extra_json = match serde_json::to_string(&commit_extra_map) {
        Ok(s) => s,
        Err(e) => {
            restore_preview(&st, token, preview, &mut lease_guard);
            return internal_error(e);
        }
    };

    match st.store.create_account_atomic(
        &final_account_id,
        &final_group,
        "kilo",
        final_concurrency,
        false,
        &extra_json,
    ) {
        Ok(CreateAccountOutcome::Created) => {
            let _ = lease_guard.take();
            poke_workers_sync(&st).await;
            let account_view = match st.store.get_account(&final_account_id) {
                Ok(Some(row)) => redacted_view(row, None),
                _ => serde_json::json!({ "account_id": final_account_id }),
            };
            (
                StatusCode::CREATED,
                Json(serde_json::json!({
                    "status": "approved",
                    "reauth": false,
                    "account": account_view,
                    "byok_model_count": preview.byok_model_count,
                    "has_gpt_6_3_astra": preview.has_gpt_6_3_astra,
                    "byok_models": preview.byok_public_ids,
                })),
            )
                .into_response()
        }
        Ok(CreateAccountOutcome::AlreadyExists) => {
            restore_preview(&st, token, preview, &mut lease_guard);
            api_error(
                StatusCode::CONFLICT,
                &format!("account_id `{final_account_id}` 已存在，请修改账号 ID 后重试（凭据预览已保留）"),
            )
        }
        Ok(_) => {
            restore_preview(&st, token, preview, &mut lease_guard);
            api_error(StatusCode::CONFLICT, "创建 kilo 账号被拒绝")
        }
        Err(e) => {
            lease_guard.release_now("kilo_commit_db_err").await;
            internal_error(e)
        }
    }
}

/// `POST /kilo/device-auth/discard` —— 放弃待授权或待确认 RT 预览会话，立即清空内存凭据并可靠释放暂持代理池租约。
async fn discard_device_auth(
    State(st): State<AdminState>,
    Json(body): Json<DiscardDeviceAuthBody>,
) -> axum::response::Response {
    let mut discarded = false;
    let mut to_release: Vec<String> = Vec::new();

    if let Some(token) = body
        .commit_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (taken, swept) = take_preview_with_evicted(&st, token);
        to_release.extend(swept);
        if let Some(preview) = taken {
            discarded = true;
            if let Some(lease) = preview.acquired_lease {
                to_release.push(lease.lease_id);
            }
        }
    }

    if let Some(sid) = body
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let mut map = st
            .kilo_pending_sessions
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        to_release.extend(sweep_expired_locked(&mut map));
        if let Some(sess) = map.get_mut(sid) {
            discarded = true;
            if sess.in_flight {
                sess.discarded = true;
            } else if let Some(removed) = map.remove(sid) {
                if let Some(lease) = removed.acquired_lease {
                    to_release.push(lease.lease_id);
                }
            }
        }
    }

    let mut release_guard = LeaseIdsRollbackGuard::new(
        st.clone(),
        to_release,
        "kilo_device_auth_discarded_cancelled",
    );
    release_guard
        .release_all_now("kilo_device_auth_discarded")
        .await;

    Json(serde_json::json!({ "discarded": discarded })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::tests_support::{app, app_with_workers, req, TOKEN};
    use crate::admin::{admin_api_router, AdminState};
    use axum::extract::Path as AxumPath;
    use axum::routing::{delete, get, post};
    use http_body_util::BodyExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    async fn json_body(resp: axum::response::Response) -> serde_json::Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
    }

    fn b64url_no_pad(input: &[u8]) -> String {
        const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((n >> 6) & 63) as usize] as char);
            }
            if chunk.len() > 2 {
                out.push(TABLE[(n & 63) as usize] as char);
            }
        }
        out
    }

    fn make_fake_jwt(aud: &str, sub: &str, exp: i64) -> String {
        let hdr = b64url_no_pad(br#"{"alg":"EdDSA","kid":"k1","typ":"at+jwt"}"#);
        let pld_str = serde_json::json!({
            "aud": aud,
            "sub": sub,
            "exp": exp,
            "iat": exp - 600,
            "iss": "https://uts.kiloapps.io",
        })
        .to_string();
        let pld = b64url_no_pad(pld_str.as_bytes());
        let sig = b64url_no_pad(b"sig-placeholder-eddsa-bytes");
        format!("{hdr}.{pld}.{sig}")
    }

    /// 构造自签 localhost/127.0.0.1 TLS 服务端配置 + 对应 RootCertStore（走真实 Bun 1.4.4 TLS 握手）。
    fn make_loopback_tls() -> (
        Arc<rustls_aws::ServerConfig>,
        rustls_aws::RootCertStore,
    ) {
        let ck = rcgen::generate_simple_self_signed(vec![
            "127.0.0.1".to_owned(),
            "localhost".to_owned(),
        ])
        .unwrap();
        let cert_der = rustls_aws::pki_types::CertificateDer::from(ck.cert.der().to_vec());
        let key_der =
            rustls_aws::pki_types::PrivateKeyDer::try_from(ck.signing_key.serialize_der()).unwrap();
        let mut roots = rustls_aws::RootCertStore::empty();
        roots.add(cert_der.clone()).unwrap();
        let mut srv_cfg = rustls_aws::ServerConfig::builder_with_provider(Arc::new(
            rustls_aws::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
        srv_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        (Arc::new(srv_cfg), roots)
    }

    /// 最小 HTTP/1.1 HTTPS Mock 服务器：覆盖 UTS `/device_authorization` + `/token`、`/api/profile`、`/api/v1/models`。
    async fn spawn_mock_kilo_https(
        byok_enabled: bool,
        pending_polls_before_approve: usize,
    ) -> (String, rustls_aws::RootCertStore, Arc<AtomicUsize>) {
        let (srv_cfg, roots) = make_loopback_tls();
        let acceptor = tokio_rustls_aws::TlsAcceptor::from(srv_cfg);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let poll_count = Arc::new(AtomicUsize::new(0));
        let poll_count_srv = Arc::clone(&poll_count);

        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let poll_count = Arc::clone(&poll_count_srv);
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = vec![0u8; 64 * 1024];
                    let mut filled = 0usize;
                    let head_end;
                    loop {
                        let n = match tls.read(&mut buf[filled..]).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        filled += n;
                        if let Some(pos) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
                            head_end = pos + 4;
                            break;
                        }
                        if filled == buf.len() {
                            return;
                        }
                    }
                    let head_str = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                    let content_len: usize = head_str
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while filled < head_end + content_len {
                        let n = match tls.read(&mut buf[filled..]).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        filled += n;
                    }
                    let body = String::from_utf8_lossy(
                        &buf[head_end..(head_end + content_len).min(filled)],
                    )
                    .into_owned();
                    let req_line = head_str.lines().next().unwrap_or("");
                    let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                    let has_dpop = head_str
                        .lines()
                        .any(|l| l.to_ascii_lowercase().starts_with("dpop:"));

                    let (status, resp_json) = if path == "/device_authorization" {
                        (
                            200,
                            serde_json::json!({
                                "device_code": "kilo_dev_secret_code_1234567890",
                                "user_code": "ABCD-1234",
                                "verification_uri": "https://uts.kiloapps.io/device",
                                "verification_uri_complete": "https://uts.kiloapps.io/device?user_code=ABCD-1234",
                                "expires_in": 600,
                                "interval": 5
                            }),
                        )
                    } else if path == "/token" {
                        if !has_dpop {
                            (400, serde_json::json!({"error": "invalid_dpop_proof"}))
                        } else if body.contains("device_code") {
                            let n = poll_count.fetch_add(1, Ordering::SeqCst);
                            if n < pending_polls_before_approve {
                                (
                                    400,
                                    serde_json::json!({
                                        "error": "authorization_pending",
                                        "error_description": "the user has not approved the device yet"
                                    }),
                                )
                            } else {
                                let exp = now_unix() + 600;
                                (
                                    200,
                                    serde_json::json!({
                                        "access_token": make_fake_jwt("kilo-api", "user_sub_42", exp),
                                        "token_type": "Bearer",
                                        "expires_in": 600,
                                        "scope": "kilo-api:profile.read",
                                        "refresh_token": format!("kilo_rt_mock_secret_token_{n}"),
                                        "refresh_token_expires_in": 2591999
                                    }),
                                )
                            }
                        } else {
                            let exp = now_unix() + 600;
                            (
                                200,
                                serde_json::json!({
                                    "access_token": make_fake_jwt("kilo-gateway", "user_sub_42", exp),
                                    "token_type": "Bearer",
                                    "expires_in": 600,
                                    "scope": "kilo-gateway:inference"
                                }),
                            )
                        }
                    } else if path.starts_with("/api/profile") {
                        (
                            200,
                            serde_json::json!({
                                "user": { "id": "u_42", "email": "astra.dev@example.com", "name": "Astra" },
                                "hasPersonalAccount": true,
                                "clientContext": { "status": "ok", "organizations": [], "lockedOrganizationId": null }
                            }),
                        )
                    } else if path == "/api/v1/models" {
                        let models = if byok_enabled {
                            serde_json::json!({
                                "data": [
                                    {
                                        "id": "openai/gpt-6.3-astra",
                                        "name": "OpenAI: GPT-6.3 Astra",
                                        "context_length": 1050000,
                                        "top_provider": { "max_completion_tokens": 128000 },
                                        "supported_parameters": ["reasoning", "tools"],
                                        "architecture": { "input_modalities": ["text", "image", "pdf"], "output_modalities": ["text"] },
                                        "opencode": { "ai_sdk_provider": "openai", "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high", "xhigh", "max"]}] },
                                        "hasUserByokAvailable": true
                                    },
                                    {
                                        "id": "openai/gpt-6.3-astra-fast",
                                        "name": "OpenAI: GPT-6.3 Astra Fast",
                                        "context_length": 1050000,
                                        "top_provider": { "max_completion_tokens": 128000 },
                                        "supported_parameters": ["temperature", "tools"],
                                        "architecture": { "input_modalities": ["text"], "output_modalities": ["text"] },
                                        "opencode": { "ai_sdk_provider": "openai" },
                                        "hasUserByokAvailable": false
                                    }
                                ]
                            })
                        } else {
                            serde_json::json!({
                                "data": [
                                    {
                                        "id": "openai/gpt-6.3-astra",
                                        "name": "OpenAI: GPT-6.3 Astra",
                                        "opencode": { "ai_sdk_provider": "openai" },
                                        "hasUserByokAvailable": false
                                    }
                                ]
                            })
                        };
                        (200, models)
                    } else {
                        (404, serde_json::json!({"error": "not_found"}))
                    };

                    let payload = resp_json.to_string();
                    let status_text = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        _ => "Not Found",
                    };
                    let raw = format!(
                        "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = tls.write_all(raw.as_bytes()).await;
                    let _ = tls.shutdown().await;
                });
            }
        });

        (format!("https://127.0.0.1:{}", addr.port()), roots, poll_count)
    }

    /// 最小 HTTP CONNECT 代理，用于验证 gw-egress 租约释放测试时流量真实经由租约代理转发。
    async fn spawn_loopback_connect_proxy() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connects = Arc::new(AtomicUsize::new(0));
        let connects_srv = Arc::clone(&connects);
        tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    break;
                };
                let connects = Arc::clone(&connects_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let mut n = 0;
                    loop {
                        let r = match client.read(&mut buf[n..]).await {
                            Ok(0) | Err(_) => return,
                            Ok(r) => r,
                        };
                        n += r;
                        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_owned();
                    connects.fetch_add(1, Ordering::SeqCst);
                    let Ok(mut upstream) = tokio::net::TcpStream::connect(&target).await else {
                        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                        return;
                    };
                    let _ = client
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await;
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), connects)
    }

    #[tokio::test]
    async fn device_auth_start_rejects_direct_without_allow_direct_and_conflicts() {
        let (router, store) = app();
        store.create_group("KILO", "", "").unwrap();

        // 未指定代理且未传 allow_direct: true -> 400 fail-closed
        let resp = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(r#"{"group":"KILO"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 同时传 proxy 与 egress -> 400
        let resp = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(r#"{"group":"KILO","proxy":"http://127.0.0.1:8080","egress":"pool:auto"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 不存在的分组 -> 400
        let resp = router
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(r#"{"group":"NO_SUCH_GROUP","allow_direct":true}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn device_auth_full_loopback_https_flow_pending_approved_reauth_and_redaction() {
        let (base_url, roots, _polls) = spawn_mock_kilo_https(true, 1).await;
        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_group("KILO", "", "").unwrap();
        let st = AdminState::new(
            Arc::new(TOKEN.to_owned()),
            store.clone(),
            vec![],
            gw_core::config::SystemConfig::default(),
        )
        .with_kilo_admin_config(KiloAdminConfig {
            uts_base_url: base_url.clone(),
            models_url: format!("{base_url}/api/v1/models"),
            profile_url: format!("{base_url}/api/profile"),
            tls_roots_override: Some(roots.clone()),
        });
        let router = admin_api_router(st);

        // 1. Start
        let start_resp = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(r#"{"group":"KILO","allow_direct":true,"max_concurrency":4,"priority":10}"#),
            ))
            .await
            .unwrap();
        assert_eq!(start_resp.status(), StatusCode::OK);
        let start_json = json_body(start_resp).await;
        let session_id = start_json["session_id"].as_str().unwrap().to_owned();
        assert_eq!(start_json["user_code"], "ABCD-1234");
        assert!(start_json.get("device_code").is_none(), "device_code 绝不得暴露给管理端");

        // 2. First poll -> authorization_pending
        let poll1 = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": session_id}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(poll1.status(), StatusCode::OK);
        assert_eq!(json_body(poll1).await["status"], "pending");

        // 3. Second poll -> approved + BYOK verified + 201 Created + secret redacted
        let poll2 = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": session_id}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(poll2.status(), StatusCode::CREATED);
        let approved = json_body(poll2).await;
        assert_eq!(approved["status"], "approved");
        assert_eq!(approved["byok_model_count"], 1);
        assert_eq!(approved["has_gpt_6_3_astra"], true);
        let created_id = approved["account"]["account_id"].as_str().unwrap().to_owned();
        assert_eq!(created_id, "kilo-astra.dev");
        let view_rt = approved["account"]["extra"]["refresh_token"].as_str().unwrap();
        assert!(view_rt.starts_with("***"), "响应必须脱敏 refresh_token: {view_rt}");
        assert!(approved["account"]["extra"]["dpop_key"]
            .as_str()
            .unwrap()
            .starts_with("***"));

        // 校验 DB 真实落库字段：gateway AT（非 kilo-api）、有效 ES256 DPoP key、UUID machine_id
        let row = store.get_account(&created_id).unwrap().unwrap();
        assert_eq!(row.provider, "kilo");
        assert_eq!(row.group_name, "KILO");
        assert_eq!(row.max_concurrency, 4);
        let stored_extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        let orig_machine_id = stored_extra["machine_id"].as_str().unwrap().to_owned();
        assert!(uuid::Uuid::parse_str(&orig_machine_id).is_ok());
        assert!(DpopKey::from_pkcs8_b64(stored_extra["dpop_key"].as_str().unwrap()).is_ok());
        let parsed_at =
            gw_kilo::auth::inspect_access_jwt(stored_extra["access_token"].as_str().unwrap())
                .unwrap();
        assert_eq!(parsed_at.aud.as_deref(), Some("kilo-gateway"));
        let orig_rt = stored_extra["refresh_token"].as_str().unwrap().to_owned();

        // 4. Reauth: 保留 machine_id，原位更新 refresh_token 与 dpop_key
        let re_start = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(
                    &serde_json::json!({
                        "account_id": created_id,
                        "reauth": true,
                        "allow_direct": true
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(re_start.status(), StatusCode::OK);
        let re_sid = json_body(re_start).await["session_id"].as_str().unwrap().to_owned();
        let re_poll = router
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": re_sid}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(re_poll.status(), StatusCode::OK);
        let re_json = json_body(re_poll).await;
        assert_eq!(re_json["reauth"], true);
        let row2 = store.get_account(&created_id).unwrap().unwrap();
        let stored2: serde_json::Value = serde_json::from_str(&row2.extra).unwrap();
        assert_eq!(
            stored2["machine_id"].as_str().unwrap(),
            orig_machine_id,
            "reauth 必须保留既有 machine_id"
        );
        assert_ne!(stored2["refresh_token"].as_str().unwrap(), orig_rt);
    }

    #[tokio::test]
    async fn device_auth_rejects_zero_byok_account_fail_closed_and_releases_egress_lease() {
        let (base_url, roots, _polls) = spawn_mock_kilo_https(false, 0).await;
        let (proxy_url, proxy_connects) = spawn_loopback_connect_proxy().await;
        let released: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let released_srv = Arc::clone(&released);
        let proxy_url_for_egress = proxy_url.clone();

        let egress_router = Router::new()
            .route(
                "/api/v1/leases/acquire",
                post(move || {
                    let proxy_url = proxy_url_for_egress.clone();
                    async move {
                        let parsed = reqwest::Url::parse(&proxy_url).unwrap();
                        Json(serde_json::json!({
                            "lease": {
                                "id": "lease-kilo-zero-byok-1",
                                "proxy_id": "p-kilo-jp1",
                                "consumer": "caio",
                                "provider": "kilo",
                                "account_id": null,
                                "exclusivity": "exclusive_per_provider",
                                "status": "active",
                                "created_at": "2026-12-21T00:00:00Z",
                                "renewed_at": "2026-12-21T00:00:00Z"
                            },
                            "proxy": {
                                "id": "p-kilo-jp1",
                                "host": "127.0.0.1",
                                "port": parsed.port().unwrap(),
                                "has_auth": false,
                                "redacted_url": proxy_url,
                                "declared_protocol": "http",
                                "supported_protocols": ["http"],
                                "preferred_protocol": "http",
                                "status": "healthy",
                                "exit_ip": "127.0.0.1",
                                "ip_type": "residential",
                                "stability": "static",
                                "anonymity": "elite",
                                "confidence": "high",
                                "max_leases": 1,
                                "geo": { "country_code": "JP", "city": "Tokyo", "iana_timezone": "Asia/Tokyo" }
                            },
                            "mode": "direct",
                            "proxy_url": proxy_url,
                            "geo": { "country_code": "JP", "city": "Tokyo", "iana_timezone": "Asia/Tokyo" }
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/leases/{id}",
                delete(move |AxumPath(id): AxumPath<String>| {
                    let released = Arc::clone(&released_srv);
                    async move {
                        released.lock().unwrap().push(id);
                        StatusCode::NO_CONTENT
                    }
                }),
            );
        let egress_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let egress_addr = egress_listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(egress_listener, egress_router).await.unwrap();
        });

        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_group("KILO", "", "").unwrap();
        let mut ecfg = gw_core::config::EgressServiceConfig::default();
        ecfg.url = format!("http://{egress_addr}");
        ecfg.token = "test-egress-token".into();
        ecfg.consumer = "caio".into();
        let egress_client = crate::admin::egress_pool::EgressPoolClient::from_config(&ecfg);
        let st = AdminState::new(
            Arc::new(TOKEN.to_owned()),
            store.clone(),
            vec![],
            gw_core::config::SystemConfig::default(),
        )
        .with_egress_pool(egress_client)
        .with_kilo_admin_config(KiloAdminConfig {
            uts_base_url: base_url.clone(),
            models_url: format!("{base_url}/api/v1/models"),
            profile_url: format!("{base_url}/api/profile"),
            tls_roots_override: Some(roots),
        });
        let router = admin_api_router(st);

        let start_resp = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(r#"{"group":"KILO","egress":"pool:p-kilo-jp1"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(start_resp.status(), StatusCode::OK);
        let sid = json_body(start_resp).await["session_id"].as_str().unwrap().to_owned();

        let poll_resp = router
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": sid}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(poll_resp.status(), StatusCode::BAD_REQUEST);
        let err_json = json_body(poll_resp).await;
        assert!(
            err_json["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("BYOK"),
            "0 BYOK 拒收消息应明确指出 BYOK: {err_json}"
        );
        assert!(store.list_accounts().unwrap().is_empty(), "0 BYOK 账号绝不能落库");
        assert!(
            proxy_connects.load(Ordering::SeqCst) >= 3,
            "start/token/models 必须全程经由租约代理转发"
        );
        assert_eq!(
            released.lock().unwrap().as_slice(),
            &["lease-kilo-zero-byok-1".to_owned()],
            "0 BYOK 拒收后必须立即释放 gw-egress 永久租约"
        );
    }

    #[tokio::test]
    async fn admin_settings_and_accounts_validate_kilo_fields() {
        let (router, store) = app();
        store.create_group("KILO", "", "").unwrap();

        // 1. Settings: kilo_prompt_rewrites + kilo_max_output_tokens + env_normalize_providers=["kilo"]
        let bad_re = router
            .clone()
            .oneshot(req(
                "PUT",
                "/settings",
                Some(r#"{"kilo_prompt_rewrites":[{"name":"bad","pattern":"(unclosed","replace":""}]}"#),
            ))
            .await
            .unwrap();
        assert_eq!(bad_re.status(), StatusCode::BAD_REQUEST);
        assert!(json_body(bad_re).await["error"]["message"]
            .as_str()
            .unwrap()
            .contains("kilo_prompt_rewrites"));

        let bad_cap = router
            .clone()
            .oneshot(req("PUT", "/settings", Some(r#"{"kilo_max_output_tokens":200000}"#)))
            .await
            .unwrap();
        assert_eq!(bad_cap.status(), StatusCode::BAD_REQUEST);

        let ok_put = router
            .clone()
            .oneshot(req(
                "PUT",
                "/settings",
                Some(r#"{"kilo_prompt_rewrites":"off","kilo_max_output_tokens":64000,"env_normalize_providers":["kilo"]}"#),
            ))
            .await
            .unwrap();
        assert_eq!(ok_put.status(), StatusCode::OK);
        let eff = json_body(ok_put).await;
        assert_eq!(eff["kilo_prompt_rewrites"], "off");
        assert_eq!(eff["kilo_max_output_tokens"], 64000);
        assert_eq!(eff["env_normalize_providers"], serde_json::json!(["kilo"]));

        // 清空 kilo_max_output_tokens -> 回落默认 32000
        let reset_cap = router
            .clone()
            .oneshot(req("PUT", "/settings", Some(r#"{"kilo_max_output_tokens":null}"#)))
            .await
            .unwrap();
        assert_eq!(reset_cap.status(), StatusCode::OK);
        assert_eq!(json_body(reset_cap).await["kilo_max_output_tokens"], 32000);

        // 2. Accounts: POST /accounts & PATCH /accounts/{id} for provider="kilo"
        let (valid_dpop_b64, _) = DpopKey::generate().unwrap();
        let bad_create = router
            .clone()
            .oneshot(req(
                "POST",
                "/accounts",
                Some(r#"{"account_id":"k1","group":"KILO","provider":"kilo","extra":{"refresh_token":"kilo_rt_1","dpop_key":"not-valid-pkcs8"}}"#),
            ))
            .await
            .unwrap();
        assert_eq!(bad_create.status(), StatusCode::BAD_REQUEST);

        let ok_create = router
            .clone()
            .oneshot(req(
                "POST",
                "/accounts",
                Some(
                    &serde_json::json!({
                        "account_id": "k1",
                        "group": "KILO",
                        "provider": "kilo",
                        "extra": {
                            "refresh_token": "kilo_rt_valid_12345",
                            "dpop_key": valid_dpop_b64,
                            "proxy": "http://127.0.0.1:8080"
                        }
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(ok_create.status(), StatusCode::CREATED);

        // PATCH 企图静默清空 dpop_key -> 400 拒绝
        let bad_patch = router
            .clone()
            .oneshot(req(
                "PATCH",
                "/accounts/k1",
                Some(r#"{"extra":{"dpop_key":""},"extra_merge":true}"#),
            ))
            .await
            .unwrap();
        assert_eq!(bad_patch.status(), StatusCode::BAD_REQUEST);

        // PATCH 传掩码占位 *** -> 保留既有 dpop_key，成功
        let ok_patch = router
            .oneshot(req(
                "PATCH",
                "/accounts/k1",
                Some(r#"{"extra":{"dpop_key":"***"},"extra_merge":true}"#),
            ))
            .await
            .unwrap();
        assert_eq!(ok_patch.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn admin_guard_kilo_status_and_cas_reset_fanout() {
        let seen_seq: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
        let seen_seq_srv = Arc::clone(&seen_seq);
        let fake_worker = Router::new()
            .route(
                "/settings-sync",
                get(|| async {
                    Json(serde_json::json!({
                        "provider": "kilo",
                        "control_routes_enabled": true,
                        "kilo_guard": { "tripped": true, "seq": 9, "reason": "contract_drift" }
                    }))
                }),
            )
            .route(
                "/guard/kilo/reset",
                post(move |Json(body): Json<serde_json::Value>| {
                    let seen = Arc::clone(&seen_seq_srv);
                    async move {
                        *seen.lock().unwrap() = body.get("expected_seq").and_then(|v| v.as_u64());
                        Json(serde_json::json!({"reset": true, "seq": 10}))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, fake_worker).await.unwrap();
        });

        let wcfg = gw_core::config::WorkerConfig {
            instance: 7,
            listen: addr.to_string(),
            account_group: "KILO".into(),
            egress: gw_core::config::EgressConfig::Direct,
        };
        let (router, _store) = app_with_workers(vec![wcfg]);

        let status_resp = router
            .clone()
            .oneshot(req("GET", "/guard/kilo", None))
            .await
            .unwrap();
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_json = json_body(status_resp).await;
        assert_eq!(status_json["scope"], "kilo");
        assert_eq!(status_json["tripped"], true);
        assert_eq!(status_json["workers"].as_array().unwrap().len(), 1);

        let reset_resp = router
            .oneshot(req("POST", "/guard/kilo/reset", None))
            .await
            .unwrap();
        assert_eq!(reset_resp.status(), StatusCode::OK);
        assert_eq!(json_body(reset_resp).await["reset"], true);
        assert_eq!(*seen_seq.lock().unwrap(), Some(9));
    }

    #[tokio::test]
    async fn patch_rejects_whitespace_sentinel_short_rt_and_rebalance_protects_kilo() {
        let (router, store) = app();
        store.create_group("KILO", "", "").unwrap();
        let (valid_dpop_b64, _) = DpopKey::generate().unwrap();

        // 1. 短 RT (<16) 新建拒绝
        let short_rt = router
            .clone()
            .oneshot(req(
                "POST",
                "/accounts",
                Some(
                    &serde_json::json!({
                        "account_id": "k-short",
                        "group": "KILO",
                        "provider": "kilo",
                        "extra": { "refresh_token": "short_rt", "dpop_key": valid_dpop_b64 }
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(short_rt.status(), StatusCode::BAD_REQUEST);

        // 2. 合法建号（含静态代理）
        let ok_create = router
            .clone()
            .oneshot(req(
                "POST",
                "/accounts",
                Some(
                    &serde_json::json!({
                        "account_id": "k-protect",
                        "group": "KILO",
                        "provider": "kilo",
                        "extra": {
                            "refresh_token": "kilo_rt_valid_1234567890",
                            "dpop_key": valid_dpop_b64,
                            "proxy": "http://127.0.0.1:9001"
                        }
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(ok_create.status(), StatusCode::CREATED);

        // 3. 带前导空白的 " ***garbage" 绝不能绕过校验覆写 SQLite 中的 dpop_key
        let bad_ws_sentinel = router
            .clone()
            .oneshot(req(
                "PATCH",
                "/accounts/k-protect",
                Some(r#"{"extra":{"dpop_key":" ***garbage"},"extra_merge":true}"#),
            ))
            .await
            .unwrap();
        assert_eq!(bad_ws_sentinel.status(), StatusCode::BAD_REQUEST);
        let row = store.get_account("k-protect").unwrap().unwrap();
        let ex: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(ex["dpop_key"].as_str().unwrap(), valid_dpop_b64);

        // 4. rebalance-egress (only_unassigned=false) 绝不能静默切换静态代理 kilo 账号的出口 IP
        store
            .upsert_settings(r#"{"egress_pool":["http://127.0.0.1:9999"]}"#)
            .unwrap();
        let reb = router
            .oneshot(req(
                "POST",
                "/accounts/rebalance-egress",
                Some(r#"{"only_unassigned":false,"confirm_reassign_all":true}"#),
            ))
            .await
            .unwrap();
        assert_eq!(reb.status(), StatusCode::OK);
        let row_after = store.get_account("k-protect").unwrap().unwrap();
        let ex_after: serde_json::Value = serde_json::from_str(&row_after.extra).unwrap();
        assert_eq!(
            ex_after["proxy"].as_str().unwrap(),
            "http://127.0.0.1:9001",
            "全量重均衡不得切换 Kilo 账号绑定出口"
        );
    }

    #[tokio::test]
    async fn locally_expired_device_session_returns_410_gone() {
        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        let st = AdminState::new(
            Arc::new(TOKEN.to_owned()),
            store,
            vec![],
            gw_core::config::SystemConfig::default(),
        );
        let (dpop_b64, _) = DpopKey::generate().unwrap();
        let sid = format!("expired-test-{}", uuid::Uuid::new_v4());
        {
            let mut map = st
                .kilo_pending_sessions
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.insert(
                sid.clone(),
                PendingKiloDeviceSession {
                    device_code: "dev_expired".into(),
                    dpop_key_b64: dpop_b64,
                    machine_id: uuid::Uuid::new_v4().to_string(),
                    proxy_url: None,
                    acquired_lease: None,
                    egress_explicitly_changed: false,
                    expected_created_at: None,
                    expected_primary_lease_id: None,
                    expected_gp_lease_id: None,
                    expected_existing_proxy: None,
                    existing_org: None,
                    transport_pool: Arc::new(AccountTransportPool::new()),
                    account_id: None,
                    group: String::new(),
                    max_concurrency: 2,
                    priority: None,
                    reauth: false,
                    linked_codex_account_id: None,
                    linked_gpt_email: None,
                    linked_gpt_plan: None,
                    linked_gpt_note: None,
                    interval: 5,
                    created_at: Instant::now() - Duration::from_secs(120),
                    expires_at: Instant::now() - Duration::from_secs(1),
                    in_flight: false,
                    finalizing: false,
                    discarded: false,
                },
            );
        }
        let router = admin_api_router(st);
        let resp = router
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": sid}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::GONE);
        assert_eq!(json_body(resp).await["status"], "expired");
    }

    #[tokio::test]
    async fn reauth_switching_leased_kilo_to_direct_clears_lease_and_releases_after_sync() {
        let (base_url, roots, _polls) = spawn_mock_kilo_https(true, 0).await;
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sync = Arc::clone(&events);
        let events_rel = Arc::clone(&events);

        let fake_worker = Router::new().route(
            "/sync",
            post(move || {
                let ev = Arc::clone(&events_sync);
                async move {
                    ev.lock().unwrap().push("sync".into());
                    Json(serde_json::json!({"ok": true}))
                }
            }),
        );
        let w_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let w_addr = w_listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(w_listener, fake_worker).await.unwrap();
        });

        let egress_router = Router::new().route(
            "/api/v1/leases/{id}",
            delete(move |AxumPath(id): AxumPath<String>| {
                let ev = Arc::clone(&events_rel);
                async move {
                    ev.lock().unwrap().push(format!("release:{id}"));
                    StatusCode::NO_CONTENT
                }
            }),
        );
        let e_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let e_addr = e_listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(e_listener, egress_router).await.unwrap();
        });

        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_group("KILO", "", "").unwrap();
        let (old_dpop, _) = DpopKey::generate().unwrap();
        let orig_mid = uuid::Uuid::new_v4().to_string();
        store
            .create_account_atomic(
                "kilo-leased",
                "KILO",
                "kilo",
                2,
                false,
                &serde_json::json!({
                    "refresh_token": "kilo_rt_old_leased_123456",
                    "dpop_key": old_dpop,
                    "machine_id": orig_mid,
                    "organization_id": "org_stale_1",
                    "proxy": "http://198.51.100.10:8080",
                    "egress_lease_id": "lease-old-kilo-1",
                    "egress_proxy_id": "p-old-1",
                    "egress_geo": {"country_code": "US"}
                })
                .to_string(),
            )
            .unwrap();

        let mut ecfg = gw_core::config::EgressServiceConfig::default();
        ecfg.url = format!("http://{e_addr}");
        ecfg.token = "tok".into();
        ecfg.consumer = "caio".into();
        let wcfg = gw_core::config::WorkerConfig {
            instance: 7,
            listen: w_addr.to_string(),
            account_group: "KILO".into(),
            egress: gw_core::config::EgressConfig::Direct,
        };
        let st = AdminState::new(
            Arc::new(TOKEN.to_owned()),
            store.clone(),
            vec![wcfg],
            gw_core::config::SystemConfig::default(),
        )
        .with_egress_pool(crate::admin::egress_pool::EgressPoolClient::from_config(&ecfg))
        .with_kilo_admin_config(KiloAdminConfig {
            uts_base_url: base_url.clone(),
            models_url: format!("{base_url}/api/v1/models"),
            profile_url: format!("{base_url}/api/profile"),
            tls_roots_override: Some(roots),
        });
        let router = admin_api_router(st);

        let start = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(r#"{"account_id":"kilo-leased","reauth":true,"egress":"direct","allow_direct":true}"#),
            ))
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);
        let sid = json_body(start).await["session_id"].as_str().unwrap().to_owned();

        let poll = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": sid}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(poll.status(), StatusCode::OK);
        let poll_json = json_body(poll).await;

        let row = store.get_account("kilo-leased").unwrap().unwrap();
        let ex: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        let ex_obj = ex.as_object().unwrap();
        assert_eq!(ex["machine_id"].as_str().unwrap(), orig_mid);
        assert!(ex["proxy"].is_null(), "切回 direct 后必须清除旧 proxy: {ex}");
        assert!(
            !ex_obj.contains_key("egress_lease_id")
                && !ex_obj.contains_key("egress_proxy_id")
                && !ex_obj.contains_key("egress_geo"),
            "切回 direct 后必须物理移除服务端租约键而非残留 null: {ex}"
        );
        assert!(ex["organization_id"].is_null(), "Profile 无组织锁定时应清除旧 organization_id: {ex}");
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &["sync".to_owned(), "release:lease-old-kilo-1".to_owned()],
            "必须先 /sync worker 再释放旧 gw-egress 租约"
        );

        // 紧接着按前端习惯回传脱敏后的 account.extra 执行 PATCH，确认不会因残留 null 租约键报 400
        let echoed_extra = poll_json["account"]["extra"].clone();
        let followup_patch = router
            .oneshot(req(
                "PATCH",
                "/accounts/kilo-leased",
                Some(
                    &serde_json::json!({
                        "max_concurrency": 3,
                        "extra": echoed_extra,
                        "extra_merge": false
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(
            followup_patch.status(),
            StatusCode::OK,
            "切回 direct 后回传 extra 做 PATCH 不应误拒"
        );
    }

    #[tokio::test]
    async fn reauth_concurrent_egress_change_returns_409_without_touching_live_lease() {
        let (base_url, roots, _polls) = spawn_mock_kilo_https(true, 0).await;
        let (proxy_url, _connects) = spawn_loopback_connect_proxy().await;
        let released: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let released_srv = Arc::clone(&released);
        let proxy_url_for_egress = proxy_url.clone();

        let egress_router = Router::new()
            .route(
                "/api/v1/leases/acquire",
                post(move || {
                    let proxy_url = proxy_url_for_egress.clone();
                    async move {
                        let parsed = reqwest::Url::parse(&proxy_url).unwrap();
                        Json(serde_json::json!({
                            "lease": {
                                "id": "lease-reauth-candidate",
                                "proxy_id": "p-reauth-new",
                                "consumer": "caio",
                                "provider": "kilo",
                                "account_id": "kilo-race",
                                "exclusivity": "exclusive_per_provider",
                                "status": "active",
                                "created_at": "2026-12-21T00:00:00Z",
                                "renewed_at": "2026-12-21T00:00:00Z"
                            },
                            "proxy": {
                                "id": "p-reauth-new",
                                "host": "127.0.0.1",
                                "port": parsed.port().unwrap(),
                                "has_auth": false,
                                "redacted_url": proxy_url,
                                "declared_protocol": "http",
                                "supported_protocols": ["http"],
                                "preferred_protocol": "http",
                                "status": "healthy",
                                "exit_ip": "127.0.0.1",
                                "ip_type": "residential",
                                "stability": "static",
                                "anonymity": "elite",
                                "confidence": "high",
                                "max_leases": 1
                            },
                            "mode": "direct",
                            "proxy_url": proxy_url
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/leases/{id}",
                delete(move |AxumPath(id): AxumPath<String>| {
                    let rel = Arc::clone(&released_srv);
                    async move {
                        rel.lock().unwrap().push(id);
                        StatusCode::NO_CONTENT
                    }
                }),
            );
        let e_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let e_addr = e_listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(e_listener, egress_router).await.unwrap();
        });

        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_group("KILO", "", "").unwrap();
        let (old_dpop, _) = DpopKey::generate().unwrap();
        store
            .create_account_atomic(
                "kilo-race",
                "KILO",
                "kilo",
                2,
                false,
                &serde_json::json!({
                    "refresh_token": "kilo_rt_race_init_123456",
                    "dpop_key": old_dpop,
                    "proxy": proxy_url,
                    "egress_lease_id": "lease-orig-1",
                    "egress_proxy_id": "p-orig-1"
                })
                .to_string(),
            )
            .unwrap();

        let mut ecfg = gw_core::config::EgressServiceConfig::default();
        ecfg.url = format!("http://{e_addr}");
        ecfg.token = "tok".into();
        ecfg.consumer = "caio".into();
        let st = AdminState::new(
            Arc::new(TOKEN.to_owned()),
            store.clone(),
            vec![],
            gw_core::config::SystemConfig::default(),
        )
        .with_egress_pool(crate::admin::egress_pool::EgressPoolClient::from_config(&ecfg))
        .with_kilo_admin_config(KiloAdminConfig {
            uts_base_url: base_url.clone(),
            models_url: format!("{base_url}/api/v1/models"),
            profile_url: format!("{base_url}/api/profile"),
            tls_roots_override: Some(roots),
        });
        let router = admin_api_router(st);

        // Case A: reauth 期间并发换绑了同 URL 的新 lease（模拟并发 PATCH/租约变更），
        // poll 必须经 ExpectedAccountEgressState CAS 返回 409，只释放本次候选租约、绝不动线上活租约。
        let start_a = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(r#"{"account_id":"kilo-race","reauth":true,"egress":"pool:p-reauth-new"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(start_a.status(), StatusCode::OK);
        let sid_a = json_body(start_a).await["session_id"].as_str().unwrap().to_owned();

        // 并发修改该账号的租约 ID（proxy URL 保持一致以专门检验 DB 级 ExpectedAccountEgressState CAS）
        store
            .update_account_admin_atomic(
                "kilo-race",
                &AccountPatch {
                    extra: Some(
                        serde_json::json!({
                            "egress_lease_id": "lease-concurrent-live",
                            "egress_proxy_id": "p-concurrent"
                        })
                        .to_string(),
                    ),
                    ..AccountPatch::default()
                },
                Some(AccountExtraEdit::Merge),
                false,
                &EgressAdminUpdateOptions::default(),
            )
            .unwrap();

        let poll_a = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": sid_a}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(poll_a.status(), StatusCode::CONFLICT);
        let row_after_a = store.get_account("kilo-race").unwrap().unwrap();
        let ex_a: serde_json::Value = serde_json::from_str(&row_after_a.extra).unwrap();
        assert_eq!(ex_a["egress_lease_id"], "lease-concurrent-live");
        assert_eq!(
            released.lock().unwrap().as_slice(),
            &["lease-reauth-candidate".to_owned()],
            "并发冲突时只释放本次候选租约，绝不得误释线上活租约"
        );

        // Case B: 未显式更换出口的 reauth，在 start→poll 窗口被并发改绑静态代理 -> 409 且绝不覆盖新代理
        let start_b = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(r#"{"account_id":"kilo-race","reauth":true}"#),
            ))
            .await
            .unwrap();
        assert_eq!(start_b.status(), StatusCode::OK);
        let sid_b = json_body(start_b).await["session_id"].as_str().unwrap().to_owned();

        store
            .update_account_admin_atomic(
                "kilo-race",
                &AccountPatch {
                    extra: Some(
                        serde_json::json!({
                            "proxy": "http://198.51.100.77:8888",
                            "egress_lease_id": null,
                            "egress_proxy_id": null
                        })
                        .to_string(),
                    ),
                    ..AccountPatch::default()
                },
                Some(AccountExtraEdit::Merge),
                false,
                &EgressAdminUpdateOptions::default(),
            )
            .unwrap();

        let poll_b = router
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": sid_b}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(poll_b.status(), StatusCode::CONFLICT);
        let row_after_b = store.get_account("kilo-race").unwrap().unwrap();
        let ex_b: serde_json::Value = serde_json::from_str(&row_after_b.extra).unwrap();
        assert_eq!(ex_b["proxy"], "http://198.51.100.77:8888");
    }

    #[tokio::test]
    async fn new_static_proxy_device_auth_omits_null_egress_keys_and_allows_followup_patch() {
        let (base_url, roots, _polls) = spawn_mock_kilo_https(true, 0).await;
        let (proxy_url, proxy_connects) = spawn_loopback_connect_proxy().await;
        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_group("KILO", "", "").unwrap();
        let st = AdminState::new(
            Arc::new(TOKEN.to_owned()),
            store.clone(),
            vec![],
            gw_core::config::SystemConfig::default(),
        )
        .with_kilo_admin_config(KiloAdminConfig {
            uts_base_url: base_url.clone(),
            models_url: format!("{base_url}/api/v1/models"),
            profile_url: format!("{base_url}/api/profile"),
            tls_roots_override: Some(roots),
        });
        let router = admin_api_router(st);

        // 1. 静态代理新建 Kilo 账号（最常见上号路径）
        let start = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(
                    &serde_json::json!({
                        "account_id": "kilo-static-new",
                        "group": "KILO",
                        "proxy": proxy_url,
                        "max_concurrency": 2
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);
        let sid = json_body(start).await["session_id"].as_str().unwrap().to_owned();

        let poll = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": sid}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(poll.status(), StatusCode::CREATED);
        let poll_json = json_body(poll).await;
        assert!(proxy_connects.load(Ordering::SeqCst) >= 3);

        // 2. DB 中必须不存在任何服务端租约键（绝不能残留 `"egress_lease_id": null`）
        let row = store.get_account("kilo-static-new").unwrap().unwrap();
        let ex: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        let ex_obj = ex.as_object().unwrap();
        assert_eq!(ex["proxy"].as_str().unwrap(), proxy_url);
        assert!(
            !ex_obj.contains_key("egress_lease_id")
                && !ex_obj.contains_key("egress_proxy_id")
                && !ex_obj.contains_key("egress_geo"),
            "新建静态代理账号绝不得残留 null 服务端租约键: {ex}"
        );

        // 3. 紧接着模拟管理台回传 `account.extra` 执行 PATCH -> 必须 200 OK
        let echoed_extra = poll_json["account"]["extra"].clone();
        let patch = router
            .oneshot(req(
                "PATCH",
                "/accounts/kilo-static-new",
                Some(
                    &serde_json::json!({
                        "max_concurrency": 4,
                        "extra": echoed_extra,
                        "extra_merge": false
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(
            patch.status(),
            StatusCode::OK,
            "静态代理新建后回传 extra 做 PATCH 不得被误拒为 400"
        );
    }

    #[tokio::test]
    async fn kilo_gpt_link_metadata_validates_persists_echoes_and_patches_cleanly() {
        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_group("KILO", "", "").unwrap();
        store.create_group("CODEX", "", "").unwrap();
        store
            .create_account(
                "codex-pro-1",
                "CODEX",
                "codex",
                1,
                r#"{"refresh_token":"rt_codex_1234567890123456","email":"pro@example.com","plan_tier":"pro","proxy":"http://127.0.0.1:9001"}"#,
            )
            .unwrap();
        store
            .create_account(
                "agy-not-codex",
                "KILO",
                "agy",
                2,
                r#"{"refresh_token":"rt_agy_1234567890123456"}"#,
            )
            .unwrap();

        let (base_url, roots, _polls) = spawn_mock_kilo_https(true, 0).await;
        let st = AdminState::new(
            Arc::new(TOKEN.to_owned()),
            store.clone(),
            vec![],
            gw_core::config::SystemConfig::default(),
        )
        .with_kilo_admin_config(KiloAdminConfig {
            uts_base_url: base_url.clone(),
            models_url: format!("{base_url}/api/v1/models"),
            profile_url: format!("{base_url}/api/profile"),
            tls_roots_override: Some(roots),
        });
        let router = admin_api_router(st);

        // 1. 拒绝不存在的 codex ID、非 codex provider、以及非法套餐名
        for bad_body in [
            serde_json::json!({
                "group": "KILO",
                "allow_direct": true,
                "linked_codex_account_id": "missing-codex"
            }),
            serde_json::json!({
                "group": "KILO",
                "allow_direct": true,
                "linked_codex_account_id": "agy-not-codex"
            }),
            serde_json::json!({
                "group": "KILO",
                "allow_direct": true,
                "linked_gpt_plan": "enterprise"
            }),
        ] {
            let r = router
                .clone()
                .oneshot(req("POST", "/kilo/device-auth/start", Some(&bad_body.to_string())))
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        }

        // 2. 合法 GPT 关联 + Device Code 落库 -> 回显顶层 kilo_linked_* 与 kilo_byok_*
        let start = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(
                    &serde_json::json!({
                        "account_id": "kilo-linked-1",
                        "group": "KILO",
                        "allow_direct": true,
                        "linked_codex_account_id": "codex-pro-1",
                        "linked_gpt_email": "pro@example.com",
                        "linked_gpt_plan": "Pro",
                        "linked_gpt_note": "主站 Pro 订阅"
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);
        let sid = json_body(start).await["session_id"].as_str().unwrap().to_owned();

        let poll = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": sid}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(poll.status(), StatusCode::CREATED);
        let pj = json_body(poll).await;
        assert_eq!(pj["account"]["kilo_linked_codex_account_id"], "codex-pro-1");
        assert_eq!(pj["account"]["kilo_linked_gpt_email"], "pro@example.com");
        assert_eq!(pj["account"]["kilo_linked_gpt_plan"], "pro");
        assert_eq!(pj["account"]["kilo_linked_gpt_note"], "主站 Pro 订阅");
        assert_eq!(pj["account"]["kilo_has_gpt_6_3_astra"], true);
        assert!(pj["account"]["kilo_byok_model_count"].as_u64().unwrap() >= 1);
        assert!(pj["account"]["kilo_byok_verified_at"].as_str().is_some());

        // 3. PATCH extra_merge 可切换为池外 Plus 登记并清空 codex 关联
        let patch = router
            .clone()
            .oneshot(req(
                "PATCH",
                "/accounts/kilo-linked-1",
                Some(
                    &serde_json::json!({
                        "extra": {
                            "linked_codex_account_id": "",
                            "linked_gpt_email": "plus-only@example.com",
                            "linked_gpt_plan": "PLUS",
                            "linked_gpt_note": "纯 Kilo Plus"
                        },
                        "extra_merge": true
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(patch.status(), StatusCode::OK);
        let patched = json_body(patch).await;
        assert!(patched["kilo_linked_codex_account_id"].is_null());
        assert_eq!(patched["kilo_linked_gpt_email"], "plus-only@example.com");
        assert_eq!(patched["kilo_linked_gpt_plan"], "plus");
        assert_eq!(patched["kilo_linked_gpt_note"], "纯 Kilo Plus");
    }

    #[tokio::test]
    async fn preview_flow_mints_rt_dpop_via_proxy_handles_commit_conflict_discard_and_non_byok() {
        let (base_url, roots, _polls) = spawn_mock_kilo_https(true, 0).await;
        let (proxy_url, proxy_connects) = spawn_loopback_connect_proxy().await;
        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_group("KILO", "", "").unwrap();
        store
            .create_account(
                "kilo-taken",
                "KILO",
                "kilo",
                2,
                &serde_json::json!({
                    "refresh_token": "kilo_rt_existing_1234567890",
                    "dpop_key": DpopKey::generate().unwrap().0,
                })
                .to_string(),
            )
            .unwrap();

        let st = AdminState::new(
            Arc::new(TOKEN.to_owned()),
            store.clone(),
            vec![],
            gw_core::config::SystemConfig::default(),
        )
        .with_kilo_admin_config(KiloAdminConfig {
            uts_base_url: base_url.clone(),
            models_url: format!("{base_url}/api/v1/models"),
            profile_url: format!("{base_url}/api/profile"),
            tls_roots_override: Some(roots.clone()),
        });
        let router = admin_api_router(st);

        // 1. 通过指定代理发起授权 + preview: true 刷出明文 RT + DPoP（暂不落库）
        let start = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(
                    &serde_json::json!({
                        "group": "KILO",
                        "proxy": proxy_url,
                        "max_concurrency": 2
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);
        let sid = json_body(start).await["session_id"].as_str().unwrap().to_owned();

        let poll = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": sid, "preview": true}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(poll.status(), StatusCode::OK);
        assert!(proxy_connects.load(Ordering::SeqCst) >= 3);
        let pv = json_body(poll).await;
        assert_eq!(pv["status"], "preview");
        assert_eq!(pv["preview"], true);
        assert_eq!(pv["can_commit"], true);
        let commit_token = pv["commit_token"].as_str().unwrap().to_owned();
        let rt = pv["credentials"]["refresh_token"].as_str().unwrap();
        let dpop = pv["credentials"]["dpop_key"].as_str().unwrap();
        assert!(rt.len() >= 16);
        assert!(DpopKey::from_pkcs8_b64(dpop).is_ok());
        assert!(store.get_account("kilo-minted-ok").unwrap().is_none());

        // 2. commit 遇 ID 冲突返回 409 且保留预览会话，改名后 201 落库
        let conflict = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/commit",
                Some(
                    &serde_json::json!({
                        "commit_token": commit_token,
                        "account_id": "kilo-taken"
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);

        let committed = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/commit",
                Some(
                    &serde_json::json!({
                        "commit_token": commit_token,
                        "account_id": "kilo-minted-ok",
                        "max_concurrency": 3
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(committed.status(), StatusCode::CREATED);
        let saved = store.get_account("kilo-minted-ok").unwrap().unwrap();
        assert_eq!(saved.max_concurrency, 3);
        let saved_extra: serde_json::Value = serde_json::from_str(&saved.extra).unwrap();
        assert_eq!(saved_extra["refresh_token"].as_str().unwrap(), rt);
        assert_eq!(saved_extra["dpop_key"].as_str().unwrap(), dpop);

        // 3. 仅刷 RT 后点击 discard：清空预览内存且后续 commit 返回 400
        let start2 = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(&serde_json::json!({"group": "KILO", "proxy": proxy_url}).to_string()),
            ))
            .await
            .unwrap();
        let sid2 = json_body(start2).await["session_id"].as_str().unwrap().to_owned();
        let poll2 = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": sid2, "preview": true}).to_string()),
            ))
            .await
            .unwrap();
        let ct2 = json_body(poll2).await["commit_token"].as_str().unwrap().to_owned();
        let disc = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/discard",
                Some(&serde_json::json!({"commit_token": ct2}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(disc.status(), StatusCode::OK);
        assert_eq!(json_body(disc).await["discarded"], true);
        let after_disc = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/commit",
                Some(&serde_json::json!({"commit_token": ct2, "account_id": "kilo-never"}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(after_disc.status(), StatusCode::BAD_REQUEST);
        assert!(store.get_account("kilo-never").unwrap().is_none());

        // 4. 未绑 BYOK 的账号走 preview: true 仍返回明文 RT+DPoP 供复制，但 can_commit=false 严禁入池
        let (no_byok_url, no_byok_roots, _) = spawn_mock_kilo_https(false, 0).await;
        let st_nobyok = AdminState::new(
            Arc::new(TOKEN.to_owned()),
            store.clone(),
            vec![],
            gw_core::config::SystemConfig::default(),
        )
        .with_kilo_admin_config(KiloAdminConfig {
            uts_base_url: no_byok_url.clone(),
            models_url: format!("{no_byok_url}/api/v1/models"),
            profile_url: format!("{no_byok_url}/api/profile"),
            tls_roots_override: Some(no_byok_roots),
        });
        let router_nb = admin_api_router(st_nobyok);
        let s3 = router_nb
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(&serde_json::json!({"group": "KILO", "proxy": proxy_url}).to_string()),
            ))
            .await
            .unwrap();
        let sid3 = json_body(s3).await["session_id"].as_str().unwrap().to_owned();
        let p3 = router_nb
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": sid3, "preview": true}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(p3.status(), StatusCode::OK);
        let pv3 = json_body(p3).await;
        assert_eq!(pv3["can_commit"], false);
        assert!(pv3["commit_block_reason"].as_str().unwrap().contains("BYOK"));
        assert!(pv3["credentials"]["refresh_token"].as_str().unwrap().len() >= 16);
        assert!(DpopKey::from_pkcs8_b64(pv3["credentials"]["dpop_key"].as_str().unwrap()).is_ok());
        let ct3 = pv3["commit_token"].as_str().unwrap().to_owned();
        let blocked = router_nb
            .oneshot(req(
                "POST",
                "/kilo/device-auth/commit",
                Some(&serde_json::json!({"commit_token": ct3, "account_id": "kilo-nobyok"}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::BAD_REQUEST);
        assert!(store.get_account("kilo-nobyok").unwrap().is_none());
    }

    #[tokio::test]
    async fn restore_idle_distinguishes_lease_free_discard_finalizing_and_terminal_error_flag() {
        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        let st = AdminState::new(
            Arc::new(TOKEN.to_owned()),
            store,
            vec![],
            gw_core::config::SystemConfig::default(),
        );
        let (dpop_b64, _) = DpopKey::generate().unwrap();
        let make_sess = |discarded: bool, finalizing: bool| PendingKiloDeviceSession {
            device_code: "dev_x".into(),
            dpop_key_b64: dpop_b64.clone(),
            machine_id: uuid::Uuid::new_v4().to_string(),
            proxy_url: None,
            acquired_lease: None,
            egress_explicitly_changed: false,
            expected_created_at: None,
            expected_primary_lease_id: None,
            expected_gp_lease_id: None,
            expected_existing_proxy: None,
            existing_org: None,
            transport_pool: Arc::new(AccountTransportPool::new()),
            account_id: None,
            group: String::new(),
            max_concurrency: 2,
            priority: None,
            reauth: false,
            linked_codex_account_id: None,
            linked_gpt_email: None,
            linked_gpt_plan: None,
            linked_gpt_note: None,
            interval: 5,
            created_at: Instant::now(),
            expires_at: Instant::now() + Duration::from_secs(300),
            in_flight: true,
            finalizing,
            discarded,
        };

        {
            let mut map = st.kilo_pending_sessions.0.lock().unwrap();
            map.insert("s-disc".into(), make_sess(true, false));
            map.insert("s-fin".into(), make_sess(false, true));
            map.insert("s-ok".into(), make_sess(false, false));
        }

        // P1-3: 无代理池租约但 discarded=true 的会话必须返回 Discarded(None) 并移除
        assert!(matches!(
            restore_session_idle(&st.kilo_pending_sessions, "s-disc", None),
            RestoreIdleOutcome::Discarded(None)
        ));
        // P1-1: finalizing=true 断连 Drop 必须移除防二次轮询已消费 device_code
        assert!(matches!(
            restore_session_idle(&st.kilo_pending_sessions, "s-fin", None),
            RestoreIdleOutcome::Discarded(None)
        ));
        // 正常会话仅复位 in_flight=false
        assert!(matches!(
            restore_session_idle(&st.kilo_pending_sessions, "s-ok", Some(10)),
            RestoreIdleOutcome::Restored
        ));
        {
            let map = st.kilo_pending_sessions.0.lock().unwrap();
            assert!(!map.contains_key("s-disc"));
            assert!(!map.contains_key("s-fin"));
            assert_eq!(map.get("s-ok").unwrap().interval, 10);
            assert!(!map.get("s-ok").unwrap().in_flight);
        }

        // P1-4: 终态 409/502 响应必须携带 terminal: true
        let resp = api_error_terminal(StatusCode::CONFLICT, "并发冲突");
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = json_body(resp).await;
        assert_eq!(body["terminal"], true);
        assert_eq!(body["error"]["message"], "并发冲突");
    }

    #[tokio::test]
    async fn batch_import_rejects_kilo_credentials_instead_of_misclassifying_as_agy() {
        let (router, store) = app();
        store.create_group("KILO", "", "").unwrap();
        let (valid_dpop_b64, _) = DpopKey::generate().unwrap();
        let kilo_auth_json = serde_json::json!({
            "refresh_token": "kilo_rt_do_not_import_as_agy_123456",
            "dpop_key": valid_dpop_b64,
            "kilo_sub": "user_sub_99",
            "email": "kilo.user@example.com"
        })
        .to_string();

        // 覆盖 5 种脏/包装形态：裸对象、{"accounts":[...]}、{"credentials":{...}}、带 NBSP+BOM、带末尾多余 `]`
        let wrapped_accounts = serde_json::json!({
            "accounts": [{
                "refresh_token": "kilo_rt_do_not_import_as_kiro_123456",
                "dpop_key": valid_dpop_b64,
                "kilo_sub": "user_sub_99",
                "email": "kilo.user@example.com"
            }]
        })
        .to_string();
        let wrapped_credentials = serde_json::json!({
            "credentials": {
                "refresh_token": "kilo_rt_preview_cred_wrapper_123456",
                "dpop_key": valid_dpop_b64
            }
        })
        .to_string();
        let bom_nbsp = format!("\u{feff}\u{00a0}{kilo_auth_json}");
        let trailing_bracket = format!("{kilo_auth_json}]");

        for payload in [
            kilo_auth_json,
            wrapped_accounts,
            wrapped_credentials,
            bom_nbsp,
            trailing_bracket,
        ] {
            let resp = router
                .clone()
                .oneshot(req(
                    "POST",
                    "/accounts/import",
                    Some(
                        &serde_json::json!({
                            "group": "KILO",
                            "json": payload
                        })
                        .to_string(),
                    ),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            let body = json_body(resp).await;
            let msg = body["error"]["message"].as_str().unwrap_or("");
            assert!(msg.contains("Kilo"), "应明确提示 Kilo 不支持批量导入: {msg}");
        }
        assert!(store.list_accounts().unwrap().is_empty());
    }

    #[tokio::test]
    async fn kilo_create_and_patch_enforce_direct_proxy_clear_and_concurrency_guards() {
        let (router, store) = app();
        store.create_group("KILO", "", "").unwrap();
        let (valid_dpop_b64, _) = DpopKey::generate().unwrap();

        // 1. POST /accounts 直连 Kilo 且未传 allow_direct: true -> 400 拒绝
        let direct_denied = router
            .clone()
            .oneshot(req(
                "POST",
                "/accounts",
                Some(
                    &serde_json::json!({
                        "account_id": "kilo-direct-denied",
                        "group": "KILO",
                        "provider": "kilo",
                        "extra": {
                            "refresh_token": "kilo_rt_valid_1234567890",
                            "dpop_key": valid_dpop_b64
                        }
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(direct_denied.status(), StatusCode::BAD_REQUEST);

        // 2. POST /accounts 直连 Kilo + allow_direct: true 但 max_concurrency=65 -> 400 拒绝
        let bad_conc = router
            .clone()
            .oneshot(req(
                "POST",
                "/accounts",
                Some(
                    &serde_json::json!({
                        "account_id": "kilo-bad-conc",
                        "group": "KILO",
                        "provider": "kilo",
                        "max_concurrency": 65,
                        "allow_direct": true,
                        "extra": {
                            "refresh_token": "kilo_rt_valid_1234567890",
                            "dpop_key": valid_dpop_b64
                        }
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(bad_conc.status(), StatusCode::BAD_REQUEST);

        // 3. POST /accounts 显式 allow_direct: true -> 201 创建成功
        let direct_ok = router
            .clone()
            .oneshot(req(
                "POST",
                "/accounts",
                Some(
                    &serde_json::json!({
                        "account_id": "kilo-direct-ok",
                        "group": "KILO",
                        "provider": "kilo",
                        "max_concurrency": 4,
                        "allow_direct": true,
                        "extra": {
                            "refresh_token": "kilo_rt_valid_1234567890",
                            "dpop_key": valid_dpop_b64
                        }
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(direct_ok.status(), StatusCode::CREATED);

        // 4. POST /accounts 带专属代理建号 -> 201；启用中 PATCH 清空代理 -> 400；停用后清空代理 -> 200
        let proxied_ok = router
            .clone()
            .oneshot(req(
                "POST",
                "/accounts",
                Some(
                    &serde_json::json!({
                        "account_id": "kilo-proxied-guard",
                        "group": "KILO",
                        "provider": "kilo",
                        "extra": {
                            "refresh_token": "kilo_rt_valid_proxied_1234",
                            "dpop_key": valid_dpop_b64,
                            "proxy": "http://127.0.0.1:9001"
                        }
                    })
                    .to_string(),
                ),
            ))
            .await
            .unwrap();
        assert_eq!(proxied_ok.status(), StatusCode::CREATED);

        let clear_while_enabled = router
            .clone()
            .oneshot(req(
                "PATCH",
                "/accounts/kilo-proxied-guard",
                Some(r#"{"proxy_url":""}"#),
            ))
            .await
            .unwrap();
        assert_eq!(clear_while_enabled.status(), StatusCode::BAD_REQUEST);

        let patch_bad_conc = router
            .clone()
            .oneshot(req(
                "PATCH",
                "/accounts/kilo-proxied-guard",
                Some(r#"{"max_concurrency":65}"#),
            ))
            .await
            .unwrap();
        assert_eq!(patch_bad_conc.status(), StatusCode::BAD_REQUEST);

        // 5. Kilo 模型白名单必须接受 ~openai/gpt-astra-latest 与 openai/gpt-6.3-astra
        let allowlist_ok = router
            .clone()
            .oneshot(req(
                "PATCH",
                "/accounts/kilo-proxied-guard",
                Some(r#"{"model_allowlist":"gpt-6.3-astra, ~openai/gpt-astra-latest, openai/gpt-6.2-astra"}"#),
            ))
            .await
            .unwrap();
        assert_eq!(allowlist_ok.status(), StatusCode::OK);

        // 6. 停用后清空代理 -> 200；随后企图两步绕过（disabled: false 无代理且无 allow_direct: true）-> 400；
        //    显式 allow_direct: true 或补绑代理 -> 200
        let clear_when_disabled = router
            .clone()
            .oneshot(req(
                "PATCH",
                "/accounts/kilo-proxied-guard",
                Some(r#"{"disabled":true,"proxy_url":""}"#),
            ))
            .await
            .unwrap();
        assert_eq!(clear_when_disabled.status(), StatusCode::OK);

        let reenable_bypass_denied = router
            .clone()
            .oneshot(req(
                "PATCH",
                "/accounts/kilo-proxied-guard",
                Some(r#"{"disabled":false}"#),
            ))
            .await
            .unwrap();
        assert_eq!(reenable_bypass_denied.status(), StatusCode::BAD_REQUEST);

        let reenable_with_consent = router
            .oneshot(req(
                "PATCH",
                "/accounts/kilo-proxied-guard",
                Some(r#"{"disabled":false,"allow_direct":true}"#),
            ))
            .await
            .unwrap();
        assert_eq!(reenable_with_consent.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn reauth_kilo_sub_mismatch_returns_409_terminal_and_preserves_old_credentials() {
        let (base_url, roots, _polls) = spawn_mock_kilo_https(true, 0).await;
        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_group("KILO", "", "").unwrap();
        let (old_dpop, _) = DpopKey::generate().unwrap();
        store
            .create_account_atomic(
                "kilo-sub-guard",
                "KILO",
                "kilo",
                2,
                false,
                &serde_json::json!({
                    "refresh_token": "kilo_rt_original_owner_1234",
                    "dpop_key": old_dpop,
                    "kilo_sub": "user_sub_DIFFERENT_OWNER"
                })
                .to_string(),
            )
            .unwrap();

        let st = AdminState::new(
            Arc::new(TOKEN.to_owned()),
            store.clone(),
            vec![],
            gw_core::config::SystemConfig::default(),
        )
        .with_kilo_admin_config(KiloAdminConfig {
            uts_base_url: base_url.clone(),
            models_url: format!("{base_url}/api/v1/models"),
            profile_url: format!("{base_url}/api/profile"),
            tls_roots_override: Some(roots),
        });
        let router = admin_api_router(st);

        let start = router
            .clone()
            .oneshot(req(
                "POST",
                "/kilo/device-auth/start",
                Some(r#"{"account_id":"kilo-sub-guard","reauth":true,"allow_direct":true}"#),
            ))
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);
        let sid = json_body(start).await["session_id"].as_str().unwrap().to_owned();

        let poll = router
            .oneshot(req(
                "POST",
                "/kilo/device-auth/poll",
                Some(&serde_json::json!({"session_id": sid}).to_string()),
            ))
            .await
            .unwrap();
        assert_eq!(poll.status(), StatusCode::CONFLICT);
        let body = json_body(poll).await;
        assert_eq!(body["terminal"], true);
        let row = store.get_account("kilo-sub-guard").unwrap().unwrap();
        let ex: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(ex["refresh_token"], "kilo_rt_original_owner_1234");
        assert_eq!(ex["kilo_sub"], "user_sub_DIFFERENT_OWNER");
    }
}
