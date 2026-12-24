//! gw-store —— SQLite(WAL) 持久化。
//!
//! Phase 0:控制面最小实现(api_keys 表 + 鉴权)。WAL 模式以支持
//! 多进程(router + 多 worker)并发读、控制面写少。
//! usage / 状态机 / request_cache 在 P2/P4 按 IMPROVEMENTS.md 补。

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use gw_core::account::Account;
use gw_core::config::AccountsConfig;
use gw_core::pricing::{anthropic_price_for, codex_price_for_tier, price_at, price_segments};
use gw_core::store::{
    AccountPatch, AccountRow, ApiKeyPatch, ApiKeyRow, AuthenticatedKey, ControlStore,
    DpopNonceRow, GroupRow, LogBlob, LogBlobMeta, LogPayloadKind, LogPayloadSize, LogPayloadSizes,
    RequestLog, RequestLogDetail, RequestLogFilter, RequestLogMeta,
    RequestLogRow, UsageByAccount,
    UsageByKey, UsageByModel, UsageFilter,
    UsageRecord, UsageSink, UsageSummary,
};
use rusqlite::types::Value;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension};

#[cfg(test)]
mod credential_refresh_tests;
#[cfg(test)]
mod google_plan_tests;
mod nodes;
mod reset_cards;
pub use nodes::{BindOutcome, NodeRow, KEY_NODE_HUB_IDENTITY};
pub use reset_cards::{QuotaResetAdjustment, QuotaResetCutoff, ResetCardOperation, ResetCardSnapshot};
mod refusal_reviews;
pub use refusal_reviews::RefusalReviewRow;

/// 用量按通道（`lane`）聚合时的过滤条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneFilter<'a> {
    All,
    Include(&'a str),
    Exclude(&'a str),
}

/// [`SqliteStore::delete_group`] 的结果。删除会把引用该组的 key 打回"未分组",
/// 而未分组会被 router 回落到主组,所以某些情况必须拒绝而不是照删(见该函数文档)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteGroupOutcome {
    Deleted,
    NotFound,
    /// 本组仍有 N 把 key 绑定;删了这些客户会静默提权到主组(见 `delete_group`)。
    HasKeys(u64),
    /// 本组仍是 N 个账号的 **owner**;删了会把归属清空,那些账号变成没有 worker 加载的
    /// 孤儿,而借用它们的其它组会当场全量 503(见 `delete_group`)。
    IsOwner(u64),
}

/// 建成员边的结果。见 [`SqliteStore::upsert_membership`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MembershipOutcome {
    Ok,
    /// 账号或分组不存在 —— 悬空边只会让该组静默少一个号,必须在写入侧拦掉。
    MissingAccountOrGroup,
    /// 该组已有成员归属 `existing`,而这个号归属 `incoming`:跨 owner 会让组内
    /// priority 不再是全局排序(见 `upsert_membership` 文档)。
    CrossOwner { existing: String, incoming: String },
}

/// 新增账号结果（带 Codex 代理与凭据唯一性守卫）。见 [`SqliteStore::create_account_atomic`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateAccountOutcome {
    Created,
    AlreadyExists,
    /// 启用中的 Codex 账号代理 `host:port` 与另一启用中的 Codex 账号冲突。
    CodexProxyConflict {
        owner: String,
        proxy_key: String,
    },
    /// 启用中的 Codex 账号 `refresh_token` 与另一启用中的 Codex 账号重复。
    DuplicateRefreshToken {
        owner: String,
    },
}

/// 改账号配置的结果。见 [`SqliteStore::update_account`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateAccountOutcome {
    Ok,
    NotFound,
    /// 整体替换将删除凭据，但调用方未明确允许。
    CredentialDrop {
        field: String,
    },
    /// 改**归属**会让 `group` 这个组同时出现两个 owner。
    ///
    /// `upsert_membership` 守着"一组一 owner",但改归属是从**另一头**破坏同一个不变量:
    /// 边一条没动,却把边另一端的 owner 换了。不在这里拦,后端精心维护的约束就有一条
    /// 绕行通道 —— 而且是运维在 UI 上点一下就能走通的那种。
    CrossOwner {
        group: String,
        existing: String,
        incoming: String,
    },
    /// 想改号所属的子机(`extra.dario_node`)。令牌只能有一个持有者,换子机等于让两台机器
    /// 各握一份凭证,只能删号后在新子机重新登录。
    NodeLocked,
    /// 启用中的 Codex 账号代理 `host:port` 与另一启用中的 Codex 账号冲突。
    CodexProxyConflict {
        owner: String,
        proxy_key: String,
    },
    /// 启用中的 Codex 账号 `refresh_token` 与另一启用中的 Codex 账号重复。
    DuplicateRefreshToken {
        owner: String,
    },
    /// 启用中的 Codex 账号缺少有效 HTTP(S) `proxy`（含非字符串、空值或非法协议）。
    InvalidCodexProxy {
        reason: String,
    },
    /// 代理与账号绑定约束冲突（如子机账号不可设出口代理）。
    /// AGY 宿主账号在 AGY 主通道未关闭时，试图将 `google_plan_proxy` 与宿主 `proxy` 分裂为不同出口（H2）。
    ProxyAlignmentConflict(String),
    /// 乐观并发检查失败：账号在申请新代理租约期间已被并发修改或重建。
    LeaseConflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolBreakerScope {
    Default,
    GooglePlan,
}

/// 号池熔断在 DB 中的快照版本（用于两阶段恢复的原子 CAS，防并发新熔断被覆盖）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolBreakerVersion {
    pub reset_at: Option<i64>,
    pub tripped_at: Option<i64>,
    pub state_raw: Option<String>,
}

/// [`SqliteStore::reset_pool_breaker_if_version`] 的原子执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResetPoolBreakerOutcome {
    /// 快照一致，已在同一写事务内完成重置并返回最新 `reset_at`。
    Reset { reset_at: i64 },
    /// 期间 DB 熔断状态或重置世代已变化（例如发生了新的熔断或并发重置），拒绝覆盖。
    Stale { current: PoolBreakerVersion },
}

/// 启动/恢复时单次最多加载的 DPoP-Nonce 行数上限（与 `NonceCache` 容量对齐，防冷启动无界读表）。
pub const MAX_LOADED_DPOP_NONCES: usize = 2048;

impl PoolBreakerScope {
    pub fn state_key(self) -> &'static str {
        match self {
            Self::Default => "pool_breaker_state",
            Self::GooglePlan => "google_plan_pool_breaker_state",
        }
    }

    pub fn reset_key(self) -> &'static str {
        match self {
            Self::Default => "pool_breaker_reset",
            Self::GooglePlan => "google_plan_pool_breaker_reset",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GooglePlanBindOutcome {
    Ok,
    NotFound,
    /// `google_plan_rev` / 绑定状态 / provider 发生并发变更。
    Conflict,
    /// 目标账号所属分组或有效 3P 出口代理在换码期间漂移。
    Drifted,
    /// 续签返回的 Google sub 与当前已绑定的 3P 身份不一致（须先解绑再换绑）。
    SubMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GooglePlanImportMergeOutcome {
    Merged { credentials_rotated: bool },
    Duplicate,
    NotFound,
    Conflict(String),
}

fn extra_map_nonempty_str<'a>(
    map: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<&'a str> {
    map.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn extra_map_is_agy_channel_disabled(
    map: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    map.get("agy_disabled").and_then(|v| v.as_bool()) == Some(true)
        || extra_map_nonempty_str(map, "refresh_token").is_none()
}

/// 解析宿主 AGY 账号在 3P 通道上的有效出口代理（与 `gw_core::account::effective_google_plan_proxy` 同口径）：
/// - AGY 主通道已关闭（`agy_disabled=true` 或无 AGY `refresh_token`）：允许独立 `google_plan_proxy` 优先，回落宿主 `proxy`；
/// - AGY 主通道启用：强制对齐宿主 `proxy`。
fn extra_map_effective_google_plan_proxy(
    map: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    let host_proxy = extra_map_nonempty_str(map, "proxy");
    if extra_map_is_agy_channel_disabled(map) {
        extra_map_nonempty_str(map, "google_plan_proxy")
            .or(host_proxy)
            .map(str::to_string)
    } else {
        host_proxy.map(str::to_string)
    }
}

fn next_google_plan_rev(current: Option<&serde_json::Value>) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let prev = current
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default();
    let cand = format!("{now_ms}-{seq}");
    if cand == prev {
        let seq2 = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("{now_ms}-{seq2}")
    } else {
        cand
    }
}

fn extra_map_google_plan_rev(map: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    map.get(gw_core::account::GOOGLE_PLAN_REV_KEY)
        .and_then(|v| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
}

fn extra_map_has_google_plan_binding(map: &serde_json::Map<String, serde_json::Value>) -> bool {
    let rt_ok = map
        .get("google_plan_refresh_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let dpop_ok = map
        .get("google_plan_dpop_key")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    rt_ok && dpop_ok
}

fn read_pool_breaker_version_conn(
    conn: &Connection,
    scope: PoolBreakerScope,
) -> anyhow::Result<PoolBreakerVersion> {
    // 默认(Kiro)域同 main 容错:库里的熔断状态/恢复键 JSON 损坏按「无」处理,让管理员恢复照常
    // 覆盖写入恢复键 —— Kiro 熔断只能手动恢复,这里报 500 就等于没有恢复手段(审查 S5)。
    // GooglePlan 域保持 #3 的 fail-closed 严格解析。
    let parse = |raw: &str| -> anyhow::Result<Option<serde_json::Value>> {
        match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(v) => Ok(Some(v)),
            Err(e) if scope == PoolBreakerScope::Default => {
                tracing::error!(scope = ?scope, "号池熔断:库内 JSON 损坏,按空处理: {e}");
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    };
    let reset_raw: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [scope.reset_key()],
            |r| r.get(0),
        )
        .optional()?;
    let reset_at = match reset_raw.as_deref() {
        Some(raw) => parse(raw)?.and_then(|v| v["reset_at"].as_i64()),
        None => None,
    };
    let state_raw: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [scope.state_key()],
            |r| r.get(0),
        )
        .optional()?;
    let tripped_at = match state_raw.as_deref() {
        Some(raw) => parse(raw)?.and_then(|v| v["tripped_at"].as_i64()),
        None => None,
    };
    Ok(PoolBreakerVersion {
        reset_at,
        tripped_at,
        state_raw,
    })
}

fn trip_pool_on_event(
    tx: &rusqlite::Transaction<'_>,
    scope: PoolBreakerScope,
    account: &str,
    kind: &str,
    reset: Option<i64>,
    at: i64,
) -> anyhow::Result<Option<String>> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [scope.state_key()],
            |r| r.get(0),
        )
        .optional()?;
    let mut state = raw
        .map(|raw| serde_json::from_str::<serde_json::Value>(&raw))
        .transpose()?
        .unwrap_or_else(|| serde_json::json!({}));
    let active = state["tripped_at"]
        .as_i64()
        .is_some_and(|t| reset.is_none_or(|r| t > r));
    let at = at.max(reset.unwrap_or(0) + 1);
    let event = serde_json::json!({"account": account, "kind": kind, "at": at});
    if !active {
        let mut events = state["events"].as_array().cloned().unwrap_or_default();
        events.retain(|e| e["at"].as_i64().is_some_and(|at| reset.is_none_or(|r| at > r)));
        state = serde_json::json!({"tripped_at": at, "events": events});
    }
    if let Some(events) = state["events"].as_array_mut() {
        if let Some(existing) = events.iter_mut().find(|e| e["account"].as_str() == Some(account)) {
            *existing = event;
        } else {
            events.push(event);
        }
    }
    let raw = serde_json::to_string(&state)?;
    tx.execute(
        "INSERT INTO settings(key,value) VALUES (?1,?2)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=strftime('%s','now')",
        (scope.state_key(), &raw),
    )?;
    Ok((!active).then_some(raw))
}

/// 管理端原子更新时的外部代理租约 CAS 基线。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedAccountEgressState {
    pub created_at: i64,
    pub primary_lease_id: Option<String>,
    pub gp_lease_id: Option<String>,
}

/// 管理端原子更新扩展选项：支持同事务解绑 3P、租约 CAS 与待释放租约持久化入队（transactional outbox）。
#[derive(Debug, Clone, Default)]
pub struct EgressAdminUpdateOptions {
    pub unbind_google_plan: bool,
    pub expected_state: Option<ExpectedAccountEgressState>,
    pub enqueue_outbox: bool,
}

/// 管理端原子更新提交后产生的旧租约释放清单（基于事务内前后状态精确计算）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdminUpdateLeaseDiff {
    pub released_primary_lease_id: Option<String>,
    pub released_gp_lease_id: Option<String>,
}

/// 持久化待释放租约条目（用于远端 `gw-egress` 临时离线或释放失败后的后台幂等补偿）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEgressRelease {
    pub lease_id: String,
    pub context: String,
    pub created_at: i64,
    pub attempts: i64,
    pub last_error: Option<String>,
}

/// 将代理 URL 归一化为 `host:port`（基于 `url::Url` 与 `gw-codex` / `reqwest` 完全同口径：
/// 统一展开/压缩 IPv6、小写 host、补默认端口、忽略鉴权与路径）。
pub fn normalize_codex_proxy_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    let default_port = match parsed.scheme().to_ascii_lowercase().as_str() {
        "http" => 80_u16,
        "https" => 443_u16,
        "socks5" | "socks5h" | "socks4" | "socks4a" => 1080_u16,
        _ => return None,
    };
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let port = parsed.port_or_known_default().unwrap_or(default_port);
    if port == 0 {
        return None;
    }
    Some(format!("{host}:{port}"))
}

const KIRO_PROXY_CONFLICT: &str = "kiro_proxy_in_use";

pub fn is_kiro_proxy_conflict(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(code, Some(message)))
            if code.code == rusqlite::ErrorCode::ConstraintViolation && message == KIRO_PROXY_CONFLICT
    )
}

fn install_kiro_proxy_guard(conn: &Connection) -> anyhow::Result<()> {
    conn.create_scalar_function(
        "kiro_proxy_endpoint",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let extra: String = ctx.get(0)?;
            Ok(serde_json::from_str::<serde_json::Value>(&extra)
                .ok()
                .and_then(|v| v.get("proxy").and_then(serde_json::Value::as_str)
                    .and_then(normalize_codex_proxy_key)))
        },
    )?;
    // 每个写连接都执行同一检查。TEMP 触发器允许旧库启动，并允许逐个修复历史重复绑定。
    conn.execute_batch(&format!(
        "CREATE TEMP TRIGGER IF NOT EXISTS kiro_proxy_unique_insert
         BEFORE INSERT ON main.accounts
         WHEN lower(NEW.provider) = 'kiro' AND kiro_proxy_endpoint(NEW.extra) IS NOT NULL
         BEGIN
             SELECT RAISE(ABORT, '{KIRO_PROXY_CONFLICT}') WHERE EXISTS (
                 SELECT 1 FROM accounts
                 WHERE lower(provider) = 'kiro' AND account_id <> NEW.account_id
                   AND kiro_proxy_endpoint(extra) = kiro_proxy_endpoint(NEW.extra)
             );
         END;
         CREATE TEMP TRIGGER IF NOT EXISTS kiro_proxy_unique_update
         BEFORE UPDATE OF extra, provider ON main.accounts
         WHEN lower(NEW.provider) = 'kiro' AND kiro_proxy_endpoint(NEW.extra) IS NOT NULL AND (
             lower(OLD.provider) <> 'kiro'
             OR kiro_proxy_endpoint(NEW.extra) IS NOT kiro_proxy_endpoint(OLD.extra)
         )
         BEGIN
             SELECT RAISE(ABORT, '{KIRO_PROXY_CONFLICT}') WHERE EXISTS (
                 SELECT 1 FROM accounts
                 WHERE lower(provider) = 'kiro' AND account_id <> OLD.account_id
                   AND kiro_proxy_endpoint(extra) = kiro_proxy_endpoint(NEW.extra)
             );
         END;"
    ))?;
    Ok(())
}

/// 校验字符串是否为 Codex 可用的有效 `http://` / `https://` 代理地址。
pub fn is_valid_codex_http_proxy(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    let scheme_ok = matches!(parsed.scheme().to_ascii_lowercase().as_str(), "http" | "https");
    let host_ok = parsed.host_str().is_some_and(|h| !h.is_empty());
    let port_ok = parsed.port_or_known_default().is_some_and(|p| p > 0);
    scheme_ok && host_ok && port_ok
}

fn validate_codex_proxy_in_extra_json(extra_json: &str) -> Result<String, String> {
    let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(extra_json)
        .map_err(|e| format!("Codex 账号 extra JSON 无效：{e}"))?;
    let Some(proxy_val) = map.get("proxy") else {
        return Err("启用中的 Codex 账号必须配置有效的 http:// 或 https:// 代理".to_owned());
    };
    let Some(proxy_str) = proxy_val.as_str() else {
        return Err("Codex 账号 extra.proxy 必须为字符串".to_owned());
    };
    let trimmed = proxy_str.trim();
    if !is_valid_codex_http_proxy(trimmed) {
        return Err("Codex 账号 extra.proxy 必须为有效的 http:// 或 https:// 地址".to_owned());
    }
    normalize_codex_proxy_key(trimmed)
        .ok_or_else(|| "Codex 账号 extra.proxy 无法解析主机与端口".to_owned())
}

/// 归一化待落库 `extra` 中的敏感凭据字段（对 `refresh_token`/`access_token`/`id_token` 做 `trim()`），
/// 防止前后空白绕过唯一性校验却在刷新时指向同一上游令牌。
fn normalize_extra_credentials_json(provider: &str, extra_json: &str) -> anyhow::Result<String> {
    if !provider.eq_ignore_ascii_case("codex") {
        return Ok(extra_json.to_owned());
    }
    let Ok(mut map) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(extra_json)
    else {
        return Ok(extra_json.to_owned());
    };
    let mut changed = false;
    for key in ["refresh_token", "access_token", "id_token"] {
        if let Some(serde_json::Value::String(val)) = map.get_mut(key) {
            let trimmed = val.trim();
            if trimmed.len() != val.len() {
                *val = trimmed.to_owned();
                changed = true;
            }
        }
    }
    if changed {
        Ok(serde_json::to_string(&map)?)
    } else {
        Ok(extra_json.to_owned())
    }
}

/// 从 `(provider, disabled, extra_json)` 提取启用中 Codex 账号的归一化 `codex_proxy_key`。
/// 非 Codex 或已停用账号恒返回 `None`（不占代理唯一槽位）。
pub fn codex_proxy_key_from_extra_json(
    provider: &str,
    disabled: bool,
    extra_json: &str,
) -> Option<String> {
    if disabled || !provider.eq_ignore_ascii_case("codex") {
        return None;
    }
    let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(extra_json).ok()?;
    let proxy = map.get("proxy").and_then(|v| v.as_str())?;
    normalize_codex_proxy_key(proxy)
}

fn refresh_token_from_extra_json(extra_json: &str) -> Option<String> {
    let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(extra_json).ok()?;
    map.get("refresh_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// 管理端 extra 编辑意图；哨兵保留、合并及删除守卫均在写事务内解释。
#[derive(Debug, Clone, Copy)]
pub enum AccountExtraEdit {
    Merge,
    Replace { allow_credential_drop: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexReauthOutcome {
    Ok,
    NotFound,
    /// provider 或必填凭据无效。
    Conflict,
    /// 目标账号的分组、出口代理或账号实例（created_at）在换码期间发生变更。
    Drifted,
    /// 续签返回的 Codex 工作区或用户身份（chatgpt_account_id / chatgpt_user_id / email）与原账号不一致或缺失。
    IdentityMismatch,
    /// 新 refresh_token 已被另一启用中的 Codex 账号持有。
    DuplicateRefreshToken { owner: String },
}

#[derive(Default)]
struct CodexIdentityAnchors {
    workspace_id: Option<String>,
    user_id: Option<String>,
    email_lower: Option<String>,
}

fn decode_jwt_payload_map(jwt: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    use base64::Engine as _;
    let payload = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 从 Codex `extra`（及回退解码 `id_token` / `access_token` JWT）提取工作区 ID、用户 ID 与小写邮箱，
/// 用于原位续签时在 SQLite 事务内防同 Team 工作区跨用户覆盖。
fn codex_identity_anchors(
    map: &serde_json::Map<String, serde_json::Value>,
) -> CodexIdentityAnchors {
    let jwt_maps: Vec<serde_json::Map<String, serde_json::Value>> = ["id_token", "access_token"]
        .into_iter()
        .filter_map(|k| extra_map_nonempty_str(map, k).and_then(decode_jwt_payload_map))
        .collect();
    let jwt_auth_str = |field: &str| -> Option<String> {
        for claims in &jwt_maps {
            if let Some(val) = claims
                .get("https://api.openai.com/auth")
                .and_then(|v| v.as_object())
                .and_then(|a| a.get(field))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(val.to_string());
            }
        }
        None
    };
    let jwt_email = || -> Option<String> {
        for claims in &jwt_maps {
            if let Some(val) = claims
                .get("email")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    claims
                        .get("https://api.openai.com/profile")
                        .and_then(|v| v.as_object())
                        .and_then(|p| p.get("email"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
            {
                return Some(val.to_string());
            }
        }
        None
    };
    let workspace_id = extra_map_nonempty_str(map, "chatgpt_account_id")
        .map(str::to_string)
        .or_else(|| jwt_auth_str("chatgpt_account_id"));
    let user_id = extra_map_nonempty_str(map, "chatgpt_user_id")
        .or_else(|| extra_map_nonempty_str(map, "user_id"))
        .map(str::to_string)
        .or_else(|| jwt_auth_str("chatgpt_user_id"))
        .or_else(|| jwt_auth_str("user_id"));
    let email_lower = extra_map_nonempty_str(map, "email")
        .map(str::to_string)
        .or_else(jwt_email)
        .map(|s| s.to_ascii_lowercase());
    CodexIdentityAnchors {
        workspace_id,
        user_id,
        email_lower,
    }
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS api_keys (
    key       TEXT PRIMARY KEY,
    label     TEXT,
    disabled  INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
);

-- 原始 usage 事件日志(#130 UsageSink)。每次上游调用结束追加一行;
-- 上层(按账号/按客户聚合、成本统计)从此表读,本表只管忠实记录,永不裁剪。
-- client_key_id 暂可为空("":router 未把客户 key 透传给内网 worker,v61 另开按客户归属)。
CREATE TABLE IF NOT EXISTS usage_records (
    id            INTEGER PRIMARY KEY,
    client_key_id TEXT    NOT NULL DEFAULT '',
    account_id    TEXT    NOT NULL DEFAULT '',
    model         TEXT    NOT NULL DEFAULT '',
    input_tokens          INTEGER NOT NULL DEFAULT 0,
    output_tokens         INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens     INTEGER NOT NULL DEFAULT 0,
    cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
    real_cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    metering_credit        REAL    NOT NULL DEFAULT 0,
    success       INTEGER NOT NULL DEFAULT 1,
    created_at    INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    end_user      TEXT    NOT NULL DEFAULT '',
    lane          TEXT    NOT NULL DEFAULT '',
    service_tier  TEXT    NOT NULL DEFAULT ''
);
-- 时间序(全局/按模型时间窗聚合的基础);account/client 维度各带 created_at 便于钉维度后排序。
CREATE INDEX IF NOT EXISTS idx_usage_created  ON usage_records(created_at);
CREATE INDEX IF NOT EXISTS idx_usage_account ON usage_records(account_id, created_at);
CREATE INDEX IF NOT EXISTS idx_usage_client  ON usage_records(client_key_id, created_at);

-- 分组(账号组,同时用于 key 归类)。name 即 accounts.yaml 的组名(G0/G1...)。
-- 组的成员由 account_groups 定义(N:M),本表只存组自身的元数据。
CREATE TABLE IF NOT EXISTS groups (
    name       TEXT PRIMARY KEY,
    color      TEXT NOT NULL DEFAULT '',
    note       TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
);

-- 上游账号(配置态;运行态在 worker 调度器内存里,经 /status 暴露)。
-- extra 为 provider 专属字段 JSON(refresh_token 等,与 Account.extra 对应);
-- worker 刷新 token 后回写本表,重启不再丢 rolling refresh_token。
CREATE TABLE IF NOT EXISTS accounts (
    account_id      TEXT PRIMARY KEY,
    group_name      TEXT NOT NULL DEFAULT '',
    provider        TEXT NOT NULL DEFAULT 'kiro',
    max_concurrency INTEGER NOT NULL DEFAULT 2,
    disabled        INTEGER NOT NULL DEFAULT 0,
    extra           TEXT NOT NULL DEFAULT '{}',
    created_at      INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    codex_proxy_key TEXT
);
CREATE INDEX IF NOT EXISTS idx_accounts_group ON accounts(group_name);

-- 账号↔分组的**成员边**(N:M)。与 accounts.group_name 是两件事,别混:
--   accounts.group_name = **归属**:哪个 worker 进程独占管理该号的运行态
--     (并发信号量/冷却/连续失败计数/rolling refresh_token 单飞刷新)。
--     必须唯一 —— 两个进程持有同一个号会让并发上限翻倍、且各自刷新出的
--     token 互相覆盖,账号直接 invalid_grant 报废。这是物理约束。
--   account_groups     = **权限 + 组内排序**:哪些客户能用它、在那个组里排第几。
-- priority 挂在**边**上而不是账号上,所以同一个号可以在 A 组当主力(0)、
-- 在 B 组当兜底(100)。低价档「小号优先、压满才溢出到主力号」就是这么配的。
CREATE TABLE IF NOT EXISTS account_groups (
    account_id TEXT NOT NULL,
    group_name TEXT NOT NULL,
    priority   INTEGER NOT NULL DEFAULT 100,
    PRIMARY KEY (account_id, group_name)
);
CREATE INDEX IF NOT EXISTS idx_acctgrp_group ON account_groups(group_name);

-- 系统热调设置(单行 key='system',value=SystemSettings JSON overlay)。
-- 字段级覆盖叠在 system.yaml 基线之上;router 写、worker 30s 轮询热应用,无需重启。
CREATE TABLE IF NOT EXISTS settings (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
);

-- 请求日志(调试用):每次上游调用结束追加一行,保存【发 Kiro 前的完整报文】+【用户原始
-- 报文】+ 用量/耗时元数据。**环形保留最新 N 条**(insert_request_log 按 cap 裁旧),不无限增长。
CREATE TABLE IF NOT EXISTS request_logs (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at    INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    client_key_id TEXT    NOT NULL DEFAULT '',
    account_id    TEXT    NOT NULL DEFAULT '',
    model         TEXT    NOT NULL DEFAULT '',
    stream        INTEGER NOT NULL DEFAULT 0,
    success       INTEGER NOT NULL DEFAULT 1,
    status_code   INTEGER,
    error_kind    TEXT,
    duration_ms   INTEGER,
    ttfb_ms       INTEGER,
    input_tokens          INTEGER NOT NULL DEFAULT 0,
    output_tokens         INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens     INTEGER NOT NULL DEFAULT 0,
    cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
    reported_tokens       INTEGER NOT NULL DEFAULT 0,
    real_cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    metering_credit       REAL    NOT NULL DEFAULT 0,
    client_payload TEXT   NOT NULL DEFAULT '',
    kiro_payload   TEXT   NOT NULL DEFAULT '',
    response_payload TEXT NOT NULL DEFAULT '',
    end_user       TEXT   NOT NULL DEFAULT '',
    reasoning_output_tokens INTEGER,
    safety_buffering INTEGER,
    sb_engaged     INTEGER NOT NULL DEFAULT 0,
    sb_reasons     TEXT   NOT NULL DEFAULT '',
    service_tier   TEXT   NOT NULL DEFAULT '',
    tps            REAL,
    incomplete_details TEXT,
    lane           TEXT   NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_reqlog_created ON request_logs(created_at);
CREATE INDEX IF NOT EXISTS idx_reqlog_account ON request_logs(account_id, created_at);

-- 媒体 blob:用户上传的图片/文档,内容寻址(hash=sha256(base64))去重存储。
-- 同一张图在一个会话里每轮都发,只存一份;报文里以 "blob:<hash>" 引用。
CREATE TABLE IF NOT EXISTS log_blobs (
    hash       TEXT    PRIMARY KEY,
    media_type TEXT    NOT NULL DEFAULT '',
    data       TEXT    NOT NULL,
    bytes      INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL DEFAULT (strftime('%s','now'))
);
-- 日志↔blob 多对多引用。日志环形裁剪时连带删本表行,再清无引用的 log_blobs(GC)。
CREATE TABLE IF NOT EXISTS log_blob_refs (
    log_id INTEGER NOT NULL,
    hash   TEXT    NOT NULL,
    PRIMARY KEY (log_id, hash)
);
CREATE INDEX IF NOT EXISTS idx_blobref_hash ON log_blob_refs(hash);

-- suspend 生命周期(事实源;内存运行态只是它的镜像):连续 suspend 次数、
-- 生命周期原因、冷却到期绝对时刻。独立建表而非塞进 accounts.extra ——
-- extra 有整体替换/导入合并路径,生命周期状态放进去会被误洗。
-- epoch:人工恢复(restore_account)单调递增;worker 的持久化写带它做
-- 条件更新(WHERE epoch = 写入方已知值)——恢复与 worker 待落库队列竞态时,
-- 旧状态写不回、退役号不会被反写重新禁用(对抗审查阻断#3)。
CREATE TABLE IF NOT EXISTS account_lifecycle (
    account_id     TEXT PRIMARY KEY,
    suspend_streak INTEGER NOT NULL DEFAULT 0,
    reason         TEXT,
    retry_at       INTEGER,
    epoch          INTEGER NOT NULL DEFAULT 0,
    revision       INTEGER NOT NULL DEFAULT 0
);
-- 外部代理池 (gw-egress) 待释放永久租约持久化队列（transactional outbox）：
-- 账号换代理、清除代理或删号时同事务登记旧 lease_id；
-- 若远端释放失败或 router 崩溃重启，后台定时任务会幂等重试直到远端确认 204/404。
CREATE TABLE IF NOT EXISTS egress_pending_releases (
    lease_id        TEXT    PRIMARY KEY,
    context         TEXT    NOT NULL,
    created_at      INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    attempts        INTEGER NOT NULL DEFAULT 0,
    last_error      TEXT,
    last_attempt_at INTEGER
);

-- Google Plan (3P) DPoP-Nonce 持久化表：
-- 重启后从本表水合进程内 NonceCache，避免全池同步撞 400 use_dpop_nonce。
-- 主键为 (account_id, key_fp)：既支持按号索引，也兼容换码阶段仅知 key_fp（account_id=''）的预热写入。
CREATE TABLE IF NOT EXISTS google_plan_dpop_nonces (
    account_id TEXT    NOT NULL,
    key_fp     TEXT    NOT NULL,
    nonce      TEXT    NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    PRIMARY KEY (account_id, key_fp)
);
CREATE INDEX IF NOT EXISTS idx_gplan_dpop_nonces_updated ON google_plan_dpop_nonces(updated_at);
"#;

/// 请求日志报文 gzip 压缩后入库(BLOB)——全文不截断,文本压 5-10 倍。压缩失败极罕见
/// (内存),退回原文 UTF-8 字节(读侧按 gzip magic 区分,兼容)。
pub fn gzip_text(s: &str) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    if enc.write_all(s.as_bytes()).is_ok() {
        if let Ok(buf) = enc.finish() {
            return buf;
        }
    }
    s.as_bytes().to_vec()
}

/// 已压缩的请求日志报文,写法与 [`SqliteStore::insert_request_log`] 内部一致。
///
/// 落库任务在拿连接锁之前逐份压缩并丢掉明文:慢盘或锁竞争时,排队任务只持有压缩字节,
/// 不再同时攥着三份完整明文等锁。
pub struct GzippedLogPayloads {
    pub client: Vec<u8>,
    pub upstream: Vec<u8>,
    pub response: Vec<u8>,
}

/// 压缩一份报文并释放明文。压缩缓冲按倍增扩容,收缩后等锁时只占实际长度。
pub fn gzip_log_payload(text: String) -> Vec<u8> {
    let mut buf = gzip_text(&text);
    drop(text);
    buf.shrink_to_fit();
    buf
}

/// 把 JSON 直接序列化进 gzip,不先攒一整份明文 `String`。解压结果与
/// `gzip_log_payload(serde_json::to_string(v))` 逐字节相同。
///
/// 序列化超过 `max_bytes`(或编码出错)返回 `None`,调用方回退到原先的截断/占位路径。
pub fn gzip_log_json(v: &serde_json::Value, max_bytes: usize) -> Option<Vec<u8>> {
    struct Capped<W> {
        inner: W,
        written: usize,
        max: usize,
    }
    impl<W: Write> Write for Capped<W> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.written += buf.len();
            if self.written > self.max {
                return Err(std::io::Error::other("log payload over cap"));
            }
            self.inner.write_all(buf)?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }
    // serde_json 逐 token 小块写;先攒 64KiB 再喂压缩器,避免每个 token 一次 deflate 调用。
    let enc = GzEncoder::new(Vec::new(), Compression::default());
    let mut w = Capped {
        inner: std::io::BufWriter::with_capacity(64 * 1024, enc),
        written: 0,
        max: max_bytes,
    };
    serde_json::to_writer(&mut w, v).ok()?;
    let mut buf = w.inner.into_inner().ok()?.finish().ok()?;
    buf.shrink_to_fit();
    Some(buf)
}

/// 读侧还原报文:gzip(magic `1f 8b`)→ 解压;否则按**旧明文行**(本特性前存的 TEXT)
/// 当 UTF-8 处理。解压失败兜底 lossy,绝不 panic。
pub fn ungzip_text(bytes: Vec<u8>) -> String {
    if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        let mut out = String::new();
        if GzDecoder::new(&bytes[..]).read_to_string(&mut out).is_ok() {
            return out;
        }
        // 解压失败(损坏)→ lossy 兜底。
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// 报文列读取:新行是 gzip BLOB、旧行是明文 TEXT,故按动态 `Value` 取再还原
/// (rusqlite 的 `Vec<u8>` FromSql 只认 BLOB,不能直接读旧 TEXT 行)。
fn value_to_payload(v: Value) -> String {
    match v {
        Value::Blob(b) => ungzip_text(b),
        Value::Text(s) => s, // 旧明文行,直接用
        _ => String::new(),
    }
}

/// 库内一份报文的存储字节(未解压)。可整段还原([`Self::into_text`]),也可分块
/// 边解压边交出([`Self::into_chunks`]),后者不在内存里放整份明文。
#[derive(Debug)]
pub enum StoredLogPayload {
    /// gzip BLOB(magic `1f 8b`)。
    Gzip(Vec<u8>),
    /// 旧明文 TEXT 行,或压缩失败时退回的原文字节。
    Plain(Vec<u8>),
}

impl StoredLogPayload {
    fn from_value(v: Value) -> Self {
        match v {
            Value::Blob(b) if b.len() >= 2 && b[0] == 0x1f && b[1] == 0x8b => Self::Gzip(b),
            Value::Blob(b) => Self::Plain(b),
            Value::Text(s) => Self::Plain(s.into_bytes()),
            _ => Self::Plain(Vec::new()),
        }
    }

    /// 整段还原,与 [`value_to_payload`] 同口径。
    pub fn into_text(self) -> String {
        match self {
            Self::Gzip(b) => ungzip_text(b),
            Self::Plain(b) => utf8_or_lossy(b),
        }
    }

    /// 分块交出明文:gzip 行每次解压至多 `chunk` 字节,明文行整段交一次。
    /// 确认是 gzip(magic `1f 8b`)但解压失败(含首块)直接产出 `Err` 后结束,不把损坏的二进制
    /// 伪装成 200 成功明文(旧全文接口 [`Self::into_text`] / [`ungzip_text`] 仍保留历史兜底)。
    pub fn into_chunks(self, chunk: usize) -> LogPayloadChunks {
        let state = match self {
            Self::Plain(b) => ChunkState::Plain(b),
            Self::Gzip(raw) => ChunkState::Gzip(GzDecoder::new(std::io::Cursor::new(raw))),
        };
        LogPayloadChunks { state, chunk: chunk.max(1) }
    }
}

/// [`StoredLogPayload::into_chunks`] 的迭代器。
pub struct LogPayloadChunks {
    state: ChunkState,
    chunk: usize,
}

enum ChunkState {
    Plain(Vec<u8>),
    Gzip(GzDecoder<std::io::Cursor<Vec<u8>>>),
    Done,
}

impl Iterator for LogPayloadChunks {
    type Item = std::io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        let item = match &mut self.state {
            ChunkState::Done => return None,
            ChunkState::Plain(b) => {
                let b = std::mem::take(b);
                (!b.is_empty()).then(|| Ok(utf8_or_lossy(b).into_bytes()))
            }
            ChunkState::Gzip(dec) => {
                let mut buf = vec![0u8; self.chunk];
                match read_full(dec, &mut buf) {
                    Ok(0) => None,
                    Ok(n) => {
                        buf.truncate(n);
                        return Some(Ok(buf));
                    }
                    Err(e) => Some(Err(e)),
                }
            }
        };
        self.state = ChunkState::Done;
        item
    }
}

fn utf8_or_lossy(b: Vec<u8>) -> String {
    String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// 读满 `buf`(或到 EOF),返回实际字节数。
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// 报文列的体积表达式(两列):存储字节数,以及 gzip 行尾部 4 字节 ISIZE(非 gzip 或长度不足 20 字节的截断 gzip 为 NULL)。
/// `octet_length` 直接取 BLOB/UTF-8 TEXT 字节长,避免 `CAST(... AS BLOB)` 触发整列拷贝。
fn payload_size_cols(col: &str) -> String {
    format!(
        "octet_length({col}), \
         CASE WHEN typeof({col}) = 'blob' AND length({col}) >= 20 \
         AND substr({col}, 1, 2) = x'1f8b' THEN substr({col}, -4, 4) END"
    )
}

fn payload_size(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<LogPayloadSize> {
    let stored_bytes = r.get::<_, Option<i64>>(idx)?.unwrap_or(0);
    let bytes = match r.get::<_, Option<Vec<u8>>>(idx + 1)?.as_deref() {
        Some(&[a, b, c, d]) => {
            let raw_size = i64::from(u32::from_le_bytes([a, b, c, d]));
            // 合法空串的 gzip 恒为 20 字节(10 头 + 2 空 deflate + 8 尾);
            // 若 ISIZE==0 但压缩字节 > 20(损坏/截断 gzip 或 4 GiB 倍数),不得报 0 伪装为空报文,
            // 退回非零 stored_bytes 让前端保留报文入口并暴露解压错误。
            if raw_size == 0 && stored_bytes > 20 {
                stored_bytes
            } else {
                raw_size
            }
        }
        _ => stored_bytes,
    };
    Ok(LogPayloadSize { bytes, stored_bytes })
}

/// SQLite 控制面存储。
///
/// 连接用 Mutex 包裹:Phase 0 控制面访问量极低,单连接足够;
/// P4 若热点化再换连接池。WAL 模式允许跨进程并发读。
///
/// `stats_conn` 是统计聚合专用的只读连接:admin 看板的全历史 GROUP BY
/// 可能持锁数百毫秒,若与数据面共用一把锁,管理员开个页面就能把客户请求
/// 的鉴权和计费落库排队(对抗审查 Architect#1)。WAL 下读写跨连接并发,
/// 拆开后统计再慢也只占自己的锁。
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    stats_conn: Arc<Mutex<Connection>>,
    /// 本进程内请求日志的裁剪次数;按 [`LOG_BLOB_FULL_GC_EVERY`] 节拍做兜底全量 blob GC。
    log_trims: AtomicU64,
}

/// 请求日志每裁剪这么多次做一次全量孤儿 blob 清理(本进程首次裁剪也做一次)。
/// 日常 GC 只看被裁日志引用过的 hash;全量扫描只兜底收拾不经裁剪路径产生的孤儿。
const LOG_BLOB_FULL_GC_EVERY: u64 = 1024;

impl SqliteStore {
    /// 打开(或创建)数据库,启用 WAL,建表。
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let mut conn = Connection::open(path.as_ref())?;
        // busy_timeout 必须最先设:router/worker 同时启动会并发执行 WAL 切换与建表,
        // 没有它任何抢锁直接 "database is locked" 即死(而非等待重试)。
        conn.pragma_update(None, "busy_timeout", 5000)?;
        // WAL:多进程并发读友好;NORMAL 同步在 WAL 下安全且快。
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Self::setup_schema(&mut conn)?;
        // 统计读连接(主连接建完表后再开);query_only 双保险防误写。
        let stats = Connection::open(path.as_ref())?;
        stats.pragma_update(None, "busy_timeout", 5000)?;
        stats.pragma_update(None, "query_only", true)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            stats_conn: Arc::new(Mutex::new(stats)),
            log_trims: AtomicU64::new(0),
        })
    }

    /// 内存库(测试用)。独立内存连接是另一个库,统计连接直接共享主连接。
    pub fn open_in_memory() -> anyhow::Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        Self::setup_schema(&mut conn)?;
        let conn = Arc::new(Mutex::new(conn));
        Ok(Self {
            stats_conn: conn.clone(),
            conn,
            log_trims: AtomicU64::new(0),
        })
    }

    /// 建表 + 增量列迁移(新旧库统一走这里)。
    fn setup_schema(conn: &mut Connection) -> anyhow::Result<()> {
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(nodes::NODES_SCHEMA)?;
        conn.execute_batch(reset_cards::RESET_CARD_SCHEMA)?;
        conn.execute_batch(refusal_reviews::REFUSAL_REVIEWS_SCHEMA)?;
        // api_keys 增量列(SQLite 不支持 ALTER COLUMN,只能 ADD COLUMN;
        // CREATE TABLE IF NOT EXISTS 不会给已存在的表补列,故逐列探测)。
        Self::ensure_column(conn, "api_keys", "group_name", "group_name TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(conn, "api_keys", "quota_tokens", "quota_tokens INTEGER")?;
        Self::ensure_column(conn, "api_keys", "used_tokens", "used_tokens INTEGER NOT NULL DEFAULT 0")?;
        // request_logs 真实命中/原生计费列(存量库热升级:旧表无此列则补)。
        Self::ensure_column(
            conn,
            "request_logs",
            "real_cache_read_tokens",
            "real_cache_read_tokens INTEGER NOT NULL DEFAULT 0",
        )?;
        Self::ensure_column(
            conn,
            "request_logs",
            "metering_credit",
            "metering_credit REAL NOT NULL DEFAULT 0",
        )?;
        // request_logs 模型回复列(存量库热升级:旧表无此列则补,历史行回填为空)。
        Self::ensure_column(
            conn,
            "request_logs",
            "response_payload",
            "response_payload TEXT NOT NULL DEFAULT ''",
        )?;
        // usage_records 成本看板列(存量库热升级:旧表无此列则补,历史行回填为 0)。
        Self::ensure_column(
            conn,
            "usage_records",
            "real_cache_read_tokens",
            "real_cache_read_tokens INTEGER NOT NULL DEFAULT 0",
        )?;
        Self::ensure_column(
            conn,
            "usage_records",
            "metering_credit",
            "metering_credit REAL NOT NULL DEFAULT 0",
        )?;
        // 终端用户(下游 `x-gw-end-user`,如 `yapi:u123`;2026-11-20)。存量库热升级,历史行回填空串。
        // 刻意不建索引:usage_records 从不裁剪、行数大,启动时建索引会长时间持写锁;按用户查走全表扫
        // 或先按 created_at 缩范围(已有索引)。
        Self::ensure_column(conn, "usage_records", "end_user", "end_user TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(conn, "request_logs", "end_user", "end_user TEXT NOT NULL DEFAULT ''")?;
        // Codex 静默降智与安全缓冲观测列（additive 热升级，reasoning_output_tokens 允许 NULL 区分缺失与显式 0）。
        Self::ensure_column(
            conn,
            "request_logs",
            "reasoning_output_tokens",
            "reasoning_output_tokens INTEGER",
        )?;
        Self::ensure_column(
            conn,
            "request_logs",
            "safety_buffering",
            "safety_buffering INTEGER",
        )?;
        Self::ensure_column(
            conn,
            "request_logs",
            "sb_engaged",
            "sb_engaged INTEGER NOT NULL DEFAULT 0",
        )?;
        Self::ensure_column(
            conn,
            "request_logs",
            "sb_reasons",
            "sb_reasons TEXT NOT NULL DEFAULT ''",
        )?;
        Self::ensure_column(
            conn,
            "request_logs",
            "service_tier",
            "service_tier TEXT NOT NULL DEFAULT ''",
        )?;
        Self::ensure_column(conn, "request_logs", "tps", "tps REAL")?;
        Self::ensure_column(
            conn,
            "request_logs",
            "incomplete_details",
            "incomplete_details TEXT",
        )?;
        // 兼容从早期 NOT NULL 版本（4ffe268）升级的库：若 reasoning_output_tokens 仍带 NOT NULL，
        // 重建 request_logs 表放宽为可空 INTEGER，保留所有行、自增 id 与索引。
        Self::migrate_request_logs_nullable_reasoning(conn)?;
        // 执行通道(provider.family(),如 "agy" / "google-plan";用于区分双通道 AGY 同号两路流量)。
        // 存量库热升级:历史行回填空串,不建索引(同 end_user,避免启动长时间持写锁)。
        Self::ensure_column(conn, "usage_records", "lane", "lane TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(
            conn,
            "usage_records",
            "service_tier",
            "service_tier TEXT NOT NULL DEFAULT ''",
        )?;
        Self::ensure_column(conn, "request_logs", "lane", "lane TEXT NOT NULL DEFAULT ''")?;
        // 账号累计成功/失败请求计数(监控用,非计费)。additive:老库升级即补 0,现有号从 0 起算。
        Self::ensure_column(
            conn,
            "accounts",
            "success_count",
            "success_count INTEGER NOT NULL DEFAULT 0",
        )?;
        Self::ensure_column(
            conn,
            "accounts",
            "failure_count",
            "failure_count INTEGER NOT NULL DEFAULT 0",
        )?;
        Self::ensure_column(
            conn,
            "accounts",
            "codex_proxy_key",
            "codex_proxy_key TEXT",
        )?;
        Self::backfill_codex_proxy_keys(conn)?;
        conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_accounts_codex_proxy_key \
             ON accounts(codex_proxy_key) \
             WHERE provider = 'codex' AND disabled = 0 AND codex_proxy_key IS NOT NULL;",
        )?;
        Self::backfill_account_groups(conn)?;
        Self::ensure_column(
            conn,
            "egress_pending_releases",
            "last_attempt_at",
            "last_attempt_at INTEGER",
        )?;
        install_kiro_proxy_guard(conn)?;
        Ok(())
    }

    /// 若旧库 `request_logs.reasoning_output_tokens` 带 `NOT NULL` 约束，在单事务内无损迁移为可空列。
    fn migrate_request_logs_nullable_reasoning(conn: &mut Connection) -> anyhow::Result<()> {
        let is_not_null: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(request_logs)")?;
            let mut rows = stmt.query([])?;
            let mut found = false;
            while let Some(row) = rows.next()? {
                let name: String = row.get(1)?;
                let notnull: i64 = row.get(3)?;
                if name == "reasoning_output_tokens" && notnull != 0 {
                    found = true;
                    break;
                }
            }
            found
        };
        if !is_not_null {
            return Ok(());
        }
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            r#"
CREATE TABLE request_logs_nullable_mig (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at    INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    client_key_id TEXT    NOT NULL DEFAULT '',
    account_id    TEXT    NOT NULL DEFAULT '',
    model         TEXT    NOT NULL DEFAULT '',
    stream        INTEGER NOT NULL DEFAULT 0,
    success       INTEGER NOT NULL DEFAULT 1,
    status_code   INTEGER,
    error_kind    TEXT,
    duration_ms   INTEGER,
    ttfb_ms       INTEGER,
    input_tokens          INTEGER NOT NULL DEFAULT 0,
    output_tokens         INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens     INTEGER NOT NULL DEFAULT 0,
    cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
    reported_tokens       INTEGER NOT NULL DEFAULT 0,
    real_cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    metering_credit       REAL    NOT NULL DEFAULT 0,
    client_payload TEXT   NOT NULL DEFAULT '',
    kiro_payload   TEXT   NOT NULL DEFAULT '',
    response_payload TEXT NOT NULL DEFAULT '',
    end_user       TEXT   NOT NULL DEFAULT '',
    reasoning_output_tokens INTEGER,
    safety_buffering INTEGER,
    sb_engaged     INTEGER NOT NULL DEFAULT 0,
    sb_reasons     TEXT   NOT NULL DEFAULT '',
    service_tier   TEXT   NOT NULL DEFAULT '',
    tps            REAL,
    incomplete_details TEXT,
    lane           TEXT   NOT NULL DEFAULT ''
);
INSERT INTO request_logs_nullable_mig (
    id, created_at, client_key_id, account_id, model, stream, success, status_code, error_kind,
    duration_ms, ttfb_ms, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
    reported_tokens, real_cache_read_tokens, metering_credit, client_payload, kiro_payload,
    response_payload, end_user, reasoning_output_tokens, safety_buffering, sb_engaged,
    sb_reasons, service_tier, tps, incomplete_details
)
SELECT
    id, created_at, client_key_id, account_id, model, stream, success, status_code, error_kind,
    duration_ms, ttfb_ms, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
    reported_tokens, real_cache_read_tokens, metering_credit, client_payload, kiro_payload,
    response_payload, end_user, reasoning_output_tokens, safety_buffering, sb_engaged,
    sb_reasons, service_tier, tps, incomplete_details
FROM request_logs;
DROP TABLE request_logs;
ALTER TABLE request_logs_nullable_mig RENAME TO request_logs;
CREATE INDEX IF NOT EXISTS idx_reqlog_created ON request_logs(created_at);
CREATE INDEX IF NOT EXISTS idx_reqlog_account ON request_logs(account_id, created_at);
"#,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 存量库迁移（单 `IMMEDIATE` 事务）：
    /// 1. 先清空旧/互换残留的 `codex_proxy_key`，避免顺序 `UPDATE` 在已有索引下触发假冲突；
    /// 2. 对所有 Codex 账号按 Rust `str::trim()` 归一化 `refresh_token`/`access_token`/`id_token`
    ///    （覆盖 `\t`/`\r`/`\n`/Unicode 空白，消除与 SQLite `TRIM()` 的语义分歧）；
    /// 3. 按 `account_id ASC` 校验启用中 Codex 账号的代理键与归一化 `refresh_token` 唯一性：
    ///    首行占键，后续任一维度撞车行持久化隔离（`disabled = 1, codex_proxy_key = NULL`）并打 warn 日志。
    fn backfill_codex_proxy_keys(conn: &mut Connection) -> anyhow::Result<()> {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE accounts SET codex_proxy_key = NULL WHERE codex_proxy_key IS NOT NULL",
            [],
        )?;
        let rows: Vec<(String, String, bool, String)> = {
            let mut stmt = tx.prepare(
                "SELECT account_id, provider, disabled, extra \
                 FROM accounts ORDER BY account_id ASC",
            )?;
            let mapped = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)? != 0,
                        r.get::<_, String>(3)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            mapped
        };

        let mut seen_proxies: HashMap<String, String> = HashMap::new();
        let mut seen_rts: HashMap<String, String> = HashMap::new();
        for (account_id, provider, disabled, extra) in rows {
            if !provider.eq_ignore_ascii_case("codex") {
                continue;
            }
            let normalized_extra = normalize_extra_credentials_json(&provider, &extra)?;
            let extra_changed = normalized_extra != extra;
            if disabled {
                if extra_changed {
                    tx.execute(
                        "UPDATE accounts SET extra = ?1 WHERE account_id = ?2",
                        rusqlite::params![normalized_extra, account_id],
                    )?;
                }
                continue;
            }
            let proxy_key = codex_proxy_key_from_extra_json(&provider, false, &normalized_extra);
            let rt = refresh_token_from_extra_json(&normalized_extra);
            let proxy_conflict = proxy_key
                .as_ref()
                .and_then(|k| seen_proxies.get(k).map(|owner| (k.clone(), owner.clone())));
            let rt_conflict = rt.as_ref().and_then(|t| seen_rts.get(t).cloned());
            if let Some((key, owner)) = proxy_conflict {
                tracing::warn!(
                    account_id = %account_id,
                    owner = %owner,
                    proxy_key = %key,
                    "存量库检测到启用中 Codex 账号代理撞车，已持久化隔离（disabled=1），请重新分配代理后恢复"
                );
                tx.execute(
                    "UPDATE accounts SET disabled = 1, codex_proxy_key = NULL, extra = ?1 WHERE account_id = ?2",
                    rusqlite::params![normalized_extra, account_id],
                )?;
                continue;
            }
            if let Some(owner) = rt_conflict {
                tracing::warn!(
                    account_id = %account_id,
                    owner = %owner,
                    "存量库检测到启用中 Codex 账号归一化 refresh_token 撞车，已持久化隔离（disabled=1）"
                );
                tx.execute(
                    "UPDATE accounts SET disabled = 1, codex_proxy_key = NULL, extra = ?1 WHERE account_id = ?2",
                    rusqlite::params![normalized_extra, account_id],
                )?;
                continue;
            }
            if let Some(ref k) = proxy_key {
                seen_proxies.insert(k.clone(), account_id.clone());
            }
            if let Some(ref t) = rt {
                seen_rts.insert(t.clone(), account_id.clone());
            }
            if extra_changed || proxy_key.is_some() {
                tx.execute(
                    "UPDATE accounts SET extra = ?1, codex_proxy_key = ?2 WHERE account_id = ?3",
                    rusqlite::params![normalized_extra, proxy_key, account_id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 把「账号 → 归属组」回填成成员边,让新模型的起点与旧行为**逐条等价**。
    ///
    /// 每个号在自己原来的组里、组内优先级还是它原来的 `extra.priority`(缺省 100,
    /// 与 `CredentialState` 的历史默认一致)→ 迁移后 G0 的选号序列与迁移前完全相同。
    ///
    /// `INSERT OR IGNORE` + 复合主键使其**幂等**且**只补不覆盖**:运维后来手工调过的
    /// 组内优先级不会在下次启动时被账号上的旧值冲掉。跨进程并发 open 也安全。
    fn backfill_account_groups(conn: &Connection) -> anyhow::Result<()> {
        let n = conn.execute(
            "INSERT OR IGNORE INTO account_groups (account_id, group_name, priority) \
             SELECT account_id, group_name, \
                    COALESCE(CAST(json_extract(extra, '$.priority') AS INTEGER), 100) \
             FROM accounts WHERE group_name <> ''",
            [],
        )?;
        if n > 0 {
            tracing::info!(edges = n, "account_groups 回填:按账号归属组建立成员边");
        }
        Ok(())
    }

    /// 列不存在则 ADD COLUMN(表名/DDL 为代码常量,无注入面)。
    ///
    /// **跨进程幂等**(审查 Skeptic#1):router 与多个 worker 进程升级后会并发 `open` 同一库,
    /// `pragma_table_info` 探测与 `ALTER TABLE` 之间非原子——两进程都可能先看到列缺失,一个 ADD
    /// 成功、另一个等锁后再 ADD 撞 `duplicate column name`。把该错误视为成功(列已就位即达成目的),
    /// 否则 `open` 失败会让 worker 不落库 / router 控制面降级。
    fn ensure_column(conn: &Connection, table: &str, col: &str, ddl: &str) -> anyhow::Result<()> {
        let exists: bool = conn
            .prepare(&format!(
                "SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1"
            ))?
            .exists([col])?;
        if !exists {
            match conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {ddl}"), []) {
                Ok(_) => {}
                // 另一进程抢先 ADD 了同名列(竞态)→ 目的已达成,当成功。
                Err(rusqlite::Error::SqliteFailure(_, Some(msg)))
                    if msg.contains("duplicate column name") => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// 新增一个客户端 API key(admin / 播种用)。
    pub fn add_api_key(&self, key: &str, label: Option<&str>) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR IGNORE INTO api_keys (key, label) VALUES (?1, ?2)",
            (key, label),
        )?;
        Ok(())
    }

    // ───────── API key CRUD(admin 管理页) ─────────

    const API_KEY_COLS: &'static str =
        "key, label, disabled, group_name, quota_tokens, used_tokens, created_at";

    /// 列出全部客户端 API key(created_at 倒序;同秒按 rowid 倒序兜底,
    /// 保证"新建项在顶部"不被秒级精度破坏)。
    pub fn list_api_keys(&self) -> anyhow::Result<Vec<ApiKeyRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM api_keys ORDER BY created_at DESC, rowid DESC",
            Self::API_KEY_COLS
        ))?;
        let rows = stmt
            .query_map([], Self::row_to_api_key)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 读取单个 key 的元数据(POST/PATCH 响应体用)。
    pub fn get_api_key(&self, key: &str) -> anyhow::Result<Option<ApiKeyRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {} FROM api_keys WHERE key = ?1",
            Self::API_KEY_COLS
        ))?;
        match stmt.query_row([key], Self::row_to_api_key) {
            Ok(row) => Ok(Some(row)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn row_to_api_key(r: &rusqlite::Row<'_>) -> rusqlite::Result<ApiKeyRow> {
        Ok(ApiKeyRow {
            key: r.get(0)?,
            label: r.get(1)?,
            disabled: r.get::<_, i64>(2)? != 0,
            group_name: r.get(3)?,
            quota_tokens: r.get(4)?,
            used_tokens: r.get(5)?,
            created_at: r.get(6)?,
        })
    }

    /// 严格新增:已存在返回 `false`(admin 创建需要感知冲突,区别于播种用的
    /// [`Self::add_api_key`] 静默忽略)。
    pub fn create_api_key(
        &self,
        key: &str,
        label: Option<&str>,
        group: Option<&str>,
    ) -> anyhow::Result<bool> {
        let conn = self.conn.lock();
        let changed = conn.execute(
            "INSERT OR IGNORE INTO api_keys (key, label, group_name) VALUES (?1, ?2, ?3)",
            (key, label, group.unwrap_or("")),
        )?;
        Ok(changed == 1)
    }

    /// 部分更新(见 [`ApiKeyPatch`] 各字段语义);返回 `false` = key 不存在。
    /// 全字段缺省时只做存在性检查(no-op)。
    pub fn update_api_key(&self, key: &str, patch: &ApiKeyPatch) -> anyhow::Result<bool> {
        // 动态拼 SET 子句(列名是代码常量,值全部参数化,无注入面)。
        let mut sets: Vec<&str> = Vec::new();
        let mut params: Vec<Value> = Vec::new();
        if let Some(l) = &patch.label {
            sets.push("label = ?");
            // 空串=清空 → 统一落 NULL,与创建路径一致(避免 ''/NULL 双态)。
            params.push(if l.is_empty() {
                Value::Null
            } else {
                Value::Text(l.clone())
            });
        }
        if let Some(d) = patch.disabled {
            sets.push("disabled = ?");
            params.push(Value::Integer(d as i64));
        }
        if let Some(g) = &patch.group_name {
            sets.push("group_name = ?");
            params.push(Value::Text(g.clone()));
        }
        if let Some(q) = patch.quota_tokens {
            sets.push("quota_tokens = ?");
            // <= 0 视为清除限额(NULL = 不限)。
            params.push(if q > 0 { Value::Integer(q) } else { Value::Null });
        }
        if patch.reset_used {
            sets.push("used_tokens = 0");
        }
        let conn = self.conn.lock();
        if sets.is_empty() {
            // no-op:只回答 key 是否存在。
            let exists: bool = conn
                .prepare_cached("SELECT 1 FROM api_keys WHERE key = ?1")?
                .exists([key])?;
            return Ok(exists);
        }
        params.push(Value::Text(key.to_string()));
        let sql = format!("UPDATE api_keys SET {} WHERE key = ?", sets.join(", "));
        let changed = conn.execute(&sql, rusqlite::params_from_iter(params))?;
        Ok(changed == 1)
    }

    /// 删除 key;返回 `false` = key 不存在。usage_records 中的历史归属不动。
    pub fn delete_api_key(&self, key: &str) -> anyhow::Result<bool> {
        let conn = self.conn.lock();
        let changed = conn.execute("DELETE FROM api_keys WHERE key = ?1", [key])?;
        Ok(changed == 1)
    }

    // ───────── 分组 CRUD(admin 管理页;账号组 + key 归类) ─────────

    /// 列出全部分组(含组内账号数/绑定 key 数,创建序)。
    pub fn list_groups(&self) -> anyhow::Result<Vec<GroupRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT g.name, g.color, g.note, g.created_at, \
             (SELECT COUNT(*) FROM accounts a WHERE a.group_name = g.name), \
             (SELECT COUNT(*) FROM api_keys k WHERE k.group_name = g.name), \
             (SELECT COUNT(*) FROM account_groups m WHERE m.group_name = g.name) \
             FROM groups g ORDER BY g.created_at ASC, g.name ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(GroupRow {
                    name: r.get(0)?,
                    color: r.get(1)?,
                    note: r.get(2)?,
                    created_at: r.get(3)?,
                    account_count: r.get::<_, i64>(4)? as u64,
                    key_count: r.get::<_, i64>(5)? as u64,
                    member_count: r.get::<_, i64>(6)? as u64,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 严格新增分组;已存在返回 `false`。新组是空的,成员由 `upsert_membership` /
    /// `bulk_add_members` 单独加 —— 没有成员的组服务不了任何请求(503)。
    pub fn create_group(&self, name: &str, color: &str, note: &str) -> anyhow::Result<bool> {
        let conn = self.conn.lock();
        let changed = conn.execute(
            "INSERT OR IGNORE INTO groups (name, color, note) VALUES (?1, ?2, ?3)",
            (name, color, note),
        )?;
        Ok(changed == 1)
    }

    /// 部分更新 color/note(`None` 不动);`false` = 组不存在。
    pub fn update_group(
        &self,
        name: &str,
        color: Option<&str>,
        note: Option<&str>,
    ) -> anyhow::Result<bool> {
        let mut sets: Vec<&str> = Vec::new();
        let mut params: Vec<Value> = Vec::new();
        if let Some(c) = color {
            sets.push("color = ?");
            params.push(Value::Text(c.to_string()));
        }
        if let Some(n) = note {
            sets.push("note = ?");
            params.push(Value::Text(n.to_string()));
        }
        let conn = self.conn.lock();
        if sets.is_empty() {
            let exists: bool = conn
                .prepare_cached("SELECT 1 FROM groups WHERE name = ?1")?
                .exists([name])?;
            return Ok(exists);
        }
        params.push(Value::Text(name.to_string()));
        let sql = format!("UPDATE groups SET {} WHERE name = ?", sets.join(", "));
        let changed = conn.execute(&sql, rusqlite::params_from_iter(params))?;
        Ok(changed == 1)
    }

    /// 删除分组,并把引用它的账号/key 的 group_name 清为 ''(未分组);
    /// 四条语句包成事务(含依赖检查),避免删组成功但引用残留、或检查与删除之间被插队。
    ///
    /// ## 仍有 key 绑定时必须拒绝(**安全护栏,别当成多余的校验删掉**)
    /// `group_name = ''` 会被 router 的 `resolve_group` 回落到 `default_group`(= 主组 G0)。
    /// 因此裸删一个还有客户在用的组,等于把这些 key **静默提权**成主组的不受限访问,
    /// 且无任何告警 —— 低价客户当场变成能用全部主力号。
    ///
    /// ## 仍是 owner 时也必须拒绝(**对抗审查 Architect#1**)
    /// 组名同时是 `accounts.group_name` 的取值(归属)。删组若顺手把归属清空,那些账号
    /// 就成了没有任何 worker 加载的孤儿 —— 而**别的组可能正借用它们**,那个组会当场
    /// 全量 503,且删的人完全看不出因果。删权限对象不得改动物理归属:先把账号迁到别的
    /// owner,再删这个组。
    ///
    /// 下线一个组的正确姿势是 [`Self::clear_group_members`](该组随即 503),或先迁走 key 再删。
    pub fn delete_group(&self, name: &str) -> anyhow::Result<DeleteGroupOutcome> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let exists: bool =
            tx.prepare_cached("SELECT 1 FROM groups WHERE name = ?1")?.exists([name])?;
        if !exists {
            return Ok(DeleteGroupOutcome::NotFound);
        }
        let bound: i64 = tx
            .prepare_cached("SELECT COUNT(*) FROM api_keys WHERE group_name = ?1")?
            .query_row([name], |r| r.get(0))?;
        if bound > 0 {
            return Ok(DeleteGroupOutcome::HasKeys(bound as u64));
        }
        let owned: i64 = tx
            .prepare_cached("SELECT COUNT(*) FROM accounts WHERE group_name = ?1")?
            .query_row([name], |r| r.get(0))?;
        if owned > 0 {
            return Ok(DeleteGroupOutcome::IsOwner(owned as u64));
        }
        tx.execute("DELETE FROM groups WHERE name = ?1", [name])?;
        tx.execute("DELETE FROM account_groups WHERE group_name = ?1", [name])?;
        tx.commit()?;
        Ok(DeleteGroupOutcome::Deleted)
    }

    /// 清空一个组的全部成员边,返回删除的边数。**这是下线一个组的正确姿势**:
    /// 组还在、key 还绑着,但选不出任何账号 → 该组立即 503,客户不会被静默提权到主组。
    ///
    /// (对抗审查 Minimalist#1:错误信息让运维"清空本组成员",就得有一步能做完的动作,
    /// 而不是 GET 一遍再发 N 次 DELETE、中途失败留下半下线状态。)
    pub fn clear_group_members(&self, name: &str) -> anyhow::Result<usize> {
        let conn = self.conn.lock();
        Ok(conn.execute("DELETE FROM account_groups WHERE group_name = ?1", [name])?)
    }

    // ───────── 账号 CRUD(配置态;运行态见 worker /status) ─────────

    const ACCOUNT_COLS: &'static str =
        "account_id, group_name, provider, max_concurrency, disabled, extra, created_at, \
         success_count, failure_count";

    fn row_to_account(r: &rusqlite::Row<'_>) -> rusqlite::Result<AccountRow> {
        Ok(AccountRow {
            account_id: r.get(0)?,
            group_name: r.get(1)?,
            provider: r.get(2)?,
            max_concurrency: r.get(3)?,
            disabled: r.get::<_, i64>(4)? != 0,
            extra: r.get(5)?,
            created_at: r.get(6)?,
            success_count: r.get(7)?,
            failure_count: r.get(8)?,
        })
    }

    /// 列出全部账号(组名升序、组内 account_id 升序)。extra 含敏感凭据,
    /// admin 端点返回前必须脱敏。
    pub fn list_accounts(&self) -> anyhow::Result<Vec<AccountRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM accounts ORDER BY group_name ASC, account_id ASC",
            Self::ACCOUNT_COLS
        ))?;
        let rows = stmt
            .query_map([], Self::row_to_account)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 读取单个账号。
    pub fn get_account(&self, account_id: &str) -> anyhow::Result<Option<AccountRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {} FROM accounts WHERE account_id = ?1",
            Self::ACCOUNT_COLS
        ))?;
        match stmt.query_row([account_id], Self::row_to_account) {
            Ok(row) => Ok(Some(row)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn find_codex_proxy_conflict_in_tx(
        tx: &rusqlite::Transaction<'_>,
        proxy_key: &str,
        exclude_account_id: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let owner = tx
            .query_row(
                "SELECT account_id FROM accounts \
                 WHERE provider = 'codex' AND disabled = 0 AND codex_proxy_key = ?1 \
                   AND (?2 IS NULL OR account_id <> ?2) \
                 ORDER BY account_id ASC LIMIT 1",
                rusqlite::params![proxy_key, exclude_account_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(owner)
    }

    fn find_active_refresh_token_owner_in_tx(
        tx: &rusqlite::Transaction<'_>,
        provider: &str,
        refresh_token: &str,
        exclude_account_id: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let trimmed = refresh_token.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        // 使用 Rust `str::trim()` 比较（覆盖 \t/\r/\n/Unicode 空白，与 OAuth 刷新口径 100% 一致，
        // 避免 SQLite 默认 TRIM() 仅剥离 ASCII 空格导致的绕过）。
        let mut stmt = tx.prepare(
            "SELECT account_id, json_extract(extra, '$.refresh_token') FROM accounts \
             WHERE provider = ?1 AND disabled = 0 \
               AND (?2 IS NULL OR account_id <> ?2) \
             ORDER BY account_id ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![provider, exclude_account_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        for row in rows {
            let (aid, rt) = row?;
            if rt.as_deref().map(str::trim) == Some(trimmed) {
                return Ok(Some(aid));
            }
        }
        Ok(None)
    }

    /// 查询归一化代理 `host:port` 是否已被某个启用中的 Codex 账号占用（排除 `exclude_account_id`）。
    pub fn find_codex_proxy_conflict(
        &self,
        proxy_key: &str,
        exclude_account_id: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let conn = self.conn.lock();
        let owner = conn
            .query_row(
                "SELECT account_id FROM accounts \
                 WHERE provider = 'codex' AND disabled = 0 AND codex_proxy_key = ?1 \
                   AND (?2 IS NULL OR account_id <> ?2) \
                 ORDER BY account_id ASC LIMIT 1",
                rusqlite::params![proxy_key, exclude_account_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(owner)
    }

    /// 查询同一 `provider` 下是否已有其他启用中账号持有相同的 `refresh_token`（按 Rust `str::trim()` 归一化比较）。
    pub fn find_active_refresh_token_owner(
        &self,
        provider: &str,
        refresh_token: &str,
        exclude_account_id: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let trimmed = refresh_token.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT account_id, json_extract(extra, '$.refresh_token') FROM accounts \
             WHERE provider = ?1 AND disabled = 0 \
               AND (?2 IS NULL OR account_id <> ?2) \
             ORDER BY account_id ASC",
        )?;
        let rows = stmt.query_map(rusqlite::params![provider, exclude_account_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        for row in rows {
            let (aid, rt) = row?;
            if rt.as_deref().map(str::trim) == Some(trimmed) {
                return Ok(Some(aid));
            }
        }
        Ok(None)
    }

    /// 原子新增账号（单事务内校验 `account_id` 唯一、启用中 Codex 代理 `host:port` 唯一与
    /// 启用中 Codex `refresh_token` 唯一，彻底消除并发 check-then-write 竞态）。
    pub fn create_account_atomic(
        &self,
        account_id: &str,
        group_name: &str,
        provider: &str,
        max_concurrency: i64,
        disabled: bool,
        extra_json: &str,
    ) -> anyhow::Result<CreateAccountOutcome> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let exists: bool = tx
            .prepare_cached("SELECT 1 FROM accounts WHERE account_id = ?1")?
            .exists([account_id])?;
        if exists {
            return Ok(CreateAccountOutcome::AlreadyExists);
        }
        let extra_json = normalize_extra_credentials_json(provider, extra_json)?;
        // 纵深防御：新建账号落库前剥离值为 null 的服务端独占租约键，防止残留 `"egress_lease_id": null`
        // 导致后续管理台回传 extra 执行 PATCH 时触发 `reject_server_managed_egress_keys` 400。
        let extra_json = match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
            &extra_json,
        ) {
            Ok(mut map) => {
                let mut stripped = false;
                for key in gw_core::account::SERVER_MANAGED_EGRESS_EXTRA_KEYS {
                    if map.get(*key).is_some_and(serde_json::Value::is_null) {
                        map.remove(*key);
                        stripped = true;
                    }
                }
                if stripped {
                    serde_json::to_string(&map)?
                } else {
                    extra_json
                }
            }
            Err(_) => extra_json,
        };
        let proxy_key = codex_proxy_key_from_extra_json(provider, disabled, &extra_json);
        if provider.eq_ignore_ascii_case("codex") && !disabled {
            if let Some(ref key) = proxy_key {
                if let Some(owner) = Self::find_codex_proxy_conflict_in_tx(&tx, key, None)? {
                    return Ok(CreateAccountOutcome::CodexProxyConflict {
                        owner,
                        proxy_key: key.clone(),
                    });
                }
            }
            if let Some(rt) = refresh_token_from_extra_json(&extra_json) {
                if let Some(owner) =
                    Self::find_active_refresh_token_owner_in_tx(&tx, "codex", &rt, None)?
                {
                    return Ok(CreateAccountOutcome::DuplicateRefreshToken { owner });
                }
            }
        }
        tx.execute(
            "INSERT INTO accounts \
             (account_id, group_name, provider, max_concurrency, disabled, extra, codex_proxy_key) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                account_id,
                group_name,
                provider,
                max_concurrency.max(1),
                disabled as i64,
                extra_json,
                proxy_key,
            ],
        )?;
        if !group_name.is_empty() {
            tx.execute(
                "INSERT OR IGNORE INTO account_groups (account_id, group_name, priority) \
                 VALUES (?1, ?2, COALESCE(CAST(json_extract(?3, '$.priority') AS INTEGER), 100))",
                (account_id, group_name, &extra_json),
            )?;
        }
        tx.commit()?;
        Ok(CreateAccountOutcome::Created)
    }

    /// 严格新增账号;已存在返回 `false`。`extra_json` 须是合法 JSON 对象文本
    /// (调用方校验;此处只管落库)。
    ///
    /// 同时给归属组建一条成员边(组内优先级取 `extra.priority`,缺省 100)。
    /// **不建边的新号对所有客户都不可见**——账号在 `accounts` 里、却不在任何组的成员
    /// 集里,导入完看着一切正常但永远不会被选中,是最难查的一类"配了没生效"。
    pub fn create_account(
        &self,
        account_id: &str,
        group_name: &str,
        provider: &str,
        max_concurrency: i64,
        extra_json: &str,
    ) -> anyhow::Result<bool> {
        match self.create_account_atomic(
            account_id,
            group_name,
            provider,
            max_concurrency,
            false,
            extra_json,
        )? {
            CreateAccountOutcome::Created => Ok(true),
            CreateAccountOutcome::AlreadyExists => Ok(false),
            CreateAccountOutcome::CodexProxyConflict { owner, proxy_key } => {
                anyhow::bail!(
                    "Codex 账号 {account_id} 代理 {proxy_key} 已被启用中的账号 {owner} 占用"
                )
            }
            CreateAccountOutcome::DuplicateRefreshToken { owner } => {
                anyhow::bail!(
                    "Codex 账号 {account_id} 的 refresh_token 与启用中的账号 {owner} 重复"
                )
            }
        }
    }

    /// 部分更新(见 [`AccountPatch`]);`false` = 账号不存在。
    pub fn update_account(
        &self,
        account_id: &str,
        patch: &AccountPatch,
    ) -> anyhow::Result<UpdateAccountOutcome> {
        Ok(self
            .update_account_inner(
                account_id,
                patch,
                None,
                false,
                &EgressAdminUpdateOptions::default(),
            )?
            .0)
    }

    /// 管理编辑使用原始字段，不接受 handler 提前合成的旧账号快照。
    pub fn update_account_from_admin(
        &self,
        account_id: &str,
        patch: &AccountPatch,
        edit: AccountExtraEdit,
    ) -> anyhow::Result<UpdateAccountOutcome> {
        Ok(self
            .update_account_inner(
                account_id,
                patch,
                Some(edit),
                false,
                &EgressAdminUpdateOptions::default(),
            )?
            .0)
    }

    /// 管理端原子 PATCH（可选同事务 `restore` 清 suspend 生命周期并置 `disabled=0`）：
    /// 代理修改与恢复启用在同一 `IMMEDIATE` 事务内校验 Codex 代理与 refresh_token 唯一性后落库。
    pub fn update_and_restore_account_from_admin(
        &self,
        account_id: &str,
        patch: &AccountPatch,
        edit: Option<AccountExtraEdit>,
        restore: bool,
    ) -> anyhow::Result<UpdateAccountOutcome> {
        Ok(self
            .update_account_inner(
                account_id,
                patch,
                edit,
                restore,
                &EgressAdminUpdateOptions::default(),
            )?
            .0)
    }

    /// 管理端原子 PATCH + 租约 CAS + 旧租约 outbox 持久化登记。
    pub fn update_account_admin_atomic(
        &self,
        account_id: &str,
        patch: &AccountPatch,
        edit: Option<AccountExtraEdit>,
        restore: bool,
        opts: &EgressAdminUpdateOptions,
    ) -> anyhow::Result<(UpdateAccountOutcome, AdminUpdateLeaseDiff)> {
        self.update_account_inner(account_id, patch, edit, restore, opts)
    }

    /// 原子提交批量出口重均衡结果（仅传 `(account_id, new_proxy_url)`，绝不整块覆盖 `extra`）：
    /// 在单次 `IMMEDIATE` 事务内读取每个账号的最新 `extra` 并仅更新 `proxy` 键（保留并发 OAuth
    /// 刷新的 `refresh_token` 或无关 PATCH 字段），校验全量启用中 Codex 账号（含未改动/被跳过行）
    /// 代理合法且无撞车，支持 `A <-> B` 互换并全成全败。
    pub fn apply_egress_rebalance_atomic(
        &self,
        assignments: &[(String, String)],
    ) -> anyhow::Result<()> {
        self.apply_egress_rebalance_atomic_with_opts(assignments, false, true)
    }

    /// 原子提交批量出口重均衡结果，支持区分 `only_unassigned`（防止全量重均衡静默覆盖 Kilo 专属出口）。
    pub fn apply_egress_rebalance_atomic_with_opts(
        &self,
        assignments: &[(String, String)],
        only_unassigned: bool,
        _include_google_plan: bool,
    ) -> anyhow::Result<()> {
        if assignments.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let assign_map: HashMap<&str, &str> = assignments
            .iter()
            .map(|(id, proxy)| (id.as_str(), proxy.as_str()))
            .collect();

        let mut stmt = tx.prepare(
            "SELECT account_id, provider, disabled, extra FROM accounts ORDER BY account_id ASC",
        )?;
        let existing_rows: Vec<(String, String, bool, String)> = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? != 0,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<Result<_, _>>()?;
        drop(stmt);

        let mut final_codex_keys: HashMap<String, String> = HashMap::new();
        let mut resolved_updates: Vec<(String, String, Option<String>)> = Vec::new();
        for (account_id, provider, disabled, current_extra) in existing_rows {
            let final_extra = match assign_map.get(account_id.as_str()) {
                Some(new_proxy) => {
                    let trimmed = new_proxy.trim();
                    let mut map: std::collections::BTreeMap<String, serde_json::Value> =
                        serde_json::from_str(&current_extra).unwrap_or_default();
                    let on_node = map
                        .get(gw_core::node::NODE_EXTRA_KEY)
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty());
                    if on_node && !trimmed.is_empty() {
                        anyhow::bail!("号 {account_id} 在子机上，不能设出口代理");
                    }
                    let has_managed_egress_lease = map
                        .get("egress_lease_id")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty())
                        || map
                            .get("google_plan_egress_lease_id")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| !s.trim().is_empty());
                    if has_managed_egress_lease {
                        anyhow::bail!(
                            "出口重均衡冲突：账号 {account_id} 已绑定外部 gw-egress 永久租约，禁止旧版重均衡覆盖"
                        );
                    }
                    if !only_unassigned && provider.eq_ignore_ascii_case("kilo") {
                        anyhow::bail!(
                            "出口重均衡冲突：Kilo 账号 {account_id} 已绑定专属出口，禁止全量重均衡静默切换出口 IP"
                        );
                    }
                    if trimmed.is_empty() {
                        map.remove("proxy");
                    } else {
                        map.insert(
                            "proxy".to_owned(),
                            serde_json::Value::String(trimmed.to_owned()),
                        );
                    }
                    serde_json::to_string(&map)?
                }
                None => current_extra,
            };
            let key = if provider.eq_ignore_ascii_case("codex") && !disabled {
                if assign_map.contains_key(account_id.as_str()) {
                    let k = validate_codex_proxy_in_extra_json(&final_extra)
                        .map_err(|reason| anyhow::anyhow!("Codex 账号 {account_id} {reason}"))?;
                    Some(k)
                } else {
                    codex_proxy_key_from_extra_json(&provider, disabled, &final_extra)
                }
            } else {
                None
            };
            if provider.eq_ignore_ascii_case("codex") && !disabled {
                if let Some(ref k) = key {
                    if let Some(owner) = final_codex_keys.get(k) {
                        anyhow::bail!(
                            "出口重均衡冲突：Codex 账号 {account_id} 与 {owner} 均落到同一代理 {k}"
                        );
                    }
                    final_codex_keys.insert(k.clone(), account_id.clone());
                }
            }
            if assign_map.contains_key(account_id.as_str()) {
                resolved_updates.push((account_id, final_extra, key));
            }
        }

        // 先清掉本次待改行的 codex_proxy_key，确保 A <-> B 互换不触发部分唯一索引中间态冲突。
        for (account_id, _, _) in &resolved_updates {
            tx.execute(
                "UPDATE accounts SET codex_proxy_key = NULL WHERE account_id = ?1",
                [account_id],
            )?;
        }
        for (account_id, final_extra, key) in &resolved_updates {
            tx.execute(
                "UPDATE accounts SET extra = ?1, codex_proxy_key = ?2 WHERE account_id = ?3",
                rusqlite::params![final_extra, key, account_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn enqueue_pending_release_in_tx(
        tx: &rusqlite::Transaction<'_>,
        lease_id: &str,
        context: &str,
        last_error: Option<&str>,
    ) -> rusqlite::Result<()> {
        let lid = lease_id.trim();
        if lid.is_empty() {
            return Ok(());
        }
        tx.execute(
            "INSERT INTO egress_pending_releases (lease_id, context, last_error) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT(lease_id) DO UPDATE SET \
             context = excluded.context, \
             last_error = COALESCE(excluded.last_error, egress_pending_releases.last_error)",
            rusqlite::params![lid, context, last_error],
        )?;
        Ok(())
    }

    /// 向持久化待释放队列登记一条外部代理池租约（幂等 upsert）。
    pub fn enqueue_egress_pending_release(
        &self,
        lease_id: &str,
        context: &str,
        last_error: Option<&str>,
    ) -> anyhow::Result<()> {
        let lid = lease_id.trim();
        if lid.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        Self::enqueue_pending_release_in_tx(&tx, lid, context, last_error)?;
        tx.commit()?;
        Ok(())
    }

    /// 原子登记一次远端释放失败：首次插入即写 `attempts = 1`，冲突时原子递增并刷新 `last_error` / `last_attempt_at`（M2）。
    pub fn enqueue_egress_pending_release_failed(
        &self,
        lease_id: &str,
        context: &str,
        last_error: &str,
    ) -> anyhow::Result<()> {
        let lid = lease_id.trim();
        if lid.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO egress_pending_releases (lease_id, context, attempts, last_error, last_attempt_at) \
             VALUES (?1, ?2, 1, ?3, CAST(strftime('%s','now') AS INTEGER)) \
             ON CONFLICT(lease_id) DO UPDATE SET \
             context = excluded.context, \
             attempts = egress_pending_releases.attempts + 1, \
             last_error = excluded.last_error, \
             last_attempt_at = excluded.last_attempt_at",
            rusqlite::params![lid, context, last_error],
        )?;
        Ok(())
    }

    /// 返回持久化待释放队列中全部租约 ID 集合（用于 `sync-existing` 过滤待释放租约，H2）。
    pub fn list_egress_pending_release_ids(&self) -> anyhow::Result<HashSet<String>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached("SELECT lease_id FROM egress_pending_releases")?;
        let ids = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<HashSet<_>, _>>()?;
        Ok(ids)
    }

    /// 列出待补偿释放的外部代理池租约：按重试次数与最近尝试时间升序轮转，防止反复失败的旧条目饿死新任务（M3）。
    pub fn list_egress_pending_releases(
        &self,
        limit: usize,
    ) -> anyhow::Result<Vec<PendingEgressRelease>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT lease_id, context, created_at, attempts, last_error \
             FROM egress_pending_releases \
             ORDER BY attempts ASC, COALESCE(last_attempt_at, 0) ASC, created_at ASC \
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map([limit.max(1) as i64], |r| {
                Ok(PendingEgressRelease {
                    lease_id: r.get(0)?,
                    context: r.get(1)?,
                    created_at: r.get(2)?,
                    attempts: r.get(3)?,
                    last_error: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 远端确认释放后从持久化队列移除该租约。
    pub fn remove_egress_pending_release(&self, lease_id: &str) -> anyhow::Result<()> {
        let lid = lease_id.trim();
        if lid.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM egress_pending_releases WHERE lease_id = ?1",
            [lid],
        )?;
        Ok(())
    }

    /// 记录一次补偿释放失败（递增重试次数、记录最近尝试时间并保留脱敏错误摘要）。
    pub fn record_egress_pending_release_failure(
        &self,
        lease_id: &str,
        last_error: &str,
    ) -> anyhow::Result<()> {
        let lid = lease_id.trim();
        if lid.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE egress_pending_releases \
             SET attempts = attempts + 1, last_error = ?2, last_attempt_at = CAST(strftime('%s','now') AS INTEGER) \
             WHERE lease_id = ?1",
            rusqlite::params![lid, last_error],
        )?;
        Ok(())
    }

    /// `sync-existing` 专用原子条件元数据回填：
    /// 在 SQLite `IMMEDIATE` 事务内核对目标租约不在 `egress_pending_releases` 待释放队列中、
    /// 账号实例 (`created_at`)、启用态 (`disabled == 0`)、原代理 URL 未漂移且原租约 ID 未被并发改写后，
    /// 仅合并服务端 `egress_*` / 缺省 `timezone` 键，绝不改写代理 URL 或凭据，也不触发 `normalize_extra_credentials_json`。
    #[allow(clippy::too_many_arguments)]
    pub fn merge_account_egress_metadata_cas(
        &self,
        account_id: &str,
        expected_created_at: i64,
        proxy_key: &str,
        expected_proxy: &str,
        lease_id_key: &str,
        expected_lease_id: Option<&str>,
        patch: &serde_json::Map<String, serde_json::Value>,
    ) -> anyhow::Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(target_lease_id) = extra_map_nonempty_str(patch, lease_id_key) {
            let in_outbox: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM egress_pending_releases WHERE lease_id = ?1)",
                [target_lease_id],
                |r| Ok(r.get::<_, i64>(0)? != 0),
            )?;
            if in_outbox {
                return Ok(false);
            }
        }
        let current: Option<(i64, bool, String)> = tx
            .query_row(
                "SELECT created_at, disabled, extra FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?)),
            )
            .optional()?;
        let Some((created_at, disabled, current_extra)) = current else {
            return Ok(false);
        };
        if created_at != expected_created_at || disabled {
            return Ok(false);
        }
        let mut map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&current_extra)?;
        if extra_map_nonempty_str(&map, proxy_key) != Some(expected_proxy.trim()) {
            return Ok(false);
        }
        if extra_map_nonempty_str(&map, lease_id_key)
            != expected_lease_id.map(str::trim).filter(|s| !s.is_empty())
        {
            return Ok(false);
        }
        // 只允许写服务端独占的租约元数据;`timezone` 等会上线的字段一律不经此通道写入(PR #4 F1)。
        for (k, v) in patch {
            if !gw_core::account::SERVER_MANAGED_EGRESS_EXTRA_KEYS.contains(&k.as_str()) {
                continue;
            }
            map.insert(k.clone(), v.clone());
        }
        tx.execute(
            "UPDATE accounts SET extra = ?1 WHERE account_id = ?2",
            rusqlite::params![serde_json::to_string(&map)?, account_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    fn update_account_inner(
        &self,
        account_id: &str,
        patch: &AccountPatch,
        edit: Option<AccountExtraEdit>,
        restore: bool,
        opts: &EgressAdminUpdateOptions,
    ) -> anyhow::Result<(UpdateAccountOutcome, AdminUpdateLeaseDiff)> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current_row: Option<(i64, String, bool, String)> = tx
            .query_row(
                "SELECT created_at, provider, disabled, extra FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)? != 0,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((current_created_at, provider, current_disabled, current_extra)) = current_row
        else {
            return Ok((UpdateAccountOutcome::NotFound, AdminUpdateLeaseDiff::default()));
        };

        let current_map_for_cas: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&current_extra).unwrap_or_default();
        let before_primary_lease_id =
            extra_map_nonempty_str(&current_map_for_cas, "egress_lease_id").map(str::to_string);
        let before_gp_lease_id =
            extra_map_nonempty_str(&current_map_for_cas, "google_plan_egress_lease_id")
                .map(str::to_string);
        if let Some(expected) = &opts.expected_state {
            if current_created_at != expected.created_at
                || before_primary_lease_id != expected.primary_lease_id
                || before_gp_lease_id != expected.gp_lease_id
            {
                return Ok((
                    UpdateAccountOutcome::LeaseConflict,
                    AdminUpdateLeaseDiff::default(),
                ));
            }
        }

        let mut sets: Vec<&str> = Vec::new();
        let mut params: Vec<Value> = Vec::new();
        if let Some(g) = &patch.group_name {
            sets.push("group_name = ?");
            params.push(Value::Text(g.clone()));
        }
        if let Some(m) = patch.max_concurrency {
            sets.push("max_concurrency = ?");
            params.push(Value::Integer(m.max(1)));
        }
        let final_disabled = if restore {
            false
        } else {
            patch.disabled.unwrap_or(current_disabled)
        };
        if restore || patch.disabled.is_some() {
            sets.push("disabled = ?");
            params.push(Value::Integer(final_disabled as i64));
        }

        let mut lease_diff = AdminUpdateLeaseDiff::default();
        let final_extra = if patch.extra.is_some() || opts.unbind_google_plan {
            if let Some(edit) =
                edit.or_else(|| opts.unbind_google_plan.then_some(AccountExtraEdit::Merge))
            {
                let input_map: serde_json::Map<String, serde_json::Value> = match &patch.extra {
                    Some(input) => serde_json::from_str(input)?,
                    None => serde_json::Map::new(),
                };
                let is_masked_sentinel = |key: &str, value: &serde_json::Value| {
                    value.as_str().is_some_and(|s| {
                        s.starts_with("***")
                            || ((key == "proxy" || key == "google_plan_proxy")
                                && s.contains(":***@"))
                    })
                };
                let current_map: serde_json::Map<String, serde_json::Value> =
                    match serde_json::from_str(&current_extra) {
                        Ok(current) => current,
                        Err(_)
                            if matches!(
                                edit,
                                AccountExtraEdit::Replace {
                                    allow_credential_drop: true
                                }
                            ) && !input_map
                                .iter()
                                .any(|(k, v)| is_masked_sentinel(k, v)) =>
                        {
                            // 显式授权替换损坏数据；没有哨兵需要恢复旧值。
                            serde_json::Map::new()
                        }
                        Err(e) => return Err(e.into()),
                    };
                let mut resolved = match edit {
                    AccountExtraEdit::Merge => current_map.clone(),
                    AccountExtraEdit::Replace { .. } => serde_json::Map::new(),
                };
                let input_touched_primary_lease = input_map.contains_key("egress_lease_id");
                let input_touched_gp_lease = input_map.contains_key("google_plan_egress_lease_id");
                // 记录原始入参是否显式提供了新的明文非空访问令牌（排除打码哨兵 `***...`）。
                let explicit_access_token = input_map
                    .get("access_token")
                    .is_some_and(|v| !v.is_null() && !is_masked_sentinel("access_token", v));
                let explicit_gp_access_token = input_map
                    .get("google_plan_access_token")
                    .is_some_and(|v| {
                        !v.is_null() && !is_masked_sentinel("google_plan_access_token", v)
                    });
                for (key, value) in input_map {
                    // `google_plan_rev` 与 `rt_dead_fp` 由服务端独占维护，忽略管理面调用方任意传入值。
                    if key == gw_core::account::GOOGLE_PLAN_REV_KEY
                        || key == gw_core::account::RT_DEAD_FP_KEY
                    {
                        continue;
                    }
                    if is_masked_sentinel(&key, &value) {
                        if let Some(value) = current_map.get(&key) {
                            resolved.insert(key, value.clone());
                        }
                    } else if value.is_null()
                        && gw_core::account::SERVER_MANAGED_EGRESS_EXTRA_KEYS
                            .contains(&key.as_str())
                    {
                        // 服务端独占租约键显式传 null 时彻底移除键本身，避免残留 `"egress_lease_id": null`
                        // 导致后续 PATCH 回传 extra 触发 reject_server_managed_egress_keys 400。
                        resolved.remove(&key);
                    } else {
                        resolved.insert(key, value);
                    }
                }
                // Replace 模式下若解析掩码后代理未实际变化，自动保留服务端独占的租约元数据，
                // 避免旧客户端 Replace + 掩码代理把 egress_lease_id 静默洗掉。
                if matches!(edit, AccountExtraEdit::Replace { .. }) {
                    if !input_touched_primary_lease
                        && extra_map_nonempty_str(&resolved, "proxy")
                            == extra_map_nonempty_str(&current_map, "proxy")
                    {
                        for k in ["egress_lease_id", "egress_proxy_id", "egress_geo"] {
                            if let Some(v) = current_map.get(k) {
                                resolved.insert(k.to_string(), v.clone());
                            }
                        }
                    }
                    if !opts.unbind_google_plan
                        && !input_touched_gp_lease
                        && extra_map_nonempty_str(&resolved, "google_plan_proxy")
                            == extra_map_nonempty_str(&current_map, "google_plan_proxy")
                    {
                        for k in [
                            "google_plan_egress_lease_id",
                            "google_plan_egress_proxy_id",
                            "google_plan_egress_geo",
                        ] {
                            if let Some(v) = current_map.get(k) {
                                resolved.insert(k.to_string(), v.clone());
                            }
                        }
                    }
                }
                // 若代理已发生实际变化且未写入新租约，自动清掉过期的租约元数据。
                if !input_touched_primary_lease
                    && extra_map_nonempty_str(&resolved, "proxy")
                        != extra_map_nonempty_str(&current_map, "proxy")
                {
                    for k in ["egress_lease_id", "egress_proxy_id", "egress_geo"] {
                        resolved.remove(k);
                    }
                }
                if !opts.unbind_google_plan
                    && !input_touched_gp_lease
                    && extra_map_nonempty_str(&resolved, "google_plan_proxy")
                        != extra_map_nonempty_str(&current_map, "google_plan_proxy")
                {
                    for k in [
                        "google_plan_egress_lease_id",
                        "google_plan_egress_proxy_id",
                        "google_plan_egress_geo",
                    ] {
                        resolved.remove(k);
                    }
                }
                // Replace 模式下也先继承原有 google_plan_rev（若 3P 凭据/绑定有变化下方由 Store 统一推进）。
                match current_map.get(gw_core::account::GOOGLE_PLAN_REV_KEY) {
                    Some(prev_rev) => {
                        resolved.insert(
                            gw_core::account::GOOGLE_PLAN_REV_KEY.to_string(),
                            prev_rev.clone(),
                        );
                    }
                    None => {
                        resolved.remove(gw_core::account::GOOGLE_PLAN_REV_KEY);
                    }
                }
                // 同事务原子解绑 AGY 内置 3P：移除全部 google_plan_* 键、推进 rev、清理 nonce。
                if opts.unbind_google_plan {
                    for key in gw_core::account::GOOGLE_PLAN_ALL_EXTRA_KEYS {
                        resolved.remove(*key);
                    }
                    let next_rev = next_google_plan_rev(
                        current_map.get(gw_core::account::GOOGLE_PLAN_REV_KEY),
                    );
                    resolved.insert(
                        gw_core::account::GOOGLE_PLAN_REV_KEY.to_string(),
                        serde_json::Value::String(next_rev),
                    );
                }
                let rotated_refresh_token = {
                    let new_rt = extra_map_nonempty_str(&resolved, "refresh_token");
                    let old_rt = extra_map_nonempty_str(&current_map, "refresh_token");
                    new_rt.is_some() && new_rt != old_rt
                };
                // 服务端独占保护 `rt_dead_fp`：未更换 refresh_token 时无论 Replace/Merge 一律保留原值，
                // 防止常规 PATCH 静默洗掉持久化锁存；换绑新 refresh_token 时自动清除旧指纹。
                if rotated_refresh_token {
                    resolved.remove(gw_core::account::RT_DEAD_FP_KEY);
                } else if let Some(prev_dead_fp) = current_map
                    .get(gw_core::account::RT_DEAD_FP_KEY)
                    .filter(|v| !v.is_null())
                {
                    resolved.insert(
                        gw_core::account::RT_DEAD_FP_KEY.to_string(),
                        prev_dead_fp.clone(),
                    );
                } else {
                    resolved.remove(gw_core::account::RT_DEAD_FP_KEY);
                }
                let rotated_standalone_dpop = matches!(provider.as_str(), "google-plan" | "kilo")
                    && extra_map_nonempty_str(&resolved, "dpop_key")
                        != extra_map_nonempty_str(&current_map, "dpop_key");
                // 根凭据轮换时清空旧 AT 对独立 google-plan / kilo 号生效(DPoP 绑定的 RT/密钥换根后旧 AT 须立即重刷);
                // 其余 provider 同 main:改 RT 保留现有 access_token / expires_at(审查 S4)。
                let rotated_primary_credential = matches!(provider.as_str(), "google-plan" | "kilo")
                    && (rotated_refresh_token || rotated_standalone_dpop);
                let rotated_gp_credential = ["google_plan_refresh_token", "google_plan_dpop_key"]
                    .iter()
                    .any(|k| {
                        extra_map_nonempty_str(&resolved, k)
                            != extra_map_nonempty_str(&current_map, k)
                    });
                if rotated_primary_credential && !explicit_access_token {
                    resolved.remove("access_token");
                    resolved.remove("expires_at");
                }
                if rotated_gp_credential && !explicit_gp_access_token {
                    resolved.remove("google_plan_access_token");
                    resolved.remove("google_plan_expires_at");
                }
                let standalone_gp_changed = provider == "google-plan"
                    && (rotated_primary_credential
                        || [
                            "refresh_token",
                            "dpop_key",
                            "access_token",
                            "expires_at",
                            "auth_issued_at",
                            "sub",
                            "email",
                        ]
                        .iter()
                        .any(|k| resolved.get(*k) != current_map.get(*k)));
                let gp_credential_or_binding_changed = !opts.unbind_google_plan
                    && (standalone_gp_changed
                        || rotated_gp_credential
                        || extra_map_has_google_plan_binding(&resolved)
                            != extra_map_has_google_plan_binding(&current_map)
                        || gw_core::account::GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS
                            .iter()
                            .any(|k| resolved.get(*k) != current_map.get(*k))
                        || ["google_plan_sub", "google_plan_email"]
                            .iter()
                            .any(|k| resolved.get(*k) != current_map.get(*k)));
                if gp_credential_or_binding_changed {
                    let next_rev = next_google_plan_rev(
                        current_map.get(gw_core::account::GOOGLE_PLAN_REV_KEY),
                    );
                    resolved.insert(
                        gw_core::account::GOOGLE_PLAN_REV_KEY.to_string(),
                        serde_json::Value::String(next_rev),
                    );
                }
                // 号所属子机只在上号时写一次:Replace 编辑没带这个键时保留原值,
                // 想改成别的值(含从无到有、从有到无)一律拒绝；且禁止子机号与代理共存。
                {
                    let node_of = |m: &serde_json::Map<String, serde_json::Value>| {
                        m.get(gw_core::node::NODE_EXTRA_KEY)
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    };
                    let before = node_of(&current_map);
                    if before.is_some() && !resolved.contains_key(gw_core::node::NODE_EXTRA_KEY) {
                        if let Some(v) = current_map.get(gw_core::node::NODE_EXTRA_KEY) {
                            resolved.insert(gw_core::node::NODE_EXTRA_KEY.to_string(), v.clone());
                        }
                    }
                    let after_node = node_of(&resolved);
                    if after_node != before {
                        return Ok((
                            UpdateAccountOutcome::NodeLocked,
                            AdminUpdateLeaseDiff::default(),
                        ));
                    }
                    if after_node.is_some() && extra_map_nonempty_str(&resolved, "proxy").is_some()
                    {
                        return Ok((
                            UpdateAccountOutcome::ProxyAlignmentConflict(
                                "子机上的号用子机本机 IP 直连，不能设出口代理".to_string(),
                            ),
                            AdminUpdateLeaseDiff::default(),
                        ));
                    }
                }
                if let AccountExtraEdit::Replace {
                    allow_credential_drop: false,
                } = edit
                {
                    for key in [
                        "access_token",
                        "refresh_token",
                        "dpop_key",
                        "google_plan_access_token",
                        "google_plan_refresh_token",
                        "google_plan_dpop_key",
                    ] {
                        if (key == "access_token" && rotated_primary_credential)
                            || (key == "google_plan_access_token" && rotated_gp_credential)
                            || (opts.unbind_google_plan && key.starts_with("google_plan_"))
                        {
                            continue;
                        }
                        let nonempty = |v: Option<&serde_json::Value>| {
                            v.and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty())
                        };
                        if nonempty(current_map.get(key)) && !nonempty(resolved.get(key)) {
                            return Ok((
                                UpdateAccountOutcome::CredentialDrop { field: key.into() },
                                AdminUpdateLeaseDiff::default(),
                            ));
                        }
                    }
                }
                // H2 原子校验：AGY 主通道启用时，禁止 google_plan_proxy 偏离宿主 proxy（防并发 PATCH 写入双 IP 分裂）。
                if provider == "agy" {
                    if let Err(msg) = gw_core::account::validate_google_plan_proxy_alignment(
                        extra_map_is_agy_channel_disabled(&resolved),
                        extra_map_nonempty_str(&resolved, "proxy"),
                        extra_map_nonempty_str(&resolved, "google_plan_proxy"),
                    ) {
                        return Ok((
                            UpdateAccountOutcome::ProxyAlignmentConflict(msg.to_string()),
                            AdminUpdateLeaseDiff::default(),
                        ));
                    }
                }
                let after_primary_lease_id =
                    extra_map_nonempty_str(&resolved, "egress_lease_id").map(str::to_string);
                let after_gp_lease_id =
                    extra_map_nonempty_str(&resolved, "google_plan_egress_lease_id")
                        .map(str::to_string);
                if before_primary_lease_id != after_primary_lease_id {
                    lease_diff.released_primary_lease_id = before_primary_lease_id.clone();
                }
                if before_gp_lease_id != after_gp_lease_id {
                    lease_diff.released_gp_lease_id = before_gp_lease_id.clone();
                }
                let encoded =
                    normalize_extra_credentials_json(&provider, &serde_json::to_string(&resolved)?)?;
                sets.push("extra = ?");
                params.push(Value::Text(encoded.clone()));
                encoded
            } else {
                let input = patch.extra.as_deref().unwrap_or("{}");
                let encoded = normalize_extra_credentials_json(&provider, input)?;
                sets.push("extra = ?");
                params.push(Value::Text(encoded.clone()));
                encoded
            }
        } else {
            current_extra
        };

        // Codex 账号启用态下：同事务校验最终合并后的 HTTP(S) proxy 合法性、代理唯一性与 active refresh_token 唯一性。
        let final_proxy_key = if provider.eq_ignore_ascii_case("codex") && !final_disabled {
            match validate_codex_proxy_in_extra_json(&final_extra) {
                Ok(key) => {
                    if let Some(owner) =
                        Self::find_codex_proxy_conflict_in_tx(&tx, &key, Some(account_id))?
                    {
                        return Ok((
                            UpdateAccountOutcome::CodexProxyConflict {
                                owner,
                                proxy_key: key,
                            },
                            AdminUpdateLeaseDiff::default(),
                        ));
                    }
                    if let Some(rt) = refresh_token_from_extra_json(&final_extra) {
                        if let Some(owner) = Self::find_active_refresh_token_owner_in_tx(
                            &tx,
                            "codex",
                            &rt,
                            Some(account_id),
                        )? {
                            return Ok((
                                UpdateAccountOutcome::DuplicateRefreshToken { owner },
                                AdminUpdateLeaseDiff::default(),
                            ));
                        }
                    }
                    Some(key)
                }
                Err(reason) => {
                    return Ok((
                        UpdateAccountOutcome::InvalidCodexProxy { reason },
                        AdminUpdateLeaseDiff::default(),
                    ));
                }
            }
        } else {
            None
        };
        if restore || patch.disabled.is_some() || patch.extra.is_some() || opts.unbind_google_plan {
            sets.push("codex_proxy_key = ?");
            params.push(match final_proxy_key {
                Some(k) => Value::Text(k),
                None => Value::Null,
            });
        }

        // 换归属前先看:这个号参与的每个组里,**别的**成员归属谁?有一个对不上就整单拒绝。
        // 校验与写入必须同一事务 —— 否则并发的建边请求会插在检查与 UPDATE 之间。
        if let Some(incoming) = &patch.group_name {
            let conflict: Option<(String, String)> = tx
                .prepare_cached(
                    "SELECT m.group_name, a.group_name FROM account_groups m \
                     JOIN account_groups other ON other.group_name = m.group_name \
                     JOIN accounts a ON a.account_id = other.account_id \
                     WHERE m.account_id = ?1 AND other.account_id <> ?1 \
                     AND a.group_name <> ?2 ORDER BY m.group_name LIMIT 1",
                )?
                .query_row(rusqlite::params![account_id, incoming], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?;
            if let Some((group, existing)) = conflict {
                return Ok((
                    UpdateAccountOutcome::CrossOwner {
                        group,
                        existing,
                        incoming: incoming.clone(),
                    },
                    AdminUpdateLeaseDiff::default(),
                ));
            }
        }

        if sets.is_empty() && !restore {
            return Ok((UpdateAccountOutcome::Ok, AdminUpdateLeaseDiff::default()));
        }
        if !sets.is_empty() {
            params.push(Value::Text(account_id.to_string()));
            let sql = format!(
                "UPDATE accounts SET {} WHERE account_id = ?",
                sets.join(", ")
            );
            let changed = tx.execute(&sql, rusqlite::params_from_iter(params))?;
            if changed == 0 {
                return Ok((UpdateAccountOutcome::NotFound, AdminUpdateLeaseDiff::default()));
            }
        }
        if opts.unbind_google_plan {
            tx.execute(
                "DELETE FROM google_plan_dpop_nonces WHERE account_id = ?1",
                [account_id],
            )?;
        }
        if restore {
            tx.execute(
                "INSERT INTO account_lifecycle (account_id, suspend_streak, reason, retry_at, epoch, revision) \
                 VALUES (?1, 0, NULL, NULL, 1, 0) \
                 ON CONFLICT(account_id) DO UPDATE SET \
                 suspend_streak=0, reason=NULL, retry_at=NULL, \
                 epoch=account_lifecycle.epoch+1, revision=0",
                [account_id],
            )?;
        }
        if opts.enqueue_outbox {
            if let Some(ref lid) = lease_diff.released_primary_lease_id {
                Self::enqueue_pending_release_in_tx(
                    &tx,
                    lid,
                    "update_account_primary_proxy_changed",
                    None,
                )?;
            }
            if let Some(ref lid) = lease_diff.released_gp_lease_id {
                Self::enqueue_pending_release_in_tx(
                    &tx,
                    lid,
                    "update_account_gp_proxy_changed",
                    None,
                )?;
            }
        }
        tx.commit()?;
        Ok((UpdateAccountOutcome::Ok, lease_diff))
    }

    /// 原子读取并删除账号，返回实际被删除的完整 `AccountRow`（单事务防并发换代理后误释放旧租约），
    /// 同时将账号持有的 `egress_lease_id` / `google_plan_egress_lease_id` 同事务登记进待释放队列。
    pub fn delete_account_returning_row(
        &self,
        account_id: &str,
    ) -> anyhow::Result<Option<AccountRow>> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<AccountRow> = tx
            .query_row(
                &format!(
                    "SELECT {} FROM accounts WHERE account_id = ?1",
                    Self::ACCOUNT_COLS
                ),
                [account_id],
                Self::row_to_account,
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(None);
        };
        if let Ok(extra_map) =
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&row.extra)
        {
            if let Some(lid) = extra_map_nonempty_str(&extra_map, "egress_lease_id") {
                Self::enqueue_pending_release_in_tx(&tx, lid, "delete_account_primary", None)?;
            }
            if let Some(lid) = extra_map_nonempty_str(&extra_map, "google_plan_egress_lease_id") {
                Self::enqueue_pending_release_in_tx(&tx, lid, "delete_account_gp", None)?;
            }
        }
        tx.execute("DELETE FROM accounts WHERE account_id = ?1", [account_id])?;
        tx.execute(
            "DELETE FROM account_lifecycle WHERE account_id = ?1",
            [account_id],
        )?;
        tx.execute(
            "DELETE FROM google_plan_dpop_nonces WHERE account_id = ?1",
            [account_id],
        )?;
        tx.commit()?;
        Ok(Some(row))
    }

    /// 删除账号;`false` = 不存在。usage_records 历史归属不动;
    /// suspend 生命周期行同事务删除(否则重导同 id 会继承旧号的退役/冷却状态)。
    pub fn delete_account(&self, account_id: &str) -> anyhow::Result<bool> {
        Ok(self.delete_account_returning_row(account_id)?.is_some())
    }

    /// 读全部 suspend 生命周期行(worker 启动水合 + sync 周期对账用;
    /// 行数 = 有过 suspend 的号,规模小)。
    pub fn load_suspend_lifecycles(
        &self,
    ) -> anyhow::Result<std::collections::HashMap<String, gw_core::store::SuspendLifecycle>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT account_id, suspend_streak, reason, retry_at, epoch, revision FROM account_lifecycle",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                gw_core::store::SuspendLifecycle {
                    suspend_streak: r.get::<_, i64>(1)? as u32,
                    reason: r.get(2)?,
                    retry_at: r.get(3)?,
                    epoch: r.get(4)?,
                    revision: r.get(5)?,
                },
            ))
        })?;
        let mut out = std::collections::HashMap::new();
        for r in rows {
            let (id, lc) = r?;
            out.insert(id, lc);
        }
        Ok(out)
    }

    /// 持久化一次 suspend 生命周期状态转换。**全序条件写**:仅当 `(epoch, revision)`
    /// 比库内行**严格更新**才生效——epoch 由人工恢复递增(挡旧世代写),revision
    /// 由 worker 每次转换递增(挡同 epoch 的乱序 detached 写,对抗审查二轮阻断#1)。
    /// 返回 `false` = 竞态落败(调用方放弃本次写入,由 sync 对账收敛),不是错误。
    ///
    /// `set_disabled=true` 时同事务把 `accounts.disabled` 置 1(自动退役)——
    /// 且仅在条件写生效时才置,否则退役会被反写到一个刚被人工恢复的号上。
    ///
    /// INSERT 带 `WHERE EXISTS(accounts)`:删除账号后迟到的 detached 写不得为
    /// 不存在的账号重插孤儿行(对抗审查二轮中#4)。
    pub fn persist_suspend_lifecycle(
        &self,
        account_id: &str,
        lc: &gw_core::store::SuspendLifecycle,
        set_disabled: bool,
    ) -> anyhow::Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let applied = tx.execute(
            "INSERT INTO account_lifecycle (account_id, suspend_streak, reason, retry_at, epoch, revision) \
             SELECT ?1, ?2, ?3, ?4, ?5, ?6 \
             WHERE EXISTS (SELECT 1 FROM accounts WHERE account_id = ?1) \
             ON CONFLICT(account_id) DO UPDATE SET \
             suspend_streak=excluded.suspend_streak, reason=excluded.reason, \
             retry_at=excluded.retry_at, epoch=excluded.epoch, revision=excluded.revision \
             WHERE account_lifecycle.epoch < excluded.epoch \
                OR (account_lifecycle.epoch = excluded.epoch \
                    AND account_lifecycle.revision < excluded.revision)",
            rusqlite::params![
                account_id,
                lc.suspend_streak as i64,
                lc.reason,
                lc.retry_at,
                lc.epoch,
                lc.revision
            ],
        )? == 1;
        if applied && set_disabled {
            tx.execute(
                "UPDATE accounts SET disabled = 1, codex_proxy_key = NULL WHERE account_id = ?1",
                [account_id],
            )?;
        }
        tx.commit()?;
        Ok(applied)
    }

    /// 人工恢复(原子):解除配置停用 + 清 suspend 生命周期内容 + **epoch 递增、
    /// revision 归零**。行不删除(写清零行):worker 的 sync 对账靠「库 (epoch,revision)
    /// 比内存新」发现这次恢复,进而清运行态——即使该号只是运行态冷却
    /// (DB disabled 一直是 0,无配置翻转),恢复也能可靠送达 worker(对抗审查阻断#2)。
    pub fn restore_account(&self, account_id: &str) -> anyhow::Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<(String, String)> = tx
            .query_row(
                "SELECT provider, extra FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((provider, extra)) = current else {
            tx.rollback()?;
            return Ok(false);
        };
        let proxy_key = if provider.eq_ignore_ascii_case("codex") {
            let key = validate_codex_proxy_in_extra_json(&extra)
                .map_err(|reason| anyhow::anyhow!("无法恢复 Codex 账号 {account_id}：{reason}"))?;
            if let Some(owner) =
                Self::find_codex_proxy_conflict_in_tx(&tx, &key, Some(account_id))?
            {
                anyhow::bail!(
                    "无法恢复 Codex 账号 {account_id}：代理 {key} 已被启用中的账号 {owner} 占用"
                );
            }
            if let Some(rt) = refresh_token_from_extra_json(&extra) {
                if let Some(owner) = Self::find_active_refresh_token_owner_in_tx(
                    &tx,
                    "codex",
                    &rt,
                    Some(account_id),
                )? {
                    anyhow::bail!(
                        "无法恢复 Codex 账号 {account_id}：refresh_token 与启用中的账号 {owner} 重复"
                    );
                }
            }
            Some(key)
        } else {
            None
        };
        tx.execute(
            "UPDATE accounts SET disabled = 0, codex_proxy_key = ?1 WHERE account_id = ?2",
            rusqlite::params![proxy_key, account_id],
        )?;
        tx.execute(
            "INSERT INTO account_lifecycle (account_id, suspend_streak, reason, retry_at, epoch, revision) \
             VALUES (?1, 0, NULL, NULL, 1, 0) \
             ON CONFLICT(account_id) DO UPDATE SET \
             suspend_streak=0, reason=NULL, retry_at=NULL, \
             epoch=account_lifecycle.epoch+1, revision=0",
            [account_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// worker 刷新 token 后回写 extra(rolling refresh_token 持久化,
    /// 重启不丢);`false` = 账号不存在。
    pub fn update_account_extra(&self, account_id: &str, extra_json: &str) -> anyhow::Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<(String, bool)> = tx
            .query_row(
                "SELECT provider, disabled FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0)),
            )
            .optional()?;
        let Some((provider, disabled)) = current else {
            return Ok(false);
        };
        let normalized = normalize_extra_credentials_json(&provider, extra_json)?;
        let proxy_key = codex_proxy_key_from_extra_json(&provider, disabled, &normalized);
        if provider.eq_ignore_ascii_case("codex") && !disabled {
            if let Some(ref key) = proxy_key {
                if let Some(owner) =
                    Self::find_codex_proxy_conflict_in_tx(&tx, key, Some(account_id))?
                {
                    anyhow::bail!(
                        "Codex 账号 {account_id} 代理 {key} 已被启用中的账号 {owner} 占用"
                    );
                }
            }
            if let Some(rt) = refresh_token_from_extra_json(&normalized) {
                if let Some(owner) = Self::find_active_refresh_token_owner_in_tx(
                    &tx,
                    "codex",
                    &rt,
                    Some(account_id),
                )? {
                    anyhow::bail!(
                        "Codex 账号 {account_id} 的 refresh_token 与启用中的账号 {owner} 重复"
                    );
                }
            }
        }
        let changed = tx.execute(
            "UPDATE accounts SET extra = ?1, codex_proxy_key = ?2 WHERE account_id = ?3",
            rusqlite::params![normalized, proxy_key, account_id],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// **增量**合并 extra:只覆盖 `patch_json` 里出现的键,其余字段保持 DB 现值。
    /// worker 刷新回写用它而非整块替换——刷新只改 token 字段,整块替换会把并发的
    /// admin 修改(priority/region 等)用旧内存快照抹掉(对抗审查 Architect#4)。
    /// 事务内读-合-写,跨进程(router admin 写 vs worker 回写)原子。
    pub fn merge_account_extra(&self, account_id: &str, patch_json: &str) -> anyhow::Result<bool> {
        let patch: std::collections::BTreeMap<String, serde_json::Value> =
            serde_json::from_str(patch_json)?;
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<(String, bool, String)> = tx
            .query_row(
                "SELECT provider, disabled, extra FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? != 0,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((provider, disabled, current)) = current else {
            return Ok(false);
        };
        let mut merged: std::collections::BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&current).unwrap_or_default();
        let node_before = merged.get(gw_core::node::NODE_EXTRA_KEY).cloned();
        merged.extend(patch);
        // 定点合并同样不许改号所属子机,也不许给子机号配出口代理(子机号用子机本机 IP 直连;
        // 随机分配(池内逐轮洗牌,不做负载均衡)、定点改代理、导入合并都走这里,统一挡住)。
        let nonempty = |v: Option<&serde_json::Value>| {
            v.and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
        };
        if nonempty(node_before.as_ref()) != nonempty(merged.get(gw_core::node::NODE_EXTRA_KEY)) {
            anyhow::bail!("号 {account_id} 所属子机不可修改");
        }
        if nonempty(merged.get(gw_core::node::NODE_EXTRA_KEY)).is_some() && nonempty(merged.get("proxy")).is_some() {
            anyhow::bail!("号 {account_id} 在子机上,不能设出口代理");
        }
        let encoded = normalize_extra_credentials_json(&provider, &serde_json::to_string(&merged)?)?;
        let proxy_key = codex_proxy_key_from_extra_json(&provider, disabled, &encoded);
        if provider.eq_ignore_ascii_case("codex") && !disabled {
            if let Some(ref key) = proxy_key {
                if let Some(owner) =
                    Self::find_codex_proxy_conflict_in_tx(&tx, key, Some(account_id))?
                {
                    anyhow::bail!(
                        "Codex 账号 {account_id} 代理 {key} 已被启用中的账号 {owner} 占用"
                    );
                }
            }
            if let Some(rt) = refresh_token_from_extra_json(&encoded) {
                if let Some(owner) = Self::find_active_refresh_token_owner_in_tx(
                    &tx,
                    "codex",
                    &rt,
                    Some(account_id),
                )? {
                    anyhow::bail!(
                        "Codex 账号 {account_id} 的 refresh_token 与启用中的账号 {owner} 重复"
                    );
                }
            }
        }
        tx.execute(
            "UPDATE accounts SET extra = ?1, codex_proxy_key = ?2 WHERE account_id = ?3",
            rusqlite::params![encoded, proxy_key, account_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// 条件合并 worker 待写字段。管理员已改变同字段时采用 DB 值；主通道认证链与
    /// Google Plan (3P) 认证链各自整组比较、互不干扰，普通字段各自比较。
    /// 返回事务内实际归一化后的持久化值供内存收敛；None 表示账号已删除。
    pub fn apply_account_extra_changes(
        &self,
        account_id: &str,
        changes: &gw_core::account::ExtraChanges,
    ) -> anyhow::Result<Option<std::collections::BTreeMap<String, serde_json::Value>>> {
        use gw_core::account::{
            GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS, GOOGLE_PLAN_EXTRA_PREFIX,
            PRIMARY_CREDENTIAL_EXTRA_KEYS,
        };
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current_row: Option<(String, bool, String)> = tx
            .query_row(
                "SELECT provider, disabled, extra FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? != 0,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((provider, disabled, current)) = current_row else {
            return Ok(None);
        };
        let is_codex = provider.eq_ignore_ascii_case("codex");
        let mut current: std::collections::BTreeMap<String, serde_json::Value> = serde_json::from_str(&current)?;
        // 投影与 worker 侧剥离 JSON `null`（视作缺失），比较时须把 `Some(Value::Null)` 与 `None` 归一，
        // 避免 DB 中残留 `"google_plan_access_token": null` 导致每轮刷新都误判 conflict 丢弃新凭据。
        fn norm_opt(v: Option<&serde_json::Value>) -> Option<&serde_json::Value> {
            v.filter(|val| !val.is_null())
        }
        // 对 Codex 凭据字段比较归一化（`str::trim()`）后的值，防止并发 admin 归一化与刷新旋转产生假冲突而丢弃新 refresh_token。
        let values_match = |key: &str, a: Option<&serde_json::Value>, b: Option<&serde_json::Value>| -> bool {
            let a = norm_opt(a);
            let b = norm_opt(b);
            if is_codex && matches!(key, "refresh_token" | "access_token" | "id_token") {
                match (a.and_then(|v| v.as_str()), b.and_then(|v| v.as_str())) {
                    (Some(sa), Some(sb)) => sa.trim() == sb.trim(),
                    _ => a == b,
                }
            } else {
                a == b
            }
        };
        let chain_conflict = |keys: &[&str]| {
            let matches = |target: bool| changes.iter()
                .filter(|(key, _)| keys.contains(&key.as_str()))
                .all(|(key, change)| values_match(key, current.get(key), if target { change.value.as_ref() } else { change.previous.as_ref() }));
            !matches(false) && !matches(true)
        };
        let primary_conflict = chain_conflict(PRIMARY_CREDENTIAL_EXTRA_KEYS);
        let google_plan_conflict = chain_conflict(GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS);
        for (key, change) in changes {
            let is_primary = PRIMARY_CREDENTIAL_EXTRA_KEYS.contains(&key.as_str());
            let is_google_plan = GOOGLE_PLAN_CREDENTIAL_EXTRA_KEYS.contains(&key.as_str());
            if is_primary && primary_conflict {
                continue;
            }
            if is_google_plan && google_plan_conflict {
                continue;
            }
            if change.requires_credentials {
                let relevant_conflict = if key.starts_with(GOOGLE_PLAN_EXTRA_PREFIX) {
                    google_plan_conflict
                } else {
                    primary_conflict
                };
                if relevant_conflict {
                    continue;
                }
            }
            if !values_match(key, current.get(key), change.previous.as_ref())
                && !values_match(key, current.get(key), change.value.as_ref())
            {
                continue;
            }
            match &change.value {
                Some(value)
                    if key.as_str() == gw_core::account::RT_DEAD_FP_KEY && value.is_null() =>
                {
                    current.remove(key);
                }
                Some(value) => {
                    current.insert(key.clone(), value.clone());
                }
                None => {
                    current.remove(key);
                }
            }
        }
        let encoded = normalize_extra_credentials_json(&provider, &serde_json::to_string(&current)?)?;
        let normalized_map: std::collections::BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&encoded)?;
        let proxy_key = codex_proxy_key_from_extra_json(&provider, disabled, &encoded);
        if is_codex && !disabled {
            if let Some(ref key) = proxy_key {
                if let Some(owner) =
                    Self::find_codex_proxy_conflict_in_tx(&tx, key, Some(account_id))?
                {
                    anyhow::bail!(
                        "Codex 账号 {account_id} 代理 {key} 已被启用中的账号 {owner} 占用"
                    );
                }
            }
            if let Some(rt) = refresh_token_from_extra_json(&encoded) {
                if let Some(owner) = Self::find_active_refresh_token_owner_in_tx(
                    &tx,
                    "codex",
                    &rt,
                    Some(account_id),
                )? {
                    anyhow::bail!(
                        "Codex 账号 {account_id} 的 refresh_token 与启用中的账号 {owner} 重复"
                    );
                }
            }
        }
        tx.execute(
            "UPDATE accounts SET extra = ?1, codex_proxy_key = ?2 WHERE account_id = ?3",
            rusqlite::params![encoded, proxy_key, account_id],
        )?;
        tx.commit()?;
        Ok(Some(normalized_map))
    }

    // ───────── Google Plan (3P) 凭据绑定 / 续签 / 导入合并 ─────────

    /// `owner` 下是否存在已启用且绑定了有效 Google Plan (3P) 凭据的账号：
    /// 独立 `google-plan` 账号，或挂载了非空 `google_plan_refresh_token` + `google_plan_dpop_key`
    /// 且未关闭 `google_plan_enabled` 的 `agy` 账号。
    pub fn has_google_plan_bound_in_owner(&self, owner: &str) -> anyhow::Result<bool> {
        let conn = self.conn.lock();
        let exists: bool = conn
            .prepare_cached(
                "SELECT 1 FROM accounts \
                 WHERE group_name = ?1 AND disabled = 0 AND ( \
                     provider = 'google-plan' \
                     OR ( \
                         provider = 'agy' \
                         AND json_valid(extra) \
                         AND typeof(json_extract(extra, '$.google_plan_refresh_token')) = 'text' \
                         AND TRIM(json_extract(extra, '$.google_plan_refresh_token')) <> '' \
                         AND typeof(json_extract(extra, '$.google_plan_dpop_key')) = 'text' \
                         AND TRIM(json_extract(extra, '$.google_plan_dpop_key')) <> '' \
                         AND COALESCE(json_extract(extra, '$.google_plan_enabled'), 1) != 0 \
                     ) \
                 ) LIMIT 1",
            )?
            .exists([owner])?;
        Ok(exists)
    }

    /// 原子移除指定账号 `accounts.extra` 中全部 Google Plan (3P) 相关键，并推进
    /// `google_plan_rev` 修订号以阻断解绑前发起的并发 OAuth 会话回写；账号不存在返回 `false`。
    pub fn unbind_google_plan(&self, account_id: &str) -> anyhow::Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<String> = tx
            .query_row(
                "SELECT extra FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(current) = current else {
            return Ok(false);
        };
        let mut map: std::collections::BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&current).map_err(|e| {
                anyhow::anyhow!("账号 {account_id} 的 extra JSON 已损坏，拒绝解绑写入: {e}")
            })?;
        let next_rev = next_google_plan_rev(map.get(gw_core::account::GOOGLE_PLAN_REV_KEY));
        for key in gw_core::account::GOOGLE_PLAN_ALL_EXTRA_KEYS {
            map.remove(*key);
        }
        map.insert(
            gw_core::account::GOOGLE_PLAN_REV_KEY.to_string(),
            serde_json::Value::String(next_rev),
        );
        tx.execute(
            "UPDATE accounts SET extra = ?1 WHERE account_id = ?2",
            (serde_json::to_string(&map)?, account_id),
        )?;
        tx.execute(
            "DELETE FROM google_plan_dpop_nonces WHERE account_id = ?1",
            [account_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// 原子校验并写入 AGY 内置 3P (`google_plan_*`) 绑定凭据。
    #[allow(clippy::too_many_arguments)]
    pub fn bind_google_plan_if_rev(
        &self,
        account_id: &str,
        expected_group: &str,
        expected_proxy: Option<&str>,
        expected_created_at: Option<i64>,
        expected_gp_rev: Option<&str>,
        expected_was_bound: bool,
        gp_fields: &serde_json::Map<String, serde_json::Value>,
    ) -> anyhow::Result<GooglePlanBindOutcome> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<(String, String, i64, String)> = tx
            .query_row(
                "SELECT provider, group_name, created_at, extra FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((provider, group_name, created_at, current_raw)) = row else {
            return Ok(GooglePlanBindOutcome::NotFound);
        };
        if provider != "agy" {
            return Ok(GooglePlanBindOutcome::Conflict);
        }
        if expected_created_at.is_some_and(|exp| exp != created_at) {
            return Ok(GooglePlanBindOutcome::Drifted);
        }
        let mut current: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&current_raw).map_err(|e| {
                anyhow::anyhow!("账号 {account_id} 的 extra JSON 已损坏，拒绝写入 3P 凭据: {e}")
            })?;
        let cur_rev = extra_map_google_plan_rev(&current);
        let cur_bound = extra_map_has_google_plan_binding(&current);
        if cur_rev.as_deref() != expected_gp_rev || cur_bound != expected_was_bound {
            return Ok(GooglePlanBindOutcome::Conflict);
        }
        let expected_proxy = expected_proxy.map(str::trim).filter(|s| !s.is_empty());
        let cur_proxy = extra_map_effective_google_plan_proxy(&current);
        if group_name != expected_group || cur_proxy.as_deref() != expected_proxy {
            return Ok(GooglePlanBindOutcome::Drifted);
        }
        if expected_was_bound {
            if let Some(cur_sub) = extra_map_nonempty_str(&current, "google_plan_sub") {
                match extra_map_nonempty_str(gp_fields, "google_plan_sub") {
                    Some(new_sub) if new_sub == cur_sub => {}
                    _ => return Ok(GooglePlanBindOutcome::SubMismatch),
                }
            }
        }
        let has_existing_enabled = current
            .get("google_plan_enabled")
            .and_then(|v| v.as_bool())
            .is_some();
        let explicit_gp_at = extra_map_nonempty_str(gp_fields, "google_plan_access_token").is_some();
        if !explicit_gp_at {
            current.remove("google_plan_access_token");
            current.remove("google_plan_expires_at");
        }
        for (k, v) in gp_fields {
            if k == gw_core::account::GOOGLE_PLAN_REV_KEY {
                continue;
            }
            if k == "google_plan_enabled" && has_existing_enabled {
                continue;
            }
            current.insert(k.clone(), v.clone());
        }
        if !has_existing_enabled && !current.contains_key("google_plan_enabled") {
            current.insert("google_plan_enabled".into(), serde_json::json!(true));
        }
        if gw_core::account::validate_google_plan_proxy_alignment(
            extra_map_is_agy_channel_disabled(&current),
            extra_map_nonempty_str(&current, "proxy"),
            extra_map_nonempty_str(&current, "google_plan_proxy"),
        )
        .is_err()
        {
            return Ok(GooglePlanBindOutcome::Conflict);
        }
        let next_rev = next_google_plan_rev(
            current.get(gw_core::account::GOOGLE_PLAN_REV_KEY),
        );
        current.insert(
            gw_core::account::GOOGLE_PLAN_REV_KEY.to_string(),
            serde_json::Value::String(next_rev),
        );
        tx.execute(
            "UPDATE accounts SET extra = ?1 WHERE account_id = ?2",
            (serde_json::to_string(&current)?, account_id),
        )?;
        tx.commit()?;
        Ok(GooglePlanBindOutcome::Ok)
    }

    /// 原子校验并写入独立 `google-plan` 账号的原位续签凭据。
    #[allow(clippy::too_many_arguments)]
    pub fn reauth_google_plan_if_rev(
        &self,
        account_id: &str,
        expected_group: &str,
        expected_proxy: Option<&str>,
        expected_created_at: Option<i64>,
        expected_gp_rev: Option<&str>,
        gp_fields: &serde_json::Map<String, serde_json::Value>,
    ) -> anyhow::Result<GooglePlanBindOutcome> {
        let rt_ok = extra_map_nonempty_str(gp_fields, "refresh_token").is_some();
        let dpop_ok = extra_map_nonempty_str(gp_fields, "dpop_key").is_some();
        if !rt_ok || !dpop_ok {
            return Ok(GooglePlanBindOutcome::Conflict);
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<(String, String, i64, String)> = tx
            .query_row(
                "SELECT provider, group_name, created_at, extra FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((provider, group_name, created_at, current_raw)) = row else {
            return Ok(GooglePlanBindOutcome::NotFound);
        };
        if provider != "google-plan" {
            return Ok(GooglePlanBindOutcome::Conflict);
        }
        if expected_created_at.is_some_and(|exp| exp != created_at) {
            return Ok(GooglePlanBindOutcome::Drifted);
        }
        let mut current: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&current_raw).map_err(|e| {
                anyhow::anyhow!("账号 {account_id} 的 extra JSON 已损坏，拒绝续签写入: {e}")
            })?;
        let cur_rev = extra_map_google_plan_rev(&current);
        if cur_rev.as_deref() != expected_gp_rev {
            return Ok(GooglePlanBindOutcome::Conflict);
        }
        let expected_proxy = expected_proxy.map(str::trim).filter(|s| !s.is_empty());
        let cur_proxy = extra_map_nonempty_str(&current, "proxy").map(str::to_string);
        if group_name != expected_group || cur_proxy.as_deref() != expected_proxy {
            return Ok(GooglePlanBindOutcome::Drifted);
        }
        if let Some(cur_sub) = extra_map_nonempty_str(&current, "sub") {
            match extra_map_nonempty_str(gp_fields, "sub") {
                Some(new_sub) if new_sub == cur_sub => {}
                _ => return Ok(GooglePlanBindOutcome::SubMismatch),
            }
        }
        let explicit_at = extra_map_nonempty_str(gp_fields, "access_token").is_some();
        if !explicit_at {
            current.remove("access_token");
            current.remove("expires_at");
        }
        for (k, v) in gp_fields {
            if k == gw_core::account::GOOGLE_PLAN_REV_KEY || k == "proxy" {
                continue;
            }
            if !v.is_null() {
                current.insert(k.clone(), v.clone());
            }
        }
        let next_rev = next_google_plan_rev(
            current.get(gw_core::account::GOOGLE_PLAN_REV_KEY),
        );
        current.insert(
            gw_core::account::GOOGLE_PLAN_REV_KEY.to_string(),
            serde_json::Value::String(next_rev),
        );
        tx.execute(
            "UPDATE accounts SET extra = ?1 WHERE account_id = ?2",
            (serde_json::to_string(&current)?, account_id),
        )?;
        tx.commit()?;
        Ok(GooglePlanBindOutcome::Ok)
    }

    /// 原子校验并写入 `codex` 账号的原位续签凭据：
    /// 在 SQLite `IMMEDIATE` 事务内核对 `provider == "codex"`、`group_name`、`extra.proxy`、
    /// `created_at`（防删号后同名重建 ABA）、上游工作区 + 用户身份（`chatgpt_account_id` /
    /// `chatgpt_user_id` / `email`，回退解码 `id_token` JWT，防止同 Team 工作区跨用户覆盖）与
    /// 启用中 Codex 账号 `refresh_token` 唯一性；绝不覆盖 `proxy`/`egress_*`/`codex_*`，
    /// 换新 RT 时自动清除 `rt_dead_fp`。
    #[allow(clippy::too_many_arguments)]
    pub fn reauth_codex_if_unchanged(
        &self,
        account_id: &str,
        expected_group: &str,
        expected_proxy: Option<&str>,
        expected_created_at: Option<i64>,
        codex_fields: &serde_json::Map<String, serde_json::Value>,
    ) -> anyhow::Result<CodexReauthOutcome> {
        let Some(new_rt) = extra_map_nonempty_str(codex_fields, "refresh_token") else {
            return Ok(CodexReauthOutcome::Conflict);
        };
        if extra_map_nonempty_str(codex_fields, "access_token").is_none()
            || extra_map_nonempty_str(codex_fields, "id_token").is_none()
        {
            return Ok(CodexReauthOutcome::Conflict);
        }
        let expected_proxy = expected_proxy.map(str::trim).filter(|s| !s.is_empty());
        let Some(expected_proxy) = expected_proxy else {
            return Ok(CodexReauthOutcome::Drifted);
        };

        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<(String, String, i64, i64, String)> = tx
            .query_row(
                "SELECT provider, group_name, created_at, disabled, extra FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((provider, group_name, created_at, disabled, current_raw)) = row else {
            return Ok(CodexReauthOutcome::NotFound);
        };
        if provider != "codex" {
            return Ok(CodexReauthOutcome::Conflict);
        }
        if expected_created_at.is_some_and(|exp| exp != created_at) {
            return Ok(CodexReauthOutcome::Drifted);
        }
        let mut current: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&current_raw).map_err(|e| {
                anyhow::anyhow!("账号 {account_id} 的 extra JSON 已损坏，拒绝续签写入: {e}")
            })?;
        let cur_proxy = extra_map_nonempty_str(&current, "proxy").map(str::to_string);
        if group_name != expected_group || cur_proxy.as_deref() != Some(expected_proxy) {
            return Ok(CodexReauthOutcome::Drifted);
        }

        let cur_id = codex_identity_anchors(&current);
        let new_id = codex_identity_anchors(codex_fields);
        // 只要原账号可识别出工作区、用户 ID 或邮箱，新凭据就必须给出完全匹配的非空对应身份，
        // 防止同 Team/Business 工作区的另一用户或缺少身份声明的令牌静默覆盖原账号。
        if let Some(ref old_ws) = cur_id.workspace_id {
            if new_id.workspace_id.as_deref() != Some(old_ws.as_str()) {
                return Ok(CodexReauthOutcome::IdentityMismatch);
            }
        }
        if let Some(ref old_uid) = cur_id.user_id {
            if new_id.user_id.as_deref() != Some(old_uid.as_str()) {
                return Ok(CodexReauthOutcome::IdentityMismatch);
            }
        }
        if let Some(ref old_email) = cur_id.email_lower {
            if new_id.email_lower.as_deref() != Some(old_email.as_str()) {
                return Ok(CodexReauthOutcome::IdentityMismatch);
            }
        }

        if disabled == 0 {
            if let Some(owner) =
                Self::find_active_refresh_token_owner_in_tx(&tx, "codex", new_rt, Some(account_id))?
            {
                return Ok(CodexReauthOutcome::DuplicateRefreshToken { owner });
            }
        }

        let rotated_rt = extra_map_nonempty_str(&current, "refresh_token") != Some(new_rt);
        const CODEX_REAUTH_WHITELIST: &[&str] = &[
            "access_token",
            "refresh_token",
            "id_token",
            "expires_at",
            "last_refresh",
            "chatgpt_account_id",
            "chatgpt_user_id",
            "email",
            "plan_type",
            "subscription_title",
        ];
        for key in CODEX_REAUTH_WHITELIST {
            if let Some(val) = codex_fields.get(*key).filter(|v| !v.is_null()) {
                current.insert((*key).to_string(), val.clone());
            }
        }
        if rotated_rt {
            current.remove(gw_core::account::RT_DEAD_FP_KEY);
        }

        tx.execute(
            "UPDATE accounts SET extra = ?1 WHERE account_id = ?2",
            (serde_json::to_string(&current)?, account_id),
        )?;
        tx.commit()?;
        Ok(CodexReauthOutcome::Ok)
    }

    /// 原子合并 Google Ultra 3P 导入凭据到已有 AGY 账号。
    pub fn merge_google_plan_import_if_rev(
        &self,
        account_id: &str,
        expected_group: &str,
        expected_gp_rev: Option<&str>,
        incoming: &serde_json::Map<String, serde_json::Value>,
        batch_proxy: Option<&str>,
        auth_issued_at_explicit: bool,
        overwrite_gp_proxy: bool,
    ) -> anyhow::Result<GooglePlanImportMergeOutcome> {
        self.merge_google_plan_import_inner(
            account_id,
            expected_group,
            None,
            None,
            expected_gp_rev,
            incoming,
            batch_proxy,
            auth_issued_at_explicit,
            overwrite_gp_proxy,
        )
    }

    /// 原子合并 Google Ultra 3P 导入凭据到已有 AGY 账号（额外校验代理漂移与创建时间戳 ABA）。
    #[allow(clippy::too_many_arguments)]
    pub fn merge_google_plan_import_if_rev_checked(
        &self,
        account_id: &str,
        expected_group: &str,
        expected_proxy: Option<&str>,
        expected_created_at: Option<i64>,
        expected_gp_rev: Option<&str>,
        incoming: &serde_json::Map<String, serde_json::Value>,
        batch_proxy: Option<&str>,
        auth_issued_at_explicit: bool,
        overwrite_gp_proxy: bool,
    ) -> anyhow::Result<GooglePlanImportMergeOutcome> {
        self.merge_google_plan_import_inner(
            account_id,
            expected_group,
            Some(expected_proxy),
            expected_created_at,
            expected_gp_rev,
            incoming,
            batch_proxy,
            auth_issued_at_explicit,
            overwrite_gp_proxy,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_google_plan_import_inner(
        &self,
        account_id: &str,
        expected_group: &str,
        expected_proxy: Option<Option<&str>>,
        expected_created_at: Option<i64>,
        expected_gp_rev: Option<&str>,
        incoming: &serde_json::Map<String, serde_json::Value>,
        batch_proxy: Option<&str>,
        auth_issued_at_explicit: bool,
        overwrite_gp_proxy: bool,
    ) -> anyhow::Result<GooglePlanImportMergeOutcome> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<(String, String, i64, String)> = tx
            .query_row(
                "SELECT provider, group_name, created_at, extra FROM accounts WHERE account_id = ?1",
                [account_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((provider, group_name, created_at, current_raw)) = row else {
            return Ok(GooglePlanImportMergeOutcome::NotFound);
        };
        if provider != "agy" {
            return Ok(GooglePlanImportMergeOutcome::Conflict(
                "目标账号不是 AGY 账号，拒绝写入 3P 凭据".to_string(),
            ));
        }
        if expected_created_at.is_some_and(|exp| exp != created_at) {
            return Ok(GooglePlanImportMergeOutcome::Conflict(
                "目标账号在导入期间已被删除重建，拒绝写入 3P 凭据".to_string(),
            ));
        }
        if group_name != expected_group {
            return Ok(GooglePlanImportMergeOutcome::Conflict(
                "目标账号所属分组已变更，拒绝写入 3P 凭据".to_string(),
            ));
        }
        let mut current: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&current_raw).map_err(|e| {
                anyhow::anyhow!("账号 {account_id} 的 extra JSON 已损坏，拒绝合并 3P 凭据: {e}")
            })?;
        if let Some(exp_proxy_raw) = expected_proxy {
            let exp_proxy = exp_proxy_raw.map(str::trim).filter(|s| !s.is_empty());
            let cur_proxy = extra_map_effective_google_plan_proxy(&current);
            if cur_proxy.as_deref() != exp_proxy {
                return Ok(GooglePlanImportMergeOutcome::Conflict(
                    "目标账号出口代理在导入期间发生变更，拒绝写入 3P 凭据".to_string(),
                ));
            }
        }
        let cur_rev = extra_map_google_plan_rev(&current);
        if cur_rev.as_deref() != expected_gp_rev {
            return Ok(GooglePlanImportMergeOutcome::Conflict(
                "目标账号 3P 绑定状态在导入期间发生并发变更，请重新导入".to_string(),
            ));
        }
        if let (Some(a), Some(b)) = (
            extra_map_nonempty_str(incoming, "google_plan_sub"),
            extra_map_nonempty_str(&current, "google_plan_sub"),
        ) {
            if a != b {
                return Ok(GooglePlanImportMergeOutcome::Conflict(
                    "目标账号已绑定不同 Google sub，拒绝覆盖".to_string(),
                ));
            }
        }
        if let (Some(a), Some(b)) = (
            extra_map_nonempty_str(incoming, "google_plan_email"),
            extra_map_nonempty_str(&current, "google_plan_email")
                .or_else(|| extra_map_nonempty_str(&current, "email")),
        ) {
            if !a.eq_ignore_ascii_case(b) {
                return Ok(GooglePlanImportMergeOutcome::Conflict(
                    "目标账号邮箱与导入 3P 邮箱不一致，拒绝覆盖".to_string(),
                ));
            }
        }
        let rt_changed = incoming
            .get("google_plan_refresh_token")
            .is_some_and(|v| current.get("google_plan_refresh_token") != Some(v));
        let dpop_changed = incoming
            .get("google_plan_dpop_key")
            .is_some_and(|v| current.get("google_plan_dpop_key") != Some(v));
        let credentials_rotated = rt_changed || dpop_changed;
        let current_has_auth_issued_at = current
            .get("google_plan_auth_issued_at")
            .is_some_and(|v| {
                v.as_str().is_some_and(|s| !s.trim().is_empty()) || v.as_i64().is_some()
            });
        let has_existing_enabled = current
            .get("google_plan_enabled")
            .and_then(|ev| ev.as_bool())
            .is_some();
        let current_gp_proxy = extra_map_nonempty_str(&current, "google_plan_proxy");
        let allow_gp_proxy_write = current_gp_proxy.is_none() || overwrite_gp_proxy;
        let mut delta = serde_json::Map::new();
        for (k, v) in incoming {
            if !k.starts_with(gw_core::account::GOOGLE_PLAN_EXTRA_PREFIX) {
                continue;
            }
            if k == gw_core::account::GOOGLE_PLAN_REV_KEY || k == "google_plan_proxy" {
                continue;
            }
            if matches!(
                k.as_str(),
                "google_plan_egress_lease_id"
                    | "google_plan_egress_proxy_id"
                    | "google_plan_egress_geo"
            ) && !allow_gp_proxy_write
            {
                continue;
            }
            if k == "google_plan_enabled" && has_existing_enabled {
                continue;
            }
            if k == "google_plan_auth_issued_at"
                && !auth_issued_at_explicit
                && !credentials_rotated
                && current_has_auth_issued_at
            {
                continue;
            }
            if current.get(k) != Some(v) {
                delta.insert(k.clone(), v.clone());
            }
        }
        let prev_gp_lease_id =
            extra_map_nonempty_str(&current, "google_plan_egress_lease_id").map(str::to_string);
        let incoming_gp_lease_id = if allow_gp_proxy_write {
            extra_map_nonempty_str(incoming, "google_plan_egress_lease_id").map(str::to_string)
        } else {
            None
        };
        let effective_gp_proxy = batch_proxy
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| extra_map_nonempty_str(incoming, "google_plan_proxy"));
        let mut gp_proxy_changed = false;
        if let Some(ep) = effective_gp_proxy {
            // 已绑定专属 3P 出口的号,重新导入默认不改写(换 google_plan_proxy = 换出口 IP,
            // 须调用方显式要求 `overwrite_gp_proxy`,审查 S8);首次设置照常写入。
            if current_gp_proxy != Some(ep) && allow_gp_proxy_write {
                delta.insert("google_plan_proxy".into(), serde_json::json!(ep));
                gp_proxy_changed = true;
            }
        }
        if delta.is_empty() {
            return Ok(GooglePlanImportMergeOutcome::Duplicate);
        }
        let explicit_gp_at =
            extra_map_nonempty_str(incoming, "google_plan_access_token").is_some();
        if credentials_rotated && !explicit_gp_at {
            current.remove("google_plan_access_token");
            current.remove("google_plan_expires_at");
        }
        for (k, v) in delta {
            current.insert(k, v);
        }
        if gp_proxy_changed && incoming_gp_lease_id.is_none() {
            current.remove("google_plan_egress_lease_id");
            current.remove("google_plan_egress_proxy_id");
            current.remove("google_plan_egress_geo");
        }
        let after_gp_lease_id =
            extra_map_nonempty_str(&current, "google_plan_egress_lease_id").map(str::to_string);
        if let Err(msg) = gw_core::account::validate_google_plan_proxy_alignment(
            extra_map_is_agy_channel_disabled(&current),
            extra_map_nonempty_str(&current, "proxy"),
            extra_map_nonempty_str(&current, "google_plan_proxy"),
        ) {
            return Ok(GooglePlanImportMergeOutcome::Conflict(msg.to_string()));
        }
        let next_rev = next_google_plan_rev(
            current.get(gw_core::account::GOOGLE_PLAN_REV_KEY),
        );
        current.insert(
            gw_core::account::GOOGLE_PLAN_REV_KEY.to_string(),
            serde_json::Value::String(next_rev),
        );
        tx.execute(
            "UPDATE accounts SET extra = ?1 WHERE account_id = ?2",
            (serde_json::to_string(&current)?, account_id),
        )?;
        if let Some(old_lid) = prev_gp_lease_id {
            if after_gp_lease_id.as_deref() != Some(old_lid.as_str()) {
                Self::enqueue_pending_release_in_tx(
                    &tx,
                    &old_lid,
                    "import_gp_merge_proxy_changed",
                    None,
                )?;
            }
        }
        tx.commit()?;
        Ok(GooglePlanImportMergeOutcome::Merged { credentials_rotated })
    }

    // ───────── Google Plan (3P) DPoP-Nonce 持久化 ─────────

    /// 读取最近持久化的 Google Plan DPoP-Nonce 记录（最多 [`MAX_LOADED_DPOP_NONCES`] 条，
    /// 选取最新记录后按 `updated_at ASC` 从旧到新返回），供 worker 启动时按 LRU 顺序回灌 `NonceCache`。
    pub fn load_dpop_nonces(&self) -> anyhow::Result<Vec<DpopNonceRow>> {
        self.load_dpop_nonces_recent(MAX_LOADED_DPOP_NONCES)
    }

    /// 读取最近至多 `limit` 条（封顶 [`MAX_LOADED_DPOP_NONCES`]）DPoP-Nonce 记录。
    pub fn load_dpop_nonces_recent(&self, limit: usize) -> anyhow::Result<Vec<DpopNonceRow>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let capped = limit.min(MAX_LOADED_DPOP_NONCES) as i64;
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT account_id, key_fp, nonce, updated_at \
             FROM ( \
                 SELECT account_id, key_fp, nonce, updated_at \
                 FROM google_plan_dpop_nonces \
                 ORDER BY updated_at DESC, account_id DESC, key_fp DESC \
                 LIMIT ?1 \
             ) \
             ORDER BY updated_at ASC, account_id ASC, key_fp ASC",
        )?;
        let rows = stmt
            .query_map([capped], |r| {
                Ok(DpopNonceRow {
                    account_id: r.get(0)?,
                    key_fp: r.get(1)?,
                    nonce: r.get(2)?,
                    updated_at: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 读取 `updated_at >= min_updated_at` 的近期 DPoP-Nonce 记录。
    pub fn load_dpop_nonces_since(&self, min_updated_at: i64) -> anyhow::Result<Vec<DpopNonceRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT account_id, key_fp, nonce, updated_at \
             FROM ( \
                 SELECT account_id, key_fp, nonce, updated_at \
                 FROM google_plan_dpop_nonces \
                 WHERE updated_at >= ?1 \
                 ORDER BY updated_at DESC, account_id DESC, key_fp DESC \
                 LIMIT ?2 \
             ) \
             ORDER BY updated_at ASC, account_id ASC, key_fp ASC",
        )?;
        let rows = stmt
            .query_map(
                rusqlite::params![min_updated_at, MAX_LOADED_DPOP_NONCES as i64],
                |r| {
                    Ok(DpopNonceRow {
                        account_id: r.get(0)?,
                        key_fp: r.get(1)?,
                        nonce: r.get(2)?,
                        updated_at: r.get(3)?,
                    })
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 原子写入或更新 `(account_id, key_fp)` 的 DPoP-Nonce。
    pub fn upsert_dpop_nonce(
        &self,
        account_id: &str,
        key_fp: &str,
        nonce: &str,
    ) -> anyhow::Result<()> {
        let account_id = account_id.trim();
        let key_fp = key_fp.trim();
        let nonce = nonce.trim();
        if nonce.is_empty() || (account_id.is_empty() && key_fp.is_empty()) {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !account_id.is_empty() {
            tx.execute(
                "DELETE FROM google_plan_dpop_nonces WHERE account_id = ?1 AND key_fp <> ?2",
                (account_id, key_fp),
            )?;
        }
        tx.execute(
            "INSERT INTO google_plan_dpop_nonces (account_id, key_fp, nonce, updated_at) \
             VALUES (?1, ?2, ?3, strftime('%s','now')) \
             ON CONFLICT(account_id, key_fp) DO UPDATE SET \
                 nonce = excluded.nonce, \
                 updated_at = excluded.updated_at",
            (account_id, key_fp, nonce),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 删除 DPoP-Nonce：`key_fp = Some(fp)` 仅删精确 `(account_id, fp)`，`None` 删除该 `account_id` 下全部行。
    pub fn delete_dpop_nonce(
        &self,
        account_id: &str,
        key_fp: Option<&str>,
    ) -> anyhow::Result<usize> {
        let conn = self.conn.lock();
        let changed = match key_fp {
            Some(fp) => conn.execute(
                "DELETE FROM google_plan_dpop_nonces WHERE account_id = ?1 AND key_fp = ?2",
                (account_id.trim(), fp.trim()),
            )?,
            None => conn.execute(
                "DELETE FROM google_plan_dpop_nonces WHERE account_id = ?1",
                [account_id.trim()],
            )?,
        };
        Ok(changed)
    }

    /// 清理 `updated_at < cutoff_unix` 的过期 DPoP-Nonce 行。
    pub fn prune_dpop_nonces_before(&self, cutoff_unix: i64) -> anyhow::Result<usize> {
        let conn = self.conn.lock();
        let changed = conn.execute(
            "DELETE FROM google_plan_dpop_nonces WHERE updated_at < ?1",
            [cutoff_unix],
        )?;
        Ok(changed)
    }

    /// `settings` 表里模型目录快照(`ListAvailableModels` 结果)的键名。
    /// 与 `'system'` 同表不同键 —— 复用现成的表意味着**零 schema 变更、零迁移**。
    pub const KEY_MODEL_CATALOG: &'static str = "model_catalog";

    /// `settings` 表里 Google Plan (3P) 思考签名 AEAD 根密钥的内部键名。
    /// 与 `'system'` 隔离，永不经 `/admin/api/settings` 暴露。
    pub const KEY_GOOGLE_PLAN_SIG_SECRET: &'static str = "google_plan_sig_secret";

    /// 读取或原子初始化持久化的 Google Plan (3P) 思考签名 AEAD 根密钥（32 字节 CSPRNG，base64url 无填充）。
    pub fn get_or_init_google_plan_sig_secret(&self) -> anyhow::Result<String> {
        use base64::Engine as _;
        use ring::rand::SecureRandom as _;

        fn validate_persisted_sig_secret(trimmed: &str) -> anyhow::Result<String> {
            let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(trimmed)
                .map_err(|_| {
                    anyhow::anyhow!(
                        "持久化 google_plan_sig_secret 格式损坏（须为 32 字节无填充 base64url），已 fail-closed 拒绝加载"
                    )
                })?;
            if decoded.len() != 32 {
                anyhow::bail!(
                    "持久化 google_plan_sig_secret 长度非法（解码后 {} 字节，要求 32 字节），已 fail-closed 拒绝加载",
                    decoded.len()
                );
            }
            Ok(trimmed.to_string())
        }

        let mut conn = self.conn.lock();
        let existing: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [Self::KEY_GOOGLE_PLAN_SIG_SECRET],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(val) = existing {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return validate_persisted_sig_secret(trimmed);
            }
        }

        let mut raw = [0u8; 32];
        ring::rand::SystemRandom::new()
            .fill(&mut raw)
            .map_err(|_| anyhow::anyhow!("CSPRNG 生成 google_plan_sig_secret 失败"))?;
        let candidate = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);

        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO settings (key, value) VALUES (?1, ?2)",
            (Self::KEY_GOOGLE_PLAN_SIG_SECRET, &candidate),
        )?;
        let current: String = tx.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [Self::KEY_GOOGLE_PLAN_SIG_SECRET],
            |r| r.get(0),
        )?;
        let secret = if current.trim().is_empty() {
            tx.execute(
                "UPDATE settings SET value = ?1, updated_at = strftime('%s','now') WHERE key = ?2",
                (&candidate, Self::KEY_GOOGLE_PLAN_SIG_SECRET),
            )?;
            candidate
        } else {
            validate_persisted_sig_secret(current.trim())?
        };
        tx.commit()?;
        Ok(secret)
    }

    /// 熔断状态只向更新的触发时间前进；迟到 worker 不能覆盖恢复后发生的新熔断。
    pub fn persist_pool_breaker_state(
        &self,
        scope: PoolBreakerScope,
        value: &str,
    ) -> anyhow::Result<bool> {
        let conn = self.conn.lock();
        let changed = conn.execute(
            "INSERT INTO settings (key, value)
             SELECT ?1, ?2 WHERE json_extract(?2, '$.tripped_at') >
                 COALESCE((SELECT json_extract(value, '$.reset_at') FROM settings WHERE key=?3), -1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = strftime('%s','now')
             WHERE json_extract(excluded.value, '$.tripped_at') >= COALESCE(json_extract(settings.value, '$.tripped_at'), -1)",
            (scope.state_key(), value, scope.reset_key()),
        )?;
        Ok(changed != 0)
    }

    /// Router 按实际持号的 worker 组选择熔断闸门：纯 `google-plan` 组走 `GooglePlan`，其余走 `Default`。
    pub fn pool_breaker_scope_for_owner(&self, owner: &str) -> anyhow::Result<PoolBreakerScope> {
        let conn = self.conn.lock();
        let load_providers = |sql: &str| -> rusqlite::Result<Vec<String>> {
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map([owner], |row| row.get::<_, String>(0))?;
            rows.collect()
        };
        let mut providers = load_providers(
            "SELECT DISTINCT provider FROM accounts WHERE group_name=?1 AND disabled=0",
        )?;
        if providers.is_empty() {
            providers = load_providers(
                "SELECT DISTINCT provider FROM accounts WHERE group_name=?1",
            )?;
        }
        if !providers.is_empty() && providers.iter().all(|p| p == "google-plan") {
            return Ok(PoolBreakerScope::GooglePlan);
        }
        Ok(PoolBreakerScope::Default)
    }

    /// 一次性按账号归属组（`group_name`）批量计算全部组的熔断作用域，供 router 内存缓存刷新使用
    /// （避免数据面每个请求持锁同步查询 SQLite）。
    /// 口径与 [`Self::pool_breaker_scope_for_owner`] 完全一致：优先看启用号，无启用号再看全量号；
    /// 仅当组内全部账号均为 `"google-plan"` 时归为 `PoolBreakerScope::GooglePlan`。
    pub fn pool_breaker_scopes_by_owner(
        &self,
    ) -> anyhow::Result<std::collections::HashMap<String, PoolBreakerScope>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT group_name, provider, disabled FROM accounts")?;
        let mut enabled_by_owner: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        let mut all_by_owner: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (owner, provider, disabled) = row?;
            all_by_owner.entry(owner.clone()).or_default().push(provider.clone());
            if disabled == 0 {
                enabled_by_owner.entry(owner).or_default().push(provider);
            }
        }
        let mut out = std::collections::HashMap::with_capacity(all_by_owner.len());
        for (owner, all_providers) in all_by_owner {
            let effective = enabled_by_owner
                .get(&owner)
                .filter(|v| !v.is_empty())
                .unwrap_or(&all_providers);
            let scope = if !effective.is_empty() && effective.iter().all(|p| p == "google-plan") {
                PoolBreakerScope::GooglePlan
            } else {
                PoolBreakerScope::Default
            };
            out.insert(owner, scope);
        }
        Ok(out)
    }

    /// 返回所有纯 `kilo` 账号组名集合（活跃账号全为 `kilo`，或全停用时全量账号全为 `kilo`）。
    /// Kilo 通道使用独立三层 `ProtocolGuard`，不参与共享 `Scope::Default` 熔断预检，
    /// 避免 `claude-dario` 触发 `Scope::Default` 熔断时在 Router 侧 503 连坐 `worker-kilo`。
    pub fn kilo_only_owners(&self) -> anyhow::Result<std::collections::HashSet<String>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT group_name, provider, disabled FROM accounts",
        )?;
        let mut active: std::collections::HashMap<String, std::collections::HashSet<String>> =
            std::collections::HashMap::new();
        let mut all: std::collections::HashMap<String, std::collections::HashSet<String>> =
            std::collections::HashMap::new();
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for r in rows {
            let (group, provider, disabled) = r?;
            all.entry(group.clone())
                .or_default()
                .insert(provider.clone());
            if disabled == 0 {
                active.entry(group).or_default().insert(provider);
            }
        }
        let mut out = std::collections::HashSet::new();
        for (group, all_providers) in all {
            let providers = active
                .get(&group)
                .filter(|s| !s.is_empty())
                .unwrap_or(&all_providers);
            if !providers.is_empty() && providers.iter().all(|p| p == "kilo") {
                out.insert(group);
            }
        }
        Ok(out)
    }

    /// 真实上游调用发出前读取恢复世代；旧调用的结果不能进入恢复后的累计。
    pub fn pool_breaker_generation(&self, scope: PoolBreakerScope) -> anyhow::Result<Option<i64>> {
        self.get_kv(scope.reset_key())?
            .map(|raw| -> anyhow::Result<_> {
                Ok(serde_json::from_str::<serde_json::Value>(&raw)?["reset_at"].as_i64())
            })
            .transpose()
            .map(Option::flatten)
    }

    /// GooglePlan (3P) 客户端被停用时的原子世代校验熔断。
    pub fn pause_google_plan_pool_breaker(
        &self,
        account: &str,
        generation: Option<i64>,
        at: i64,
    ) -> anyhow::Result<Option<String>> {
        let scope = PoolBreakerScope::GooglePlan;
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [scope.reset_key()],
                |r| r.get(0),
            )
            .optional()?;
        let reset = raw
            .map(|raw| serde_json::from_str::<serde_json::Value>(&raw))
            .transpose()?
            .and_then(|v| v["reset_at"].as_i64());
        if reset != generation {
            return Ok(None);
        }
        let trip = trip_pool_on_event(
            &tx,
            scope,
            account,
            "google_plan_client_disabled",
            reset,
            at,
        )?;
        tx.commit()?;
        Ok(trip)
    }

    /// 读取指定熔断域当前在 DB 中的快照版本（供两阶段恢复在扇出前捕获）。
    pub fn pool_breaker_version(
        &self,
        scope: PoolBreakerScope,
    ) -> anyhow::Result<PoolBreakerVersion> {
        let conn = self.conn.lock();
        read_pool_breaker_version_conn(&conn, scope)
    }

    /// 条件化管理员恢复：在 `IMMEDIATE` 事务内核对当前 DB 熔断版本是否与 `expected` 完全一致；
    /// 一致则推进 `reset_at`（返回 `Reset`），若期间发生了新的熔断或并发重置则原样返回 `Stale`。
    pub fn reset_pool_breaker_if_version(
        &self,
        scope: PoolBreakerScope,
        expected: &PoolBreakerVersion,
        at: i64,
    ) -> anyhow::Result<ResetPoolBreakerOutcome> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current = read_pool_breaker_version_conn(&tx, scope)?;
        if &current != expected {
            return Ok(ResetPoolBreakerOutcome::Stale { current });
        }
        let reset_at = current
            .reset_at
            .map_or(at, |previous| at.max(previous + 1))
            .max(current.tripped_at.unwrap_or(at));
        tx.execute(
            "INSERT INTO settings(key,value) VALUES (?1,?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=strftime('%s','now')",
            (
                scope.reset_key(),
                serde_json::json!({"reset_at": reset_at}).to_string(),
            ),
        )?;
        tx.commit()?;
        Ok(ResetPoolBreakerOutcome::Reset { reset_at })
    }

    /// 管理员恢复：世代单调递增，连续点击也能隔离旧结果。
    pub fn reset_pool_breaker(&self, scope: PoolBreakerScope, at: i64) -> anyhow::Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current = read_pool_breaker_version_conn(&tx, scope)?;
        let at = current
            .reset_at
            .map_or(at, |previous| at.max(previous + 1))
            .max(current.tripped_at.unwrap_or(at));
        tx.execute(
            "INSERT INTO settings(key,value) VALUES (?1,?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=strftime('%s','now')",
            (
                scope.reset_key(),
                serde_json::json!({"reset_at": at}).to_string(),
            ),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 读 `settings` 表的任意键。无行 = `None`。
    pub fn get_kv(&self, key: &str) -> anyhow::Result<Option<String>> {
        let conn = self.conn.lock();
        match conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
            r.get::<_, String>(0)
        }) {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// 写 `settings` 表的任意键(整值覆盖)。
    pub fn upsert_kv(&self, key: &str, value: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, \
             updated_at = strftime('%s','now')",
            [key, value],
        )?;
        Ok(())
    }

    /// 删一个 KV(子机安装包票据等:吊销子机时顺手清掉)。
    pub fn delete_kv(&self, key: &str) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM settings WHERE key = ?1", [key])?;
        Ok(())
    }

    /// 读系统设置 overlay(单行 key='system')。无行 = `None`(用 YAML 默认)。
    pub fn get_settings(&self) -> anyhow::Result<Option<String>> {
        self.get_kv("system")
    }

    /// 写系统设置 overlay(整段 JSON 覆盖单行 key='system')。
    pub fn upsert_settings(&self, json: &str) -> anyhow::Result<()> {
        self.upsert_kv("system", json)
    }

    // === 请求日志(调试用,环形保留最新 N 条)===

    /// request_logs 列表列(不含大 payload)。`Self::REQLOG_ROW_COLS` 顺序与
    /// [`Self::row_to_reqlog_row`] 一一对应。
    const REQLOG_ROW_COLS: &'static str = "id, created_at, client_key_id, account_id, model, \
         stream, success, status_code, error_kind, duration_ms, ttfb_ms, input_tokens, \
         output_tokens, cache_read_tokens, cache_creation_tokens, reported_tokens, \
         real_cache_read_tokens, metering_credit, end_user, lane, service_tier";
    /// [`Self::REQLOG_ROW_COLS`] 的列数。详情查询在它后面接三列报文,按这个偏移取 ——
    /// 写死下标的话,行列表每加一列报文就整体错位(单测钉住两者一致)。
    const REQLOG_ROW_NCOLS: usize = 21;

    /// 追加一条请求日志,并把表裁到**最新 `cap` 条**(cap=0 → 不裁,谨慎)。
    /// id 单调自增(AUTOINCREMENT 不复用),故 `id <= max_id - cap` 即"除最新 cap 条外全删"。
    pub fn insert_request_log(&self, log: &RequestLog, cap: u64) -> anyhow::Result<()> {
        self.insert_request_log_with_diag(log, None, cap).map(|_| ())
    }

    /// 同 [`Self::insert_request_log`],报文改用已压缩的 `payloads`;`log` 的三个报文字段不读取。
    pub fn insert_request_log_gzipped(
        &self,
        log: &RequestLog,
        payloads: &GzippedLogPayloads,
        cap: u64,
    ) -> anyhow::Result<()> {
        self.insert_request_log_gzipped_with_diag(log, payloads, None, cap)
            .map(|_| ())
    }

    /// 追加一条带可选原生诊断摘要（Codex 降智/安全缓冲指标）的请求日志，返回新行 `id`。
    pub fn insert_request_log_with_diag(
        &self,
        log: &RequestLog,
        diag: Option<&gw_core::provider::NativeDiagnostics>,
        cap: u64,
    ) -> anyhow::Result<i64> {
        let payloads = GzippedLogPayloads {
            client: gzip_text(&log.client_payload),
            upstream: gzip_text(&log.kiro_payload),
            response: gzip_text(&log.response_payload),
        };
        self.insert_request_log_gzipped_with_diag(log, &payloads, diag, cap)
    }

    /// 同 [`Self::insert_request_log_with_diag`],报文改用已压缩的 `payloads`;`log` 的三个报文字段不读取。
    pub fn insert_request_log_gzipped_with_diag(
        &self,
        log: &RequestLog,
        payloads: &GzippedLogPayloads,
        diag: Option<&gw_core::provider::NativeDiagnostics>,
        cap: u64,
    ) -> anyhow::Result<i64> {
        let reasoning_output_tokens = diag
            .and_then(|d| d.reasoning_output_tokens)
            .map(clamp_i64);
        let safety_buffering = diag.and_then(|d| d.safety_buffering).map(|b| b as i64);
        let sb_engaged = diag.map_or(0, |d| i64::from(d.sb_engaged));
        let sb_reasons = diag
            .and_then(|d| d.sb_reasons.as_deref())
            .unwrap_or("");
        let service_tier = diag
            .and_then(|d| d.service_tier.as_deref())
            .unwrap_or("");
        let tps = diag.and_then(|d| d.tps);
        let incomplete_details = diag.and_then(|d| d.incomplete_reason.as_deref());
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO request_logs \
             (client_key_id, account_id, model, stream, success, status_code, error_kind, \
              duration_ms, ttfb_ms, input_tokens, output_tokens, cache_read_tokens, \
              cache_creation_tokens, reported_tokens, real_cache_read_tokens, metering_credit, \
              client_payload, kiro_payload, response_payload, end_user, \
              reasoning_output_tokens, safety_buffering, sb_engaged, sb_reasons, service_tier, \
              tps, incomplete_details, lane) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28)",
            rusqlite::params![
                log.client_key_id,
                log.account_id,
                log.model,
                log.stream as i64,
                log.success as i64,
                log.status_code,
                log.error_kind,
                log.duration_ms,
                log.ttfb_ms,
                clamp_i64(log.input_tokens),
                clamp_i64(log.output_tokens),
                clamp_i64(log.cache_read_tokens),
                clamp_i64(log.cache_creation_tokens),
                clamp_i64(log.reported_tokens),
                clamp_i64(log.real_cache_read_tokens),
                log.metering_credit,
                payloads.client,
                payloads.upstream,
                payloads.response,
                log.end_user,
                reasoning_output_tokens,
                safety_buffering,
                sb_engaged,
                sb_reasons,
                service_tier,
                tps,
                incomplete_details,
                log.lane,
            ],
        )?;
        let max_id = tx.last_insert_rowid();
        // 媒体 blob 去重入库(同图复用一行),refs 记本条引用。client/upstream 常带同一张图:
        // 同一 hash 只处理首次出现,首个 media_type 生效(与 INSERT OR IGNORE 的先到先得一致)。
        {
            let mut seen: HashSet<&str> = HashSet::with_capacity(log.blobs.len());
            let mut add_ref =
                tx.prepare_cached("INSERT OR IGNORE INTO log_blob_refs (log_id, hash) VALUES (?1,?2)")?;
            for b in &log.blobs {
                if !seen.insert(b.hash.as_str()) {
                    continue;
                }
                Self::insert_log_blob(&tx, b)?;
                add_ref.execute(rusqlite::params![max_id, b.hash])?;
            }
        }
        if cap > 0 {
            let cutoff = max_id - cap as i64;
            if cutoff > 0 {
                // 环形裁剪:删旧日志 + 其 blob 引用,再只对被裁日志引用过的 hash 做 GC
                // (走 idx_blobref_hash 点查),不再每条插入都全表扫 log_blobs。
                let evicted: Vec<String> = tx
                    .prepare_cached("SELECT DISTINCT hash FROM log_blob_refs WHERE log_id <= ?1")?
                    .query_map([cutoff], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                tx.execute("DELETE FROM request_logs WHERE id <= ?1", [cutoff])?;
                tx.execute("DELETE FROM log_blob_refs WHERE log_id <= ?1", [cutoff])?;
                if !evicted.is_empty() {
                    let mut gc = tx.prepare_cached(
                        "DELETE FROM log_blobs WHERE hash = ?1 \
                         AND NOT EXISTS (SELECT 1 FROM log_blob_refs WHERE hash = ?1)",
                    )?;
                    for h in &evicted {
                        gc.execute([h])?;
                    }
                }
                if self
                    .log_trims
                    .fetch_add(1, Ordering::Relaxed)
                    .is_multiple_of(LOG_BLOB_FULL_GC_EVERY)
                {
                    tx.execute(
                        "DELETE FROM log_blobs WHERE hash NOT IN (SELECT hash FROM log_blob_refs)",
                        [],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(max_id)
    }

    /// 写入一个媒体 blob;hash 已在库则不绑定 `data`(大块 base64 不再拷进 SQLite 再被丢弃)。
    /// 返回是否新增了一行。
    fn insert_log_blob(conn: &Connection, b: &LogBlob) -> rusqlite::Result<bool> {
        if conn
            .prepare_cached("SELECT 1 FROM log_blobs WHERE hash = ?1")?
            .exists([&b.hash])?
        {
            return Ok(false);
        }
        let n = conn
            .prepare_cached(
                "INSERT OR IGNORE INTO log_blobs (hash, media_type, data, bytes) VALUES (?1,?2,?3,?4)",
            )?
            .execute(rusqlite::params![b.hash, b.media_type, b.data, b.bytes])?;
        Ok(n > 0)
    }

    /// 按精确 `log_id` 回填单条请求日志的静默降智观测列（`WHERE id = ?1`），
    /// 避免并发同号同模型请求回填写错行。
    pub fn update_request_log_diag_by_id(
        &self,
        log_id: i64,
        diag: &gw_core::provider::NativeDiagnostics,
    ) -> anyhow::Result<bool> {
        let safety_buffering = diag.safety_buffering.map(|b| b as i64);
        let sb_reasons = diag.sb_reasons.as_deref().unwrap_or("");
        let service_tier = diag.service_tier.as_deref().unwrap_or("");
        let conn = self.conn.lock();
        let updated = conn.execute(
            "UPDATE request_logs \
             SET reasoning_output_tokens = ?1, safety_buffering = ?2, sb_engaged = ?3, \
                 sb_reasons = ?4, service_tier = ?5, tps = ?6, incomplete_details = ?7 \
             WHERE id = ?8",
            rusqlite::params![
                diag.reasoning_output_tokens.map(clamp_i64),
                safety_buffering,
                i64::from(diag.sb_engaged),
                sb_reasons,
                service_tier,
                diag.tps,
                diag.incomplete_reason.as_deref(),
                log_id,
            ],
        )?;
        Ok(updated > 0)
    }

    /// 读取单条请求日志的静默降智观测列（无此 `id` → `None`）。
    pub fn get_request_log_diag(
        &self,
        log_id: i64,
    ) -> anyhow::Result<Option<gw_core::provider::NativeDiagnostics>> {
        let conn = self.stats_conn.lock();
        match conn.query_row(
            "SELECT reasoning_output_tokens, safety_buffering, sb_engaged, sb_reasons, service_tier, \
                    tps, incomplete_details \
             FROM request_logs WHERE id = ?1",
            [log_id],
            |r| {
                let reasoning: Option<i64> = r.get(0)?;
                let sb: Option<i64> = r.get(1)?;
                let sb_engaged: i64 = r.get(2)?;
                let sb_reasons: String = r.get(3)?;
                let service_tier: String = r.get(4)?;
                let tps: Option<f64> = r.get(5)?;
                let incomplete_details: Option<String> = r.get(6)?;
                Ok(gw_core::provider::NativeDiagnostics {
                    reasoning_output_tokens: reasoning.map(|v| v.max(0) as u64),
                    safety_buffering: sb.map(|v| v != 0),
                    sb_engaged: sb_engaged.max(0) as u32,
                    sb_reasons: (!sb_reasons.is_empty()).then_some(sb_reasons),
                    service_tier: (!service_tier.is_empty()).then_some(service_tier),
                    tps,
                    incomplete_reason: incomplete_details.filter(|s| !s.is_empty()),
                    ..Default::default()
                })
            },
        ) {
            Ok(diag) => Ok(Some(diag)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// 账号累计成功/失败计数 +1(监控用,非计费)。在 [`write_request_log`](../../gw_app) 的
    /// blocking 落库任务里调用,**不占热路径**。`account_id` 空(选号前无账号)则跳过;
    /// ghost 账号(已删)UPDATE 影响 0 行,无害。
    ///
    /// 记的是每次上游调用的**终态**结局:成功 → success_count+1,终态失败 → failure_count+1。
    /// 中途换号被禁用的那一次失败不计(该问题号的当前态已由运行态状态徽章暴露),count 只作量级参考。
    pub fn bump_account_counters(&self, account_id: &str, success: bool) -> anyhow::Result<()> {
        if account_id.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE accounts SET success_count = success_count + ?1, \
             failure_count = failure_count + ?2 WHERE account_id = ?3",
            rusqlite::params![success as i64, (!success) as i64, account_id],
        )?;
        Ok(())
    }

    /// 列表查询(按筛选,id 降序;不含 payload)。`limit<=0` 时用 `default_limit`;
    /// `filter.offset>0` 时跳过前 N 条(分页)。
    ///
    /// **性能约束**:`end_user` / `lane` / `service_tier` 是后续增量加在三个大 gzip payload 列之后的尾部列;
    /// SQLite 读取尾部列时必须走完前面 payload 的全部溢出页链表。
    /// - 无 `lane` 筛选时使用**延迟关联**:内层先仅靠覆盖索引 / 前置列挑出当页最多 `limit` 个 `id`
    ///   (零溢出页读),外层再按主键回表只取这 `limit` 行,避免 `idx_reqlog_created + TEMP B-TREE`
    ///   在排序前扫完整个 2000 行大表溢出页。
    /// - 仅按 `lane` 筛选(无 `account_id`)时用 `+created_at` 禁用 `idx_reqlog_created`,让 SQLite
    ///   直接按主键 `id DESC` 倒序扫描并在凑满 `offset + limit` 行后立即停扫(无 `TEMP B-TREE`,
    ///   命中行溢出链最多走一次)。
    pub fn list_request_logs(
        &self,
        filter: &RequestLogFilter,
        default_limit: i64,
    ) -> anyhow::Result<Vec<RequestLogRow>> {
        let (sql, params) = Self::list_request_logs_sql(filter, default_limit);
        let conn = self.stats_conn.lock();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), Self::row_to_reqlog_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn list_request_logs_sql(filter: &RequestLogFilter, default_limit: i64) -> (String, Vec<Value>) {
        let has_lane = filter.lane.as_deref().is_some_and(|l| !l.is_empty());
        let has_account = filter.account_id.is_some();
        let suppress_created_idx = has_lane && !has_account;
        let (where_, mut params) = Self::reqlog_filter_where_inner(filter, suppress_created_idx);
        let limit = if filter.limit > 0 {
            filter.limit
        } else {
            default_limit
        };
        params.push(Value::Integer(limit));
        let limit_ph = params.len();
        params.push(Value::Integer(filter.offset.max(0)));
        let offset_ph = params.len();
        let sql = if !has_lane {
            format!(
                "SELECT {} FROM request_logs \
                 WHERE id IN (SELECT id FROM request_logs WHERE {} ORDER BY id DESC LIMIT ?{} OFFSET ?{}) \
                 ORDER BY id DESC",
                Self::REQLOG_ROW_COLS,
                where_,
                limit_ph,
                offset_ph
            )
        } else {
            format!(
                "SELECT {} FROM request_logs WHERE {} ORDER BY id DESC LIMIT ?{} OFFSET ?{}",
                Self::REQLOG_ROW_COLS,
                where_,
                limit_ph,
                offset_ph
            )
        };
        (sql, params)
    }

    /// 同筛选下的总条数(分页用,不受 limit/offset 影响)。
    pub fn count_request_logs(&self, filter: &RequestLogFilter) -> anyhow::Result<i64> {
        let (where_, params) = Self::reqlog_filter_where(filter);
        let sql = format!("SELECT COUNT(*) FROM request_logs WHERE {where_}");
        let conn = self.stats_conn.lock();
        let n = conn.query_row(&sql, rusqlite::params_from_iter(params), |r| r.get(0))?;
        Ok(n)
    }

    /// 取单条详情(含完整 client/kiro payload)。无此 id → `None`。
    pub fn get_request_log(&self, id: i64) -> anyhow::Result<Option<RequestLogDetail>> {
        let sql = format!(
            "SELECT {}, client_payload, kiro_payload, response_payload FROM request_logs WHERE id = ?1",
            Self::REQLOG_ROW_COLS
        );
        let conn = self.stats_conn.lock();
        let mut detail = match conn.query_row(&sql, [id], |r| {
            // 报文以 gzip BLOB 入库(旧明文行兼容),读时按动态 Value 还原。
            Ok(RequestLogDetail {
                row: Self::row_to_reqlog_row(r)?,
                client_payload: value_to_payload(r.get::<_, Value>(Self::REQLOG_ROW_NCOLS)?),
                kiro_payload: value_to_payload(r.get::<_, Value>(Self::REQLOG_ROW_NCOLS + 1)?),
                response_payload: value_to_payload(r.get::<_, Value>(Self::REQLOG_ROW_NCOLS + 2)?),
                blobs: Vec::new(),
            })
        }) {
            Ok(d) => d,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        // 本条日志报文里 blob:<hash> 引用到的去重媒体(图片/文档)。
        let mut stmt = conn.prepare(
            "SELECT b.hash, b.media_type, b.data, b.bytes \
             FROM log_blob_refs r JOIN log_blobs b ON b.hash = r.hash \
             WHERE r.log_id = ?1",
        )?;
        detail.blobs = stmt
            .query_map([id], |r| {
                Ok(LogBlob {
                    hash: r.get(0)?,
                    media_type: r.get(1)?,
                    data: r.get(2)?,
                    bytes: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(detail))
    }

    /// 详情的轻量形态:元数据 + 三份报文的体积 + 引用媒体的 hash/大小。
    /// 不读、不解压报文和媒体正文。无此 id → `None`。
    pub fn get_request_log_meta(&self, id: i64) -> anyhow::Result<Option<RequestLogMeta>> {
        let sql = format!(
            "SELECT {}, {}, {}, {} FROM request_logs WHERE id = ?1",
            Self::REQLOG_ROW_COLS,
            payload_size_cols("client_payload"),
            payload_size_cols("kiro_payload"),
            payload_size_cols("response_payload"),
        );
        let conn = self.stats_conn.lock();
        let mut meta = match conn.query_row(&sql, [id], |r| {
            Ok(RequestLogMeta {
                row: Self::row_to_reqlog_row(r)?,
                payloads: LogPayloadSizes {
                    client: payload_size(r, Self::REQLOG_ROW_NCOLS)?,
                    kiro: payload_size(r, Self::REQLOG_ROW_NCOLS + 2)?,
                    response: payload_size(r, Self::REQLOG_ROW_NCOLS + 4)?,
                },
                blobs: Vec::new(),
            })
        }) {
            Ok(m) => m,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut stmt = conn.prepare(
            "SELECT b.hash, b.media_type, b.bytes \
             FROM log_blob_refs r JOIN log_blobs b ON b.hash = r.hash \
             WHERE r.log_id = ?1",
        )?;
        meta.blobs = stmt
            .query_map([id], |r| {
                Ok(LogBlobMeta {
                    hash: r.get(0)?,
                    media_type: r.get(1)?,
                    bytes: r.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(meta))
    }

    /// 取一份报文的存储字节(未解压)。无此 id → `None`。
    pub fn get_request_log_payload(
        &self,
        id: i64,
        kind: LogPayloadKind,
    ) -> anyhow::Result<Option<StoredLogPayload>> {
        let col = match kind {
            LogPayloadKind::Client => "client_payload",
            LogPayloadKind::Upstream => "kiro_payload",
            LogPayloadKind::Response => "response_payload",
        };
        let sql = format!("SELECT {col} FROM request_logs WHERE id = ?1");
        let conn = self.stats_conn.lock();
        let v = conn.query_row(&sql, [id], |r| r.get::<_, Value>(0)).optional()?;
        Ok(v.map(StoredLogPayload::from_value))
    }

    /// 取本条日志引用的一个媒体 blob。hash 不属于该日志(或日志已裁掉)→ `None`。
    pub fn get_request_log_blob(&self, id: i64, hash: &str) -> anyhow::Result<Option<LogBlob>> {
        let conn = self.stats_conn.lock();
        let blob = conn
            .query_row(
                "SELECT b.hash, b.media_type, b.data, b.bytes \
                 FROM log_blob_refs r JOIN log_blobs b ON b.hash = r.hash \
                 WHERE r.log_id = ?1 AND r.hash = ?2",
                rusqlite::params![id, hash],
                |r| {
                    Ok(LogBlob {
                        hash: r.get(0)?,
                        media_type: r.get(1)?,
                        data: r.get(2)?,
                        bytes: r.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(blob)
    }

    /// 测试用:当前去重媒体 blob 行数(校验去重/GC)。
    #[cfg(test)]
    fn count_log_blobs(&self) -> i64 {
        self.stats_conn
            .lock()
            .query_row("SELECT COUNT(*) FROM log_blobs", [], |r| r.get(0))
            .unwrap()
    }

    /// 把一行(`REQLOG_ROW_COLS` 顺序)映射为 [`RequestLogRow`]。
    fn row_to_reqlog_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RequestLogRow> {
        Ok(RequestLogRow {
            id: r.get(0)?,
            created_at: r.get(1)?,
            client_key_id: r.get(2)?,
            account_id: r.get(3)?,
            model: r.get(4)?,
            stream: r.get::<_, i64>(5)? != 0,
            success: r.get::<_, i64>(6)? != 0,
            status_code: r.get(7)?,
            error_kind: r.get(8)?,
            duration_ms: r.get(9)?,
            ttfb_ms: r.get(10)?,
            input_tokens: r.get(11)?,
            output_tokens: r.get(12)?,
            cache_read_tokens: r.get(13)?,
            cache_creation_tokens: r.get(14)?,
            reported_tokens: r.get(15)?,
            real_cache_read_tokens: r.get(16)?,
            metering_credit: r.get(17)?,
            end_user: r.get(18)?,
            lane: r.get(19)?,
            service_tier: r.get(20)?,
        })
    }

    /// request_logs 的 WHERE 子句 + 参数(占位符从 ?1 起;调用方可继续 push LIMIT)。
    fn reqlog_filter_where(f: &RequestLogFilter) -> (String, Vec<Value>) {
        Self::reqlog_filter_where_inner(f, false)
    }

    fn reqlog_filter_where_inner(
        f: &RequestLogFilter,
        suppress_created_idx: bool,
    ) -> (String, Vec<Value>) {
        let since = f.since_unix.unwrap_or(0);
        let until = f.until_unix.unwrap_or(i64::MAX);
        let mut clause = if suppress_created_idx {
            String::from("+created_at >= ?1 AND +created_at < ?2")
        } else {
            String::from("created_at >= ?1 AND created_at < ?2")
        };
        let mut params = vec![Value::Integer(since), Value::Integer(until)];
        if let Some(a) = &f.account_id {
            params.push(Value::Text(a.clone()));
            clause.push_str(&format!(" AND account_id = ?{}", params.len()));
        }
        if let Some(m) = &f.model {
            params.push(Value::Text(m.clone()));
            clause.push_str(&format!(" AND model = ?{}", params.len()));
        }
        if let Some(s) = f.success {
            params.push(Value::Integer(s as i64));
            clause.push_str(&format!(" AND success = ?{}", params.len()));
        }
        if let Some(l) = &f.lane {
            if !l.is_empty() {
                params.push(Value::Text(l.clone()));
                clause.push_str(&format!(" AND lane = ?{}", params.len()));
            }
        }
        (clause, params)
    }

    /// 分组是否存在(admin 写入 group_name 前的存在性校验,防"幽灵分组")。
    pub fn group_exists(&self, name: &str) -> anyhow::Result<bool> {
        let conn = self.conn.lock();
        let exists = conn
            .prepare_cached("SELECT 1 FROM groups WHERE name = ?1")?
            .exists([name])?;
        Ok(exists)
    }

    /// 取**归属**于 `owner` 的全部账号并转换为运行时 [`Account`](gw_core::account::Account)
    /// (extra JSON 解码回字段表;含已禁用账号,调度器自行处理 disabled)。
    /// 单行 extra 损坏时跳过该账号并告警,不拖垮整组。
    ///
    /// 这里查的是 `accounts.group_name` = **归属**(哪个 worker 独占管它的运行态),
    /// 不是成员边。可见性/组内排序由 [`Self::load_group_memberships`] 单独给出:
    /// worker 装载它名下**全部**账号的运行态,再按请求所属分组过滤出可见子集。
    pub fn load_owned_accounts(&self, owner: &str) -> anyhow::Result<Vec<Account>> {
        let rows = {
            let conn = self.conn.lock();
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {} FROM accounts WHERE group_name = ?1 ORDER BY account_id ASC",
                Self::ACCOUNT_COLS
            ))?;
            let collected = stmt
                .query_map([owner], Self::row_to_account)?
                .collect::<Result<Vec<_>, _>>()?;
            collected
        };
        let mut accounts = Vec::with_capacity(rows.len());
        for row in rows {
            let extra: std::collections::BTreeMap<String, serde_json::Value> =
                match serde_json::from_str(&row.extra) {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::error!(account = %row.account_id, "extra JSON 损坏,跳过该账号: {e}");
                        continue;
                    }
                };
            accounts.push(Account {
                account_id: row.account_id,
                provider: row.provider,
                max_concurrency: row.max_concurrency.clamp(1, u32::MAX as i64) as u32,
                disabled: row.disabled,
                // 暖机号龄的事实源(accounts.created_at,对补货号≈上游激活时间)。
                created_at: row.created_at,
                extra,
            });
        }
        Ok(accounts)
    }

    /// 取 `owner` 名下账号参与的**全部成员边**,按组聚成视图:`组名 → {账号 → 组内优先级}`。
    ///
    /// worker 每轮同步一次,选号时按请求所属分组现取一张视图 —— 不在视图里的号对该
    /// 请求**不存在**,在视图里的号按 priority 分层(数值越小越优先)。
    ///
    /// 只回本 owner 名下的边:跨 owner 的成员边由对应 worker 各自持有,谁也不越界管
    /// 别人的号(单一持有者约束)。
    pub fn load_group_memberships(
        &self,
        owner: &str,
    ) -> anyhow::Result<HashMap<String, HashMap<String, i64>>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT m.group_name, m.account_id, m.priority \
             FROM account_groups m JOIN accounts a ON a.account_id = m.account_id \
             WHERE a.group_name = ?1",
        )?;
        let mut out: HashMap<String, HashMap<String, i64>> = HashMap::new();
        let rows = stmt.query_map([owner], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
        })?;
        for row in rows {
            let (group, account, priority) = row?;
            out.entry(group).or_default().insert(account, priority);
        }
        Ok(out)
    }

    /// 账号列表 + 每个账号的成员边,**同一把锁下读完**(单连接 = 同一快照)。
    ///
    /// 给 admin 账号列表页用 —— 一次查完,免得前端按组 N 次拉成员再自己做反向索引。
    /// 与 [`Self::load_group_memberships`] 的区别:那个按 owner 过滤、给 worker 选号用;
    /// 这个不过滤,是**配置态全景**。
    ///
    /// 必须一把锁读完两张表:分两次调用的话,导入正好插在中间就会返回"有账号但没有边"
    /// 的组合 —— 而 `create_account` 是原子建号+建边的,那个状态从未真实存在过。
    /// 前端拿这份响应当"无分组"告警依据和编辑差集基线,喂它一个假快照会直接误导运维。
    ///
    /// 组名升序只为展示稳定(表格 chip 不跳动);差集比较按组名做 Map 查找,不依赖顺序。
    pub fn list_accounts_with_memberships(
        &self,
    ) -> anyhow::Result<Vec<(AccountRow, Vec<(String, i64)>)>> {
        let conn = self.conn.lock();
        let mut edges: HashMap<String, Vec<(String, i64)>> = HashMap::new();
        {
            let mut stmt = conn.prepare_cached(
                "SELECT account_id, group_name, priority FROM account_groups \
                 ORDER BY account_id ASC, group_name ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            })?;
            for row in rows {
                let (account, group, priority) = row?;
                edges.entry(account).or_default().push((group, priority));
            }
        }
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {} FROM accounts ORDER BY group_name ASC, account_id ASC",
            Self::ACCOUNT_COLS
        ))?;
        let accounts = stmt
            .query_map([], Self::row_to_account)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(accounts
            .into_iter()
            .map(|row| {
                let e = edges.remove(&row.account_id).unwrap_or_default();
                (row, e)
            })
            .collect())
    }

    /// 组名 → **持有该组成员的 owner 集合**(即请求该组时可以派发到哪些 worker)。
    ///
    /// router 据此选 worker:旧模型里「组」与「worker」一一对应,现在一个组的成员可以
    /// 分散在多个 owner 名下,router 在其中做亲和/负载即可。没有成员的组不会出现在结果
    /// 里 —— 那种组本来也服务不了任何请求,让它 503 比静默回落到主组安全得多。
    pub fn group_owners(&self) -> anyhow::Result<HashMap<String, Vec<String>>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT m.group_name, a.group_name FROM account_groups m \
             JOIN accounts a ON a.account_id = m.account_id \
             WHERE a.group_name <> '' ORDER BY 1, 2",
        )?;
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (group, owner) = row?;
            out.entry(group).or_default().push(owner);
        }
        Ok(out)
    }

    /// 建/改一条成员边(存在则改组内优先级)。
    ///
    /// 外键在写入侧校验而非靠 SQLite FK:悬空边不会报错,只会让该组静默少一个号 ——
    /// 比起立即失败,那种"配了但不生效"更难排查。
    ///
    /// **一个组的成员必须同属一个 owner**(对抗审查 Architect#2)。跨 owner 时组内
    /// priority 不再是全局排序:router 只按会话数选 worker,被选中的 worker 只看得见
    /// 自己那部分成员,于是可能直接用兜底层,而另一个 owner 的主力号正闲着 ——
    /// "小号优先、压满才溢出"当场失效。与其假装支持跨 owner,不如在写入侧明确拒绝。
    pub fn upsert_membership(
        &self,
        account_id: &str,
        group_name: &str,
        priority: i64,
    ) -> anyhow::Result<MembershipOutcome> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let owner: Option<String> = tx
            .prepare_cached("SELECT group_name FROM accounts WHERE account_id = ?1")?
            .query_row([account_id], |r| r.get(0))
            .optional()?;
        let Some(owner) = owner else {
            return Ok(MembershipOutcome::MissingAccountOrGroup);
        };
        if !tx.prepare_cached("SELECT 1 FROM groups WHERE name = ?1")?.exists([group_name])? {
            return Ok(MembershipOutcome::MissingAccountOrGroup);
        }
        // 本组现有成员的 owner(取任意一个:同 owner 是不变量,不同即违规)。
        let existing: Option<String> = tx
            .prepare_cached(
                "SELECT a.group_name FROM account_groups m JOIN accounts a \
                 ON a.account_id = m.account_id WHERE m.group_name = ?1 \
                 AND m.account_id <> ?2 LIMIT 1",
            )?
            .query_row(rusqlite::params![group_name, account_id], |r| r.get(0))
            .optional()?;
        if let Some(existing) = existing {
            if existing != owner {
                return Ok(MembershipOutcome::CrossOwner { existing, incoming: owner });
            }
        }
        tx.execute(
            "INSERT INTO account_groups (account_id, group_name, priority) VALUES (?1, ?2, ?3) \
             ON CONFLICT(account_id, group_name) DO UPDATE SET priority = excluded.priority",
            rusqlite::params![account_id, group_name, priority],
        )?;
        tx.commit()?;
        Ok(MembershipOutcome::Ok)
    }


    /// 删一条成员边;`false` = 边不存在。
    pub fn remove_membership(&self, account_id: &str, group_name: &str) -> anyhow::Result<bool> {
        let conn = self.conn.lock();
        let changed = conn.execute(
            "DELETE FROM account_groups WHERE account_id = ?1 AND group_name = ?2",
            [account_id, group_name],
        )?;
        Ok(changed == 1)
    }

    /// 列一个组的成员边(账号 id → 组内优先级),按优先级再按 id 排序,便于前端分层展示。
    pub fn list_group_members(&self, group_name: &str) -> anyhow::Result<Vec<(String, i64)>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT account_id, priority FROM account_groups WHERE group_name = ?1 \
             ORDER BY priority ASC, account_id ASC",
        )?;
        let rows = stmt
            .query_map([group_name], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// **批量**按条件加成员:220 个号手工点不现实。
    ///
    /// `subscription_title` / `owner` 任一为 `None` = 该维度不筛。返回新建或改动的边数。
    /// 与 `upsert_membership` 同语义(已存在的边会被改成新的组内优先级),**同样受
    /// "一个组的成员必须同属一个 owner" 约束** —— 筛出的号跨了 owner 就整批拒绝,
    /// 不做部分写入(半批成功比失败更难排查)。
    pub fn bulk_add_members(
        &self,
        group_name: &str,
        owner: Option<&str>,
        subscription_title: Option<&str>,
        priority: i64,
    ) -> anyhow::Result<Result<usize, MembershipOutcome>> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        if !tx.prepare_cached("SELECT 1 FROM groups WHERE name = ?1")?.exists([group_name])? {
            return Ok(Err(MembershipOutcome::MissingAccountOrGroup));
        }
        const FILTER: &str = "FROM accounts a WHERE a.group_name <> '' \
             AND (?2 IS NULL OR a.group_name = ?2) \
             AND (?3 IS NULL OR json_extract(a.extra, '$.subscription_title') = ?3)";
        // 本批 + 组内既有成员合起来必须只有一个 owner。
        let mut stmt = tx.prepare(&format!(
            "SELECT DISTINCT a.group_name {FILTER} \
             UNION SELECT DISTINCT a2.group_name FROM account_groups m \
             JOIN accounts a2 ON a2.account_id = m.account_id WHERE m.group_name = ?1"
        ))?;
        let owners: Vec<String> = stmt
            .query_map(rusqlite::params![group_name, owner, subscription_title], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        if owners.len() > 1 {
            let mut sorted = owners;
            sorted.sort();
            return Ok(Err(MembershipOutcome::CrossOwner {
                existing: sorted[0].clone(),
                incoming: sorted[1].clone(),
            }));
        }
        let n = tx.execute(
            &format!(
                "INSERT INTO account_groups (account_id, group_name, priority) \
                 SELECT a.account_id, ?1, ?4 {FILTER} \
                 ON CONFLICT(account_id, group_name) DO UPDATE SET priority = excluded.priority"
            ),
            rusqlite::params![group_name, owner, subscription_title, priority],
        )?;
        tx.commit()?;
        Ok(Ok(n))
    }

    /// 幂等导入 accounts.yaml（组 + 账号，已有行不覆盖），对 YAML 中省略 `max_concurrency`
    /// 的 Codex 账号按调用方传入的有效默认并发补齐；同时强制启用中 Codex 代理与活跃 `refresh_token` 唯一性。
    pub fn import_accounts_with_codex_default(
        &self,
        cfg: &AccountsConfig,
        codex_default_max_concurrency: usize,
    ) -> anyhow::Result<usize> {
        let mut resolved_cfg = cfg.clone();
        resolved_cfg.apply_codex_default_max_concurrency(codex_default_max_concurrency);
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut inserted = 0usize;
        for (gname, group) in &resolved_cfg.groups {
            tx.execute("INSERT OR IGNORE INTO groups (name) VALUES (?1)", [gname])?;
            for acc in &group.accounts {
                let provider = if acc.provider.is_empty() {
                    group.provider.as_str()
                } else {
                    acc.provider.as_str()
                };
                let extra_json = normalize_extra_credentials_json(
                    provider,
                    &serde_json::to_string(&acc.extra)?,
                )?;
                let exists: bool = tx
                    .prepare_cached("SELECT 1 FROM accounts WHERE account_id = ?1")?
                    .exists([acc.account_id.as_str()])?;
                if !exists {
                    let proxy_key =
                        codex_proxy_key_from_extra_json(provider, acc.disabled, &extra_json);
                    if provider.eq_ignore_ascii_case("codex") && !acc.disabled {
                        if let Some(ref key) = proxy_key {
                            if let Some(owner) =
                                Self::find_codex_proxy_conflict_in_tx(&tx, key, None)?
                            {
                                anyhow::bail!(
                                    "accounts.yaml 导入失败：Codex 账号 {} 代理 {} 已被启用中的账号 {} 占用",
                                    acc.account_id,
                                    key,
                                    owner
                                );
                            }
                        }
                        if let Some(rt) = refresh_token_from_extra_json(&extra_json) {
                            if let Some(owner) = Self::find_active_refresh_token_owner_in_tx(
                                &tx, "codex", &rt, None,
                            )? {
                                anyhow::bail!(
                                    "accounts.yaml 导入失败：Codex 账号 {} 的 refresh_token 与启用中的账号 {} 重复",
                                    acc.account_id,
                                    owner
                                );
                            }
                        }
                    }
                    inserted += tx.execute(
                        "INSERT INTO accounts \
                         (account_id, group_name, provider, max_concurrency, disabled, extra, codex_proxy_key) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        rusqlite::params![
                            acc.account_id,
                            gname,
                            provider,
                            acc.max_concurrency.max(1) as i64,
                            acc.disabled as i64,
                            extra_json,
                            proxy_key,
                        ],
                    )?;
                }
                // 与 create_account 同理:没有成员边的号对所有客户不可见。
                tx.execute(
                    "INSERT OR IGNORE INTO account_groups (account_id, group_name, priority) \
                     VALUES (?1, ?2, COALESCE(CAST(json_extract(?3, '$.priority') AS INTEGER), 100))",
                    rusqlite::params![acc.account_id, gname, extra_json],
                )?;
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// 幂等导入 accounts.yaml(组 + 账号,已有行不覆盖——
    /// DB 是事实源,yaml 只做首次播种,绝不回滚已 roll 的 token);
    /// 启用中 Codex 账号同样受 `codex_proxy_key` 与活跃 `refresh_token` 唯一性约束。
    /// 返回本次新插入的账号数。worker 启动时调用,完成 yaml → SQLite 的迁移。
    pub fn import_accounts(&self, cfg: &AccountsConfig) -> anyhow::Result<usize> {
        self.import_accounts_with_codex_default(cfg, 1)
    }

    // ───────── 用量统计查询(admin 看板;按 [`UsageFilter`] 时间窗 + key 筛选) ─────────

    // 账号 provider 决定 usage 语义,不按模型名猜测。已删除账号优先保留记录里的 lane,
    // 其次可由仍在 DARIO 组的客户 Key 识别;其余缺元信息的存量行保留原来的 Kiro 解释。
    const USAGE_REPORT_SOURCE: &str = "(SELECT u.*, COALESCE(a.provider, NULLIF(u.lane, ''), CASE WHEN k.group_name = 'DARIO' COLLATE NOCASE \
        THEN 'claude-dario' ELSE 'kiro' END) AS usage_provider FROM usage_records u \
        LEFT JOIN accounts a ON a.account_id = u.account_id \
        LEFT JOIN api_keys k ON k.key = u.client_key_id)";

    /// 把筛选条件编译成 SQL WHERE 子句 + 位置参数(?1=since, ?2=until, ?3=key 可选)。
    fn filter_where(f: &UsageFilter) -> (String, Vec<Value>) {
        let since = f.since_unix.unwrap_or(0);
        let until = f.until_unix.unwrap_or(i64::MAX);
        let mut clause = String::from("created_at >= ?1 AND created_at < ?2");
        let mut params = vec![Value::Integer(since), Value::Integer(until)];
        if let Some(k) = &f.client_key_id {
            clause.push_str(" AND client_key_id = ?3");
            params.push(Value::Text(k.clone()));
        }
        (clause, params)
    }

    /// 用量总览(按筛选)。
    pub fn usage_summary(&self, filter: &UsageFilter) -> anyhow::Result<UsageSummary> {
        let (where_, params) = Self::filter_where(filter);
        let sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(success),0), COALESCE(SUM(input_tokens),0), \
             COALESCE(SUM(output_tokens),0), COALESCE(SUM(cache_read_tokens),0), \
             COALESCE(SUM(cache_creation_tokens),0), \
             COALESCE(SUM(CASE WHEN usage_provider IN ('claude-dario', 'codex', 'kilo') THEN cache_read_tokens ELSE real_cache_read_tokens END),0), \
             COALESCE(SUM(CASE WHEN metering_credit > 0 THEN metering_credit ELSE 0 END),0) FROM {} WHERE {where_}",
            Self::USAGE_REPORT_SOURCE
        );
        let conn = self.stats_conn.lock();
        let s = conn.query_row(&sql, rusqlite::params_from_iter(params), |r| {
            Ok(UsageSummary {
                requests: r.get::<_, i64>(0)? as u64,
                success_requests: r.get::<_, i64>(1)? as u64,
                input_tokens: r.get::<_, i64>(2)? as u64,
                output_tokens: r.get::<_, i64>(3)? as u64,
                cache_read_tokens: r.get::<_, i64>(4)? as u64,
                cache_creation_tokens: r.get::<_, i64>(5)? as u64,
                real_cache_read_tokens: r.get::<_, i64>(6)? as u64,
                metering_credit: r.get::<_, f64>(7)?,
            })
        })?;
        Ok(s)
    }

    /// 先按模型/provider/上下文价档折算,再合并同模型。混合渠道不会互减缓存,
    /// Haiku 5.5 的档位按每笔完整上下文判断,不按累计 token 数判断。
    pub fn usage_by_model(&self, filter: &UsageFilter) -> anyhow::Result<Vec<UsageByModel>> {
        self.usage_by_model_with_prices(filter, None, &Default::default())
    }

    pub fn usage_by_model_with_prices(
        &self,
        filter: &UsageFilter,
        account: Option<&str>,
        codex_prices: &std::collections::BTreeMap<String, gw_core::config::CodexPriceSpec>,
    ) -> anyhow::Result<Vec<UsageByModel>> {
        self.usage_by_model_with_prices_inner(filter, account, LaneFilter::All, codex_prices)
    }

    pub(crate) fn usage_by_model_with_prices_inner(
        &self,
        filter: &UsageFilter,
        account: Option<&str>,
        lane_filter: LaneFilter<'_>,
        codex_prices: &std::collections::BTreeMap<String, gw_core::config::CodexPriceSpec>,
    ) -> anyhow::Result<Vec<UsageByModel>> {
        let mut models: HashMap<String, UsageByModel> = HashMap::new();
        for (since, until) in price_segments(
            filter.since_unix.unwrap_or(0),
            filter.until_unix.unwrap_or(i64::MAX),
        ) {
            let segment = UsageFilter { since_unix: Some(since), until_unix: Some(until), ..filter.clone() };
            let (mut where_, mut params) = Self::filter_where(&segment);
            if let Some(id) = account {
                params.push(Value::Text(id.to_owned()));
                where_.push_str(&format!(" AND account_id = ?{}", params.len()));
            }
            match lane_filter {
                LaneFilter::All => {}
                LaneFilter::Include(lane) => {
                    params.push(Value::Text(lane.to_owned()));
                    where_.push_str(&format!(" AND lane = ?{}", params.len()));
                }
                LaneFilter::Exclude(lane) => {
                    params.push(Value::Text(lane.to_owned()));
                    where_.push_str(&format!(" AND lane != ?{}", params.len()));
                }
            }
            for row in self.priced_usage_rows(&where_, params, since, codex_prices)? {
                match models.get_mut(&row.model) {
                    Some(total) => total.add_priced(&row),
                    None => {
                        models.insert(row.model.clone(), row);
                    }
                }
            }
        }
        let mut models: Vec<_> = models.into_values().collect();
        models.sort_by(|a, b| b.requests.cmp(&a.requests).then(a.model.cmp(&b.model)));
        Ok(models)
    }

    fn priced_usage_rows(
        &self,
        where_: &str,
        params: Vec<Value>,
        at: i64,
        codex_prices: &std::collections::BTreeMap<String, gw_core::config::CodexPriceSpec>,
    ) -> anyhow::Result<Vec<UsageByModel>> {
        let sql = format!(
            "SELECT model, COUNT(*), COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), \
             COALESCE(SUM(cache_read_tokens),0), COALESCE(SUM(cache_creation_tokens),0), \
             COALESCE(SUM(CASE WHEN usage_provider IN ('claude-dario', 'codex', 'kilo') THEN cache_read_tokens ELSE real_cache_read_tokens END),0), \
             COALESCE(SUM(CASE WHEN metering_credit > 0 THEN metering_credit ELSE 0 END),0), usage_provider, \
             CASE WHEN usage_provider = 'claude-dario' AND model LIKE 'claude-haiku-5-5%' \
                 AND input_tokens + cache_read_tokens + cache_creation_tokens > 100000 THEN 1 \
                 WHEN usage_provider = 'codex' AND input_tokens > 272000 THEN 1 ELSE 0 END AS long_context, \
             CASE WHEN usage_provider = 'codex' AND lower(service_tier) IN ('priority', 'fast') THEN 'priority' \
                 WHEN usage_provider = 'codex' AND lower(service_tier) = 'flex' THEN 'flex' \
                 ELSE '' END AS pricing_tier \
             FROM {} WHERE {where_} GROUP BY model, usage_provider, long_context, pricing_tier",
            Self::USAGE_REPORT_SOURCE
        );
        let conn = self.stats_conn.lock();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |r| {
                let provider: String = r.get(8)?;
                let long_context: bool = r.get(9)?;
                let pricing_tier: String = r.get(10)?;
                let mut row = UsageByModel {
                    model: r.get(0)?,
                    requests: r.get::<_, i64>(1)? as u64,
                    input_tokens: r.get::<_, i64>(2)? as u64,
                    output_tokens: r.get::<_, i64>(3)? as u64,
                    cache_read_tokens: r.get::<_, i64>(4)? as u64,
                    cache_creation_tokens: r.get::<_, i64>(5)? as u64,
                    real_cache_read_tokens: r.get::<_, i64>(6)? as u64,
                    metering_credit: r.get::<_, f64>(7)?,
                    ..Default::default()
                };
                let price = if provider == "claude-dario" {
                    row.billed_input_tokens = row.input_tokens;
                    row.real_input_tokens = row.input_tokens;
                    row.anthropic_requests = row.requests;
                    anthropic_price_for(&row.model, long_context)
                } else if provider == "kilo" {
                    let canonical_model = row.model.strip_prefix("openai/").unwrap_or(&row.model);
                    let kilo_price = price_at(&row.model, at)
                        .or_else(|| price_at(canonical_model, at))
                        .or_else(|| {
                            codex_prices
                                .get(canonical_model)
                                .map(|p| codex_price_for_tier(p, long_context, &pricing_tier))
                        });
                    // Kilo/OpenAI 的 usage.input_tokens 同时包含 cached_tokens 与 cache_write_tokens
                    // (实测 R2 #128: input=13393, cached=0, cache_write=13390 -> 未缓存输入=3)。
                    // 仅当价目表含 cache_creation 单价（如 price_at）时才同步扣除 cache_creation_tokens，
                    // 防止对 cache_creation==0 的 codex_prices 回退模型误漏计费；同时严禁对 cache_write 双重计费。
                    let deduct_cache_write = kilo_price
                        .as_ref()
                        .map(|p| p.cache_creation > 0.0)
                        .unwrap_or(true);
                    let billed_deduct = if deduct_cache_write {
                        row.cache_read_tokens.saturating_add(row.cache_creation_tokens)
                    } else {
                        row.cache_read_tokens
                    };
                    let real_deduct = if deduct_cache_write {
                        row.real_cache_read_tokens
                            .saturating_add(row.cache_creation_tokens)
                    } else {
                        row.real_cache_read_tokens
                    };
                    row.billed_input_tokens = row.input_tokens.saturating_sub(billed_deduct);
                    row.real_input_tokens = row.input_tokens.saturating_sub(real_deduct);
                    kilo_price
                } else {
                    row.billed_input_tokens = row.input_tokens.saturating_sub(row.cache_read_tokens);
                    row.real_input_tokens = row.input_tokens.saturating_sub(row.real_cache_read_tokens);
                    if provider == "codex" {
                        codex_prices
                            .get(&row.model)
                            .map(|p| codex_price_for_tier(p, long_context, &pricing_tier))
                    } else {
                        price_at(&row.model, at)
                    }
                };
                if let Some(price) = price {
                    row.priced = true;
                    row.cost_billed_usd = price.cost_usd(
                        row.billed_input_tokens,
                        row.output_tokens,
                        row.cache_read_tokens,
                        row.cache_creation_tokens,
                    );
                    row.cost_real_usd = price.cost_usd(
                        row.real_input_tokens,
                        row.output_tokens,
                        row.real_cache_read_tokens,
                        row.cache_creation_tokens,
                    );
                } else {
                    row.unpriced_requests = row.requests;
                }
                Ok(row)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 单个上游账号在 `[since, until)`(unix 秒)内按模型聚合 —— 额度窗口按 API 标准价折算用。
    /// 走 `idx_usage_account(account_id, created_at)`,只扫该号窗口内的行。
    ///
    /// 同一模型再按「单条输入是否超过 `long_input_above`」拆成两行(返回元组的 `bool` = 长上下文):
    /// OpenAI 对输入超过 272K 的请求**整条**按长上下文价计,聚合后就分不出来了,只能在这里分桶。
    /// `input_tokens` 是总上下文(含缓存命中),与官方「input tokens」口径一致。
    pub fn usage_by_model_for_account(
        &self,
        account_id: &str,
        since: i64,
        until: i64,
        long_input_above: u64,
    ) -> anyhow::Result<Vec<(bool, UsageByModel)>> {
        self.usage_by_model_for_account_with_lane(
            account_id,
            since,
            until,
            long_input_above,
            LaneFilter::All,
        )
    }

    /// 按账号和可选通道（`lane`）聚合时间窗内的模型用量（区分长/短上下文桶）。
    pub fn usage_by_model_for_account_with_lane(
        &self,
        account_id: &str,
        since: i64,
        until: i64,
        long_input_above: u64,
        lane_filter: LaneFilter<'_>,
    ) -> anyhow::Result<Vec<(bool, UsageByModel)>> {
        let conn = self.stats_conn.lock();
        let threshold = i64::try_from(long_input_above).unwrap_or(i64::MAX);
        let mut params: Vec<Value> = vec![
            Value::Text(account_id.to_owned()),
            Value::Integer(since),
            Value::Integer(until),
            Value::Integer(threshold),
        ];
        let lane_clause = match lane_filter {
            LaneFilter::All => "",
            LaneFilter::Include(lane) => {
                params.push(Value::Text(lane.to_owned()));
                " AND lane = ?5"
            }
            LaneFilter::Exclude(lane) => {
                params.push(Value::Text(lane.to_owned()));
                " AND lane != ?5"
            }
        };
        let sql = format!(
            "SELECT model, input_tokens > ?4, COUNT(*), COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), \
             COALESCE(SUM(cache_read_tokens),0), COALESCE(SUM(cache_creation_tokens),0), \
             COALESCE(SUM(real_cache_read_tokens),0), COALESCE(SUM(CASE WHEN metering_credit > 0 THEN metering_credit ELSE 0 END),0) \
             FROM usage_records WHERE account_id = ?1 AND created_at >= ?2 AND created_at < ?3{lane_clause} \
             GROUP BY model, input_tokens > ?4"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |r| {
                Ok((
                    r.get::<_, i64>(1)? != 0,
                    UsageByModel {
                        model: r.get(0)?,
                        requests: r.get::<_, i64>(2)? as u64,
                        input_tokens: r.get::<_, i64>(3)? as u64,
                        output_tokens: r.get::<_, i64>(4)? as u64,
                        cache_read_tokens: r.get::<_, i64>(5)? as u64,
                        cache_creation_tokens: r.get::<_, i64>(6)? as u64,
                        real_cache_read_tokens: r.get::<_, i64>(7)? as u64,
                        metering_credit: r.get::<_, f64>(8)?,
                        ..Default::default()
                    },
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 按客户 apikey(client_key_id)聚合(请求数降序,按筛选——通常不传 key)。
    pub fn usage_by_key(&self, filter: &UsageFilter) -> anyhow::Result<Vec<UsageByKey>> {
        let (where_, params) = Self::filter_where(filter);
        let sql = format!(
            "SELECT client_key_id, COUNT(*), COALESCE(SUM(success),0), \
             COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), \
             COALESCE(SUM(cache_read_tokens),0), COALESCE(SUM(cache_creation_tokens),0), \
             COALESCE(SUM(CASE WHEN usage_provider IN ('claude-dario', 'codex', 'kilo') THEN cache_read_tokens ELSE real_cache_read_tokens END),0), \
             COALESCE(SUM(CASE WHEN metering_credit > 0 THEN metering_credit ELSE 0 END),0) \
             FROM {} WHERE {where_} GROUP BY client_key_id ORDER BY COUNT(*) DESC",
            Self::USAGE_REPORT_SOURCE
        );
        let conn = self.stats_conn.lock();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |r| {
                Ok(UsageByKey {
                    client_key_id: r.get(0)?,
                    requests: r.get::<_, i64>(1)? as u64,
                    success_requests: r.get::<_, i64>(2)? as u64,
                    input_tokens: r.get::<_, i64>(3)? as u64,
                    output_tokens: r.get::<_, i64>(4)? as u64,
                    cache_read_tokens: r.get::<_, i64>(5)? as u64,
                    cache_creation_tokens: r.get::<_, i64>(6)? as u64,
                    real_cache_read_tokens: r.get::<_, i64>(7)? as u64,
                    metering_credit: r.get::<_, f64>(8)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 按上游账号聚合(积分降序,按筛选)—— 每个号消耗了多少积分。
    ///
    /// `account_ids` = 只算这几个号(账号页对账用:拿当前页各号的全时段累计与 Kiro
    /// 实时「已用」比对)。`account_id IN (…)` 命中 `idx_usage_account`,只读这几个号的
    /// 行,不扫全表(生产全表全时段 ≈3s);传空切片直接返回空。
    ///
    /// ⚠️ 先在子查询里聚合 usage_records 再 LEFT JOIN accounts:两表都有 `created_at`,
    /// 直接 JOIN 会让 [`Self::filter_where`] 的裸列名歧义。号已删除 → 元信息全 NULL。
    pub fn usage_by_account(
        &self,
        filter: &UsageFilter,
        account_ids: Option<&[String]>,
    ) -> anyhow::Result<Vec<UsageByAccount>> {
        let (mut where_, mut params) = Self::filter_where(filter);
        if let Some(ids) = account_ids {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let base = params.len();
            let placeholders: Vec<String> =
                (1..=ids.len()).map(|i| format!("?{}", base + i)).collect();
            where_.push_str(&format!(" AND account_id IN ({})", placeholders.join(",")));
            params.extend(ids.iter().map(|id| Value::Text(id.clone())));
        }
        let sql = format!(
            "SELECT agg.account_id, agg.n, agg.ok, agg.inp, agg.outp, agg.cr, agg.credit, agg.last_at, \
                    a.provider, a.group_name, a.disabled, json_extract(a.extra, '$.subscription_title') \
               FROM (SELECT account_id, COUNT(*) AS n, COALESCE(SUM(success),0) AS ok, \
                            COALESCE(SUM(input_tokens),0) AS inp, COALESCE(SUM(output_tokens),0) AS outp, \
                            COALESCE(SUM(cache_read_tokens),0) AS cr, \
                            COALESCE(SUM(CASE WHEN metering_credit > 0 THEN metering_credit ELSE 0 END),0) AS credit, \
                            MAX(created_at) AS last_at \
                       FROM usage_records WHERE {where_} GROUP BY account_id) agg \
               LEFT JOIN accounts a ON a.account_id = agg.account_id \
              ORDER BY agg.credit DESC, agg.n DESC"
        );
        let conn = self.stats_conn.lock();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |r| {
                Ok(UsageByAccount {
                    account_id: r.get(0)?,
                    requests: r.get::<_, i64>(1)? as u64,
                    success_requests: r.get::<_, i64>(2)? as u64,
                    input_tokens: r.get::<_, i64>(3)? as u64,
                    output_tokens: r.get::<_, i64>(4)? as u64,
                    cache_read_tokens: r.get::<_, i64>(5)? as u64,
                    metering_credit: r.get::<_, f64>(6)?,
                    last_used_at: r.get(7)?,
                    provider: r.get(8)?,
                    group_name: r.get(9)?,
                    disabled: r.get::<_, Option<i64>>(10)?.map(|d| d != 0),
                    // extra 由本库序列化写入,恒为合法 JSON(迁移取 priority 同样直接 json_extract)。
                    subscription_title: r.get(11)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

#[async_trait]
impl ControlStore for SqliteStore {
    async fn authenticate(&self, api_key: &str) -> anyhow::Result<Option<AuthenticatedKey>> {
        let conn = self.conn.lock();
        // over_quota 在 SQL 内算好(quota_tokens NULL = 不限),鉴权路径零额外查询。
        // 影子组策略同样 LEFT JOIN 带出:仍是一次查询,且策略每请求现读 —— admin 改完
        // 下一个请求即生效(回退路径 `PATCH shadow_of=''` 因此是秒级的,无需重启)。
        // LEFT JOIN 而非 JOIN:key 未分组('')或分组行已不存在时,g.* 全为 NULL,
        // tier 落 None,**绝不能让鉴权失败**。
        let mut stmt = conn.prepare_cached(
            "SELECT k.key, k.disabled, \
             (k.quota_tokens IS NOT NULL AND k.used_tokens >= k.quota_tokens), \
             k.group_name FROM api_keys k WHERE k.key = ?1",
        )?;
        let row = stmt
            .query_row([api_key], |r| {
                Ok(AuthenticatedKey {
                    key_id: r.get::<_, String>(0)?,
                    disabled: r.get::<_, i64>(1)? != 0,
                    over_quota: r.get::<_, i64>(2)? != 0,
                    group_name: r.get::<_, String>(3)?,
                })
            })
            .ok();
        Ok(row)
    }
}

/// u64 token 数 → SQLite i64,超 i64::MAX 饱和封顶(不回绕)。
fn clamp_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

#[async_trait]
impl UsageSink for SqliteStore {
    async fn record(&self, usage: UsageRecord) -> anyhow::Result<()> {
        // u64 → i64(SQLite INTEGER):token 计数实际远小于 i64::MAX;万一上游/解析异常
        // 给出超大值,饱和到 i64::MAX 而非静默回绕成负数污染计费(审查 Skeptic#4)。
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO usage_records \
             (client_key_id, account_id, model, input_tokens, output_tokens, \
              cache_read_tokens, cache_creation_tokens, real_cache_read_tokens, \
              metering_credit, success, end_user, lane, service_tier) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            rusqlite::params![
                usage.client_key_id,
                usage.account_id,
                usage.model,
                clamp_i64(usage.input_tokens),
                clamp_i64(usage.output_tokens),
                clamp_i64(usage.cache_read_tokens),
                clamp_i64(usage.cache_creation_tokens),
                clamp_i64(usage.real_cache_read_tokens),
                // credit 非负兜底:异常负值不污染"每积分成本"分母。
                usage.metering_credit.max(0.0),
                usage.success as i64,
                usage.end_user,
                usage.lane,
                usage.service_tier,
            ],
        )?;
        // 限额计量:把本次消耗累加到 key 的 used_tokens(v1 口径 = input+output;
        // cache 两类暂不计,后续换加权成本时一并调整)。锁内两条语句,无并发缝隙。
        if !usage.client_key_id.is_empty() {
            let consumed =
                clamp_i64(usage.input_tokens).saturating_add(clamp_i64(usage.output_tokens));
            if consumed > 0 {
                conn.execute(
                    "UPDATE api_keys SET used_tokens = used_tokens + ?1 WHERE key = ?2",
                    rusqlite::params![consumed, usage.client_key_id],
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_extra_changes_keep_admin_credentials_and_registration() {
        use gw_core::account::{ExtraChange, ExtraChanges};
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_account("a", "G", "kiro", 1,
            r#"{"access_token":"at-admin","refresh_token":"rt-admin","client_id":"registration-new"}"#).unwrap();
        let mut changes = ExtraChanges::new();
        for (key, previous, value) in [("access_token", Some("at-old"), "at-worker"),
            ("refresh_token", Some("rt-old"), "rt-worker"),
            ("client_id", Some("registration-old"), "registration-old"),
            ("profile_arn", None, "arn-old-identity"),
            ("sand_agent_id", None, "agent-new")] {
            changes.insert(key.into(), ExtraChange { previous: previous.map(|v| serde_json::json!(v)),
                value: Some(serde_json::json!(value)), revision: 1, requires_credentials: key == "profile_arn" });
        }
        let actual = store.apply_account_extra_changes("a", &changes).unwrap().unwrap();
        assert_eq!(actual["access_token"], "at-admin");
        assert_eq!(actual["refresh_token"], "rt-admin");
        assert_eq!(actual["client_id"], "registration-new");
        assert_eq!(actual["sand_agent_id"], "agent-new");
        assert!(!actual.contains_key("profile_arn"), "旧身份的 ARN 不能与管理员新凭据混合");
        assert!(store.apply_account_extra_changes("deleted", &changes).unwrap().is_none());
        // 只有注册变化也要阻止整组凭据落库，不能拼出新注册 + 旧注册的 token。
        store.update_account_extra("a", r#"{"access_token":"at-old","refresh_token":"rt-old","client_id":"registration-new"}"#).unwrap();
        let actual = store.apply_account_extra_changes("a", &changes).unwrap().unwrap();
        assert_eq!(actual["access_token"], "at-old");
        assert_eq!(actual["refresh_token"], "rt-old");
    }

    #[test]
    fn admin_extra_edit_serializes_with_rotation_on_independent_connections() {
        let root = std::env::temp_dir().join(format!(
            "caio-extra-edit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("control.db");
        {
            let admin = SqliteStore::open(&db).unwrap();
            let worker = SqliteStore::open(&db).unwrap();
            admin
                .create_account(
                    "a",
                    "G0",
                    "cursor",
                    1,
                    r#"{"access_token":"at-0","refresh_token":"rt-0","region":"us"}"#,
                )
                .unwrap();
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    for n in 1..=100 {
                        worker.merge_account_extra("a", &serde_json::json!({
                            "access_token":format!("at-{n}"),"refresh_token":format!("rt-{n}")
                        }).to_string()).unwrap();
                    }
                });
                start.wait();
                for n in 1..=100 {
                    // 页面只知道脱敏值；合并与整体替换都应保留写入时的新 token。
                    let patch = AccountPatch { extra: Some(serde_json::json!({
                        "access_token":"***", "refresh_token":"***", "driver":"cli", "round":n
                    }).to_string()), ..Default::default() };
                    let edit = if n % 2 == 0 {
                        AccountExtraEdit::Merge
                    } else {
                        AccountExtraEdit::Replace {
                            allow_credential_drop: false,
                        }
                    };
                    assert_eq!(
                        admin.update_account_from_admin("a", &patch, edit).unwrap(),
                        UpdateAccountOutcome::Ok
                    );
                }
            });
            let extra: serde_json::Value =
                serde_json::from_str(&admin.get_account("a").unwrap().unwrap().extra).unwrap();
            assert_eq!(extra["access_token"], "at-100");
            assert_eq!(extra["refresh_token"], "rt-100");
            assert_eq!(extra["round"], 100);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// 审查 S4 回归:管理端只换 refresh_token(Merge,不带 access_token)时,非 3P 号保留现有
    /// access_token / expires_at(同 main);只有独立 google-plan 号(DPoP 绑定 AT 换根即作废)清空。
    /// 审查 S5 回归:默认(Kiro)域的熔断状态/恢复键 JSON 损坏时,管理员恢复照常覆盖写入(同 main);
    /// GooglePlan 域保持 fail-closed。
    #[test]
    fn kiro_pool_breaker_reset_overwrites_corrupt_settings() {
        let store = SqliteStore::open_in_memory().unwrap();
        let d = PoolBreakerScope::Default;
        store.upsert_kv(d.state_key(), "{corrupt").unwrap();
        store.upsert_kv(d.reset_key(), "not json").unwrap();
        store.reset_pool_breaker(d, 1_000).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&store.get_kv(d.reset_key()).unwrap().unwrap()).unwrap();
        assert_eq!(v["reset_at"], 1_000);
        assert!(store.pool_breaker_version(d).is_ok());

        let g = PoolBreakerScope::GooglePlan;
        store.upsert_kv(g.state_key(), "{corrupt").unwrap();
        assert!(store.reset_pool_breaker(g, 1_000).is_err(), "3P 域仍 fail-closed");
    }

    #[test]
    fn admin_rt_rotation_keeps_access_token_except_for_google_plan() {
        let store = SqliteStore::open_in_memory().unwrap();
        for (id, provider) in [("k", "kiro"), ("g", "agy"), ("d", "claude-dario"), ("gp", "google-plan")] {
            let extra = if provider == "google-plan" {
                r#"{"access_token":"at-old","expires_at":"2099-01-01T00:00:00Z","refresh_token":"rt-old","dpop_key":"dk-1"}"#
            } else {
                r#"{"access_token":"at-old","expires_at":"2099-01-01T00:00:00Z","refresh_token":"rt-old"}"#
            };
            store.create_account(id, "G0", provider, 1, extra).unwrap();
            let patch = AccountPatch {
                extra: Some(r#"{"refresh_token":"rt-new"}"#.into()),
                ..Default::default()
            };
            assert_eq!(
                store.update_account_from_admin(id, &patch, AccountExtraEdit::Merge).unwrap(),
                UpdateAccountOutcome::Ok,
                "{provider}"
            );
            let row = store.get_account(id).unwrap().unwrap();
            let after: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
            assert_eq!(after["refresh_token"], "rt-new", "{provider}");
            if provider == "google-plan" {
                assert!(after.get("access_token").is_none(), "google-plan 换根凭据清旧 AT");
                assert!(after.get("expires_at").is_none());
            } else {
                assert_eq!(after["access_token"], "at-old", "{provider}: 改 RT 保留 AT");
                assert_eq!(after["expires_at"], "2099-01-01T00:00:00Z", "{provider}");
            }
        }
    }

    #[test]
    fn admin_extra_guard_rejects_entire_patch_and_explicit_rotation_still_works() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .create_account(
                "a",
                "G0",
                "cursor",
                1,
                r#"{"access_token":"at-live","refresh_token":"rt-live"}"#,
            )
            .unwrap();
        let mut patch = AccountPatch {
            max_concurrency: Some(9),
            extra: Some(r#"{"driver":"cli"}"#.into()),
            ..Default::default()
        };
        assert!(matches!(
            store
                .update_account_from_admin(
                    "a",
                    &patch,
                    AccountExtraEdit::Replace {
                        allow_credential_drop: false
                    }
                )
                .unwrap(),
            UpdateAccountOutcome::CredentialDrop { .. }
        ));
        assert_eq!(store.get_account("a").unwrap().unwrap().max_concurrency, 1);
        patch.extra = Some(r#"{"access_token":"at-new","refresh_token":"rt-new"}"#.into());
        assert_eq!(
            store
                .update_account_from_admin(
                    "a",
                    &patch,
                    AccountExtraEdit::Replace {
                        allow_credential_drop: false
                    }
                )
                .unwrap(),
            UpdateAccountOutcome::Ok
        );
        assert!(store
            .get_account("a")
            .unwrap()
            .unwrap()
            .extra
            .contains("rt-new"));
        patch.extra = Some("{}".into());
        assert_eq!(
            store
                .update_account_from_admin(
                    "a",
                    &patch,
                    AccountExtraEdit::Replace {
                        allow_credential_drop: true
                    }
                )
                .unwrap(),
            UpdateAccountOutcome::Ok
        );
        assert_eq!(store.get_account("a").unwrap().unwrap().extra, "{}");
    }



    #[test]
    fn admin_extra_explicit_replace_repairs_malformed_json() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_account("broken", "G", "kiro", 1, "null").unwrap();
        let mut patch = AccountPatch { extra: Some(r#"{"access_token":"***"}"#.into()), ..Default::default() };
        let edit = AccountExtraEdit::Replace { allow_credential_drop: true };
        assert!(store.update_account_from_admin("broken", &patch, edit).is_err());
        patch.extra = Some("{}".into());
        assert_eq!(store.update_account_from_admin("broken", &patch, edit).unwrap(), UpdateAccountOutcome::Ok);
        assert_eq!(store.get_account("broken").unwrap().unwrap().extra, "{}");
    }

    #[test]
    fn settings_absent_then_roundtrip_then_overwrite() {
        let store = SqliteStore::open_in_memory().unwrap();
        // 空库:无 overlay。
        assert_eq!(store.get_settings().unwrap(), None);
        // 写读往返。
        store.upsert_settings(r#"{"default_proxy":"socks5://h:1080"}"#).unwrap();
        assert_eq!(
            store.get_settings().unwrap().as_deref(),
            Some(r#"{"default_proxy":"socks5://h:1080"}"#)
        );
        // 二次写覆盖(不新增行)。
        store.upsert_settings(r#"{"max_failures":1}"#).unwrap();
        assert_eq!(
            store.get_settings().unwrap().as_deref(),
            Some(r#"{"max_failures":1}"#)
        );
    }

    /// 模型目录与系统设置同表不同键,**互不影响** —— 复用 settings 表是为了不动 schema,
    /// 但两个键必须完全隔离,否则写目录会把热调设置抹掉。
    #[test]
    fn model_catalog_kv_is_isolated_from_system_settings() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.upsert_settings(r#"{"max_failures":3}"#).unwrap();
        assert_eq!(store.get_kv(SqliteStore::KEY_MODEL_CATALOG).unwrap(), None);

        store
            .upsert_kv(SqliteStore::KEY_MODEL_CATALOG, r#"{"models":[]}"#)
            .unwrap();
        assert_eq!(
            store.get_kv(SqliteStore::KEY_MODEL_CATALOG).unwrap().as_deref(),
            Some(r#"{"models":[]}"#)
        );
        // 反向:写目录不得影响 system 键。
        assert_eq!(
            store.get_settings().unwrap().as_deref(),
            Some(r#"{"max_failures":3}"#),
            "写模型目录把系统设置冲掉了"
        );
        // 未知键读回 None,不是空串。
        assert_eq!(store.get_kv("nonexistent").unwrap(), None);
    }

    #[tokio::test]
    async fn authenticate_known_and_unknown_key() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.add_api_key("sk-test", Some("default")).unwrap();

        let ok = store.authenticate("sk-test").await.unwrap();
        assert!(ok.is_some());
        let ok = ok.unwrap();
        assert_eq!(ok.key_id, "sk-test");
        assert_eq!(ok.group_name, "", "新建 key 默认未分组");

        let bad = store.authenticate("sk-nope").await.unwrap();
        assert!(bad.is_none());
    }

    #[tokio::test]
    async fn authenticate_carries_group_name() {
        // router 的按组路由依赖鉴权返回 group_name:G0→kiro / DARIO→dario。
        let store = SqliteStore::open_in_memory().unwrap();
        store.add_api_key("sk-dario", Some("ccmax")).unwrap();
        let patch = ApiKeyPatch { group_name: Some("DARIO".into()), ..Default::default() };
        assert!(store.update_api_key("sk-dario", &patch).unwrap());

        let auth = store.authenticate("sk-dario").await.unwrap().unwrap();
        assert_eq!(auth.group_name, "DARIO", "鉴权必须带出 key 的分组用于路由");
    }

    #[tokio::test]
    async fn disabled_flag_reported() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.add_api_key("sk-x", None).unwrap();
        {
            let conn = store.conn.lock();
            conn.execute("UPDATE api_keys SET disabled=1 WHERE key='sk-x'", [])
                .unwrap();
        }
        let auth = store.authenticate("sk-x").await.unwrap().unwrap();
        assert!(auth.disabled);
    }

    #[tokio::test]
    async fn usage_record_persists_and_reads_back() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .record(UsageRecord {
                client_key_id: "sk-cust".into(),
                end_user: String::new(),
                lane: String::new(),
                account_id: "acct-7".into(),
                model: "claude-sonnet-4-5".into(),
                service_tier: String::new(),
                input_tokens: 1200,
                output_tokens: 345,
                cache_read_tokens: 900,
                cache_creation_tokens: 64,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
                success: true,
            })
            .await
            .unwrap();

        let conn = store.conn.lock();
        let (acct, model, in_t, out_t, cache_t, cache_w, ok): (
            String,
            String,
            i64,
            i64,
            i64,
            i64,
            i64,
        ) = conn
            .query_row(
                "SELECT account_id, model, input_tokens, output_tokens, cache_read_tokens, \
                 cache_creation_tokens, success \
                 FROM usage_records WHERE client_key_id = 'sk-cust'",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(acct, "acct-7");
        assert_eq!(model, "claude-sonnet-4-5");
        assert_eq!(in_t, 1200);
        assert_eq!(out_t, 345);
        assert_eq!(cache_t, 900);
        assert_eq!(cache_w, 64, "cache_creation 不得在落库时丢失");
        assert_eq!(ok, 1);
    }

    #[tokio::test]
    async fn usage_credit_and_real_cache_persist_and_aggregate() {
        let store = SqliteStore::open_in_memory().unwrap();
        for (cr, rcr, credit) in [(900u64, 100u64, 1.5f64), (300, 50, 0.5)] {
            store
                .record(UsageRecord {
                    client_key_id: "sk-cust".into(),
                    end_user: String::new(),
                    lane: String::new(),
                    account_id: "a".into(),
                    model: "claude-opus-4-8".into(),
                    service_tier: String::new(),
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: cr,
                    cache_creation_tokens: 0,
                    real_cache_read_tokens: rcr,
                    metering_credit: credit,
                    success: true,
                })
                .await
                .unwrap();
        }
        let f = UsageFilter::default();
        let s = store.usage_summary(&f).unwrap();
        assert_eq!(s.cache_read_tokens, 1200);
        assert_eq!(s.real_cache_read_tokens, 150, "真实口径缓存读须独立累计");
        assert!((s.metering_credit - 2.0).abs() < 1e-9, "积分须求和: {}", s.metering_credit);

        let by_model = store.usage_by_model(&f).unwrap();
        assert_eq!(by_model.len(), 1);
        assert!((by_model[0].metering_credit - 2.0).abs() < 1e-9);
        assert_eq!(by_model[0].real_cache_read_tokens, 150);

        let by_key = store.usage_by_key(&f).unwrap();
        assert_eq!(by_key[0].real_cache_read_tokens, 150);
        assert!((by_key[0].metering_credit - 2.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn usage_negative_credit_clamped_to_zero() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .record(UsageRecord {
                client_key_id: String::new(),
                end_user: String::new(),
                lane: String::new(),
                account_id: "a".into(),
                model: "m".into(),
                service_tier: String::new(),
                input_tokens: 1,
                output_tokens: 1,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                real_cache_read_tokens: 0,
                metering_credit: -3.0,
                success: true,
            })
            .await
            .unwrap();
        let s = store.usage_summary(&UsageFilter::default()).unwrap();
        assert_eq!(s.metering_credit, 0.0, "负 credit 须兜底为 0,不污染分母");
    }

    #[tokio::test]
    async fn usage_record_persists_failure_flag() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .record(UsageRecord {
                client_key_id: String::new(),
                end_user: String::new(),
                lane: String::new(),
                account_id: "acct-fail".into(),
                model: "m".into(),
                service_tier: String::new(),
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
                success: false,
            })
            .await
            .unwrap();

        let conn = store.conn.lock();
        let ok: i64 = conn
            .query_row(
                "SELECT success FROM usage_records WHERE account_id = 'acct-fail'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ok, 0, "失败请求的 usage 行 success 应为 0");
    }

    async fn rec(store: &SqliteStore, key: &str, model: &str, inp: u64, out: u64, ok: bool) {
        store
            .record(UsageRecord {
                client_key_id: key.into(),
                end_user: String::new(),
                lane: String::new(),
                account_id: "a".into(),
                model: model.into(),
                service_tier: String::new(),
                input_tokens: inp,
                output_tokens: out,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
                success: ok,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn usage_summary_aggregates_all() {
        let store = SqliteStore::open_in_memory().unwrap();
        rec(&store, "k1", "m1", 100, 10, true).await;
        rec(&store, "k2", "m1", 200, 20, true).await;
        rec(&store, "k1", "m2", 50, 5, false).await;
        let s = store.usage_summary(&UsageFilter::default()).unwrap();
        assert_eq!(s.requests, 3);
        assert_eq!(s.success_requests, 2);
        assert_eq!(s.input_tokens, 350);
        assert_eq!(s.output_tokens, 35);
    }

    #[tokio::test]
    async fn usage_summary_filters_by_key() {
        let store = SqliteStore::open_in_memory().unwrap();
        rec(&store, "k1", "m1", 100, 10, true).await;
        rec(&store, "k1", "m2", 50, 5, true).await;
        rec(&store, "k2", "m1", 200, 20, true).await;
        let only_k1 = UsageFilter {
            client_key_id: Some("k1".into()),
            ..Default::default()
        };
        let s = store.usage_summary(&only_k1).unwrap();
        assert_eq!(s.requests, 2, "只统计 k1");
        assert_eq!(s.input_tokens, 150);
        // by-model 也应只含 k1 的模型
        let models = store.usage_by_model(&only_k1).unwrap();
        assert_eq!(models.len(), 2);
        assert!(models.iter().all(|m| m.model == "m1" || m.model == "m2"));
    }

    #[tokio::test]
    async fn usage_by_model_groups() {
        let store = SqliteStore::open_in_memory().unwrap();
        rec(&store, "k1", "m1", 100, 10, true).await;
        rec(&store, "k2", "m1", 200, 20, true).await;
        rec(&store, "k1", "m2", 50, 5, true).await;
        let rows = store.usage_by_model(&UsageFilter::default()).unwrap();
        let m1 = rows.iter().find(|r| r.model == "m1").unwrap();
        assert_eq!(m1.requests, 2);
        assert_eq!(m1.input_tokens, 300);
        let m2 = rows.iter().find(|r| r.model == "m2").unwrap();
        assert_eq!(m2.requests, 1);
    }

    #[tokio::test]
    async fn usage_by_model_for_account_filters_account_and_time() {
        let store = SqliteStore::open_in_memory().unwrap();
        for (acct, model, input) in [("a1", "gemini-4-neon", 100), ("a1", "gemini-4-neon", 200), ("a1", "gemini-4-argon", 50), ("a2", "gemini-4-neon", 999)] {
            store
                .record(UsageRecord {
                    client_key_id: "k".into(),
                    end_user: String::new(),
                    lane: String::new(),
                    account_id: acct.into(),
                    model: model.into(),
                    service_tier: String::new(),
                    input_tokens: input,
                    output_tokens: 1,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                    real_cache_read_tokens: 0,
                    metering_credit: 0.0,
                    success: true,
                })
                .await
                .unwrap();
        }
        let mut rows = store.usage_by_model_for_account("a1", 0, i64::MAX, u64::MAX).unwrap();
        rows.sort_by(|a, b| a.1.model.cmp(&b.1.model));
        let got: Vec<(bool, &str, u64, u64)> =
            rows.iter().map(|(long, r)| (*long, r.model.as_str(), r.requests, r.input_tokens)).collect();
        assert_eq!(got, vec![(false, "gemini-4-argon", 1, 50), (false, "gemini-4-neon", 2, 300)], "只算 a1");
        assert!(store.usage_by_model_for_account("a1", 9_999_999_999, i64::MAX, u64::MAX).unwrap().is_empty());
        assert!(store.usage_by_model_for_account("a1", 0, 1, u64::MAX).unwrap().is_empty(), "until 不含");
        // 按单条输入是否超过阈值分桶:neon 的 100 / 200 两条在阈值 150 处被拆开。
        let mut split = store.usage_by_model_for_account("a1", 0, i64::MAX, 150).unwrap();
        split.sort_by(|a, b| (a.1.model.as_str(), a.0).cmp(&(b.1.model.as_str(), b.0)));
        let got: Vec<(bool, &str, u64)> = split.iter().map(|(long, r)| (*long, r.model.as_str(), r.input_tokens)).collect();
        assert_eq!(got, vec![(false, "gemini-4-argon", 50), (false, "gemini-4-neon", 100), (true, "gemini-4-neon", 200)]);
    }

    #[tokio::test]
    async fn usage_prices_dario_and_kiro_separately_before_merging_models() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_api_key("dario-key", None, Some("DARIO")).unwrap();
        store.conn.lock().execute_batch(
            "INSERT INTO accounts (account_id,group_name,provider) VALUES
             ('dario','custom-claude-group','claude-dario'),('kiro','G0','kiro');"
        ).unwrap();
        for (account, input, cache_read, cache_write, credit) in [
            ("dario", 2, 100_000, 10_000, 0.0),
            ("kiro", 1000, 800, 0, 1.0),
            ("deleted-dario", 2, 100_000, 10_000, 0.0),
        ] {
            store.record(UsageRecord {
                client_key_id: "dario-key".into(),
                end_user: String::new(),
                lane: String::new(),
                account_id: account.into(),
                model: "claude-opus-5-5".into(),
                service_tier: String::new(),
                input_tokens: input,
                output_tokens: 100,
                cache_read_tokens: cache_read,
                cache_creation_tokens: cache_write,
                real_cache_read_tokens: 0,
                metering_credit: credit,
                success: true,
            }).await.unwrap();
        }
        let filter = UsageFilter { client_key_id: Some("dario-key".into()), ..Default::default() };
        let rows = store.usage_by_model(&filter).unwrap();
        assert_eq!(rows.len(), 1, "同模型在混合 provider 下仍合并为一行");
        let row = &rows[0];
        assert_eq!(row.requests, 3);
        assert_eq!(row.anthropic_requests, 2);
        assert_eq!(row.billed_input_tokens, 204);
        assert_eq!(row.real_input_tokens, 1004);
        assert_eq!(row.real_cache_read_tokens, 200_000);
        assert!((row.cost_billed_usd - (0.072008 * 2.0 + 0.0039)).abs() < 1e-9);
        assert!((row.cost_real_usd - (0.072008 * 2.0 + 0.0075)).abs() < 1e-9);
        assert!(row.priced);
        assert_eq!(store.usage_summary(&filter).unwrap().real_cache_read_tokens, 200_000);
        assert_eq!(store.usage_by_key(&filter).unwrap()[0].real_cache_read_tokens, 200_000);
        let raw: (i64, i64) = store.conn.lock().query_row(
            "SELECT input_tokens,real_cache_read_tokens FROM usage_records WHERE account_id='dario'", [],
            |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(raw, (2, 0), "历史原始用量不回写");
        let empty = UsageFilter { until_unix: Some(1), ..Default::default() };
        assert!(store.usage_by_model(&empty).unwrap().is_empty());
    }

    #[tokio::test]
    async fn usage_kilo_deducts_cache_creation_and_retains_lane_after_delete() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .conn
            .lock()
            .execute_batch(
                "INSERT INTO accounts (account_id,group_name,provider) VALUES ('kilo-1','KILO','kilo');",
            )
            .unwrap();
        // R2 #128 实测样本：input=13393, cached=0, cache_write=13390, output=727
        // 精确公式：3*$8/M + 13390*$10/M + 727*$40/M = $0.000024 + $0.1339 + $0.02908 = $0.163004
        store
            .record(UsageRecord {
                client_key_id: "sk-kilo".into(),
                end_user: String::new(),
                lane: "kilo".into(),
                account_id: "kilo-1".into(),
                model: "gpt-6.3-astra".into(),
                service_tier: String::new(),
                input_tokens: 13_393,
                output_tokens: 727,
                cache_read_tokens: 0,
                cache_creation_tokens: 13_390,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
                success: true,
            })
            .await
            .unwrap();
        // 已删除的 Kilo 账号（不在 accounts 表中），必须通过 usage_records.lane = 'kilo' 保留同样语义
        store
            .record(UsageRecord {
                client_key_id: "sk-kilo".into(),
                end_user: String::new(),
                lane: "kilo".into(),
                account_id: "kilo-deleted".into(),
                model: "gpt-6.3-astra".into(),
                service_tier: String::new(),
                input_tokens: 13_393,
                output_tokens: 727,
                cache_read_tokens: 10_000,
                cache_creation_tokens: 3_390,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
                success: true,
            })
            .await
            .unwrap();

        let filter = UsageFilter {
            client_key_id: Some("sk-kilo".into()),
            ..Default::default()
        };
        let rows = store.usage_by_model(&filter).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert!(row.priced);
        // 两笔未命中输入均为 3，合计 6
        assert_eq!(row.billed_input_tokens, 6);
        assert_eq!(row.real_input_tokens, 6);
        // 已删除号通过 lane='kilo' 仍将 cache_read_tokens(10000) 归为 real_cache_read_tokens
        assert_eq!(row.real_cache_read_tokens, 10_000);
        let expected_row1 = 3.0 * 8.0 / 1e6 + 13_390.0 * 10.0 / 1e6 + 727.0 * 40.0 / 1e6;
        let expected_row2 =
            3.0 * 8.0 / 1e6 + 10_000.0 * 0.4 / 1e6 + 3_390.0 * 10.0 / 1e6 + 727.0 * 40.0 / 1e6;
        let expected_total = expected_row1 + expected_row2;
        assert!(
            (row.cost_billed_usd - expected_total).abs() < 1e-9,
            "Kilo cost_billed_usd={} 应等于 {expected_total}",
            row.cost_billed_usd
        );
        assert!(
            (row.cost_real_usd - expected_total).abs() < 1e-9,
            "Kilo cost_real_usd={} 应等于 {expected_total}",
            row.cost_real_usd
        );
    }

    #[tokio::test]
    async fn usage_anthropic_haiku_tier_uses_each_requests_full_context() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.conn.lock().execute_batch("INSERT INTO accounts (account_id,provider) VALUES ('dario','claude-dario');").unwrap();
        for cache_read in [99_999, 100_000] {
            store.record(UsageRecord {
                client_key_id: "key".into(),
                end_user: String::new(),
                lane: String::new(),
                account_id: "dario".into(),
                model: "claude-haiku-5-5-thinking".into(),
                service_tier: String::new(),
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: cache_read,
                cache_creation_tokens: 1,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
                success: true,
            }).await.unwrap();
        }
        let row = store.usage_by_model(&UsageFilter::default()).unwrap().remove(0);
        assert_eq!(row.requests, 2);
        assert!((row.cost_billed_usd - (0.001000115 + 0.005000625)).abs() < 1e-12);
        assert_eq!(row.cost_billed_usd, row.cost_real_usd);
        assert_eq!(row.real_cache_read_tokens, 199_999);
    }

    #[tokio::test]
    async fn usage_unknown_prices_and_kiro_saturating_cache_remain_visible() {
        let store = SqliteStore::open_in_memory().unwrap();
        for model in ["claude-sonnet-4-6", "gpt-unknown"] {
            store.record(UsageRecord {
                client_key_id: "key".into(),
                end_user: String::new(),
                lane: String::new(),
                account_id: "kiro".into(),
                model: model.into(),
                service_tier: String::new(),
                input_tokens: 100,
                output_tokens: 0,
                cache_read_tokens: 999,
                cache_creation_tokens: 0,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
                success: true,
            }).await.unwrap();
        }
        let rows = store.usage_by_model(&UsageFilter::default()).unwrap();
        let sonnet = rows.iter().find(|r| r.model == "claude-sonnet-4-6").unwrap();
        assert_eq!(sonnet.billed_input_tokens, 0);
        assert!((sonnet.cost_billed_usd - 0.0002997).abs() < 1e-12);
        let unknown = rows.iter().find(|r| r.model == "gpt-unknown").unwrap();
        assert!(!unknown.priced);
        assert_eq!(unknown.cost_billed_usd, 0.0);
    }

    #[tokio::test]
    async fn usage_prices_gemini_by_record_time_and_codex_only_on_its_own_provider() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.conn.lock().execute_batch(
            "INSERT INTO accounts (account_id, provider) VALUES
             ('agy','agy'), ('codex','codex'), ('cursor','cursor');"
        ).unwrap();
        let promo_end = gw_core::pricing::GEMINI_4_PROMO_END;
        for (account, model, input, cached, at) in [
            ("agy", "gemini-4-argon", 1_000_000, 0, promo_end - 1),
            ("agy", "gemini-4-argon", 1_000_000, 0, promo_end),
            ("codex", "gpt-test", 272_000, 0, promo_end),
            ("codex", "gpt-test", 300_000, 100_000, promo_end),
            ("cursor", "gpt-test", 300_000, 100_000, promo_end),
        ] {
            store.conn.lock().execute(
                "INSERT INTO usage_records (account_id, model, input_tokens, cache_read_tokens, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![account, model, input, cached, at],
            ).unwrap();
        }
        let prices = [("gpt-test".to_owned(), gw_core::config::CodexPriceSpec {
            input: 2.0, cached_input: 0.1, output: 10.0,
            long_context: Some(gw_core::config::CodexPriceTier { input: 4.0, cached_input: 0.2, output: 15.0 }),
            ..Default::default()
        })].into();
        let filter = UsageFilter { since_unix: Some(promo_end - 1), until_unix: Some(promo_end + 1), ..Default::default() };
        let rows = store.usage_by_model_with_prices(&filter, None, &prices).unwrap();
        let gemini = rows.iter().find(|r| r.model == "gemini-4-argon").unwrap();
        assert_eq!(gemini.requests, 2);
        assert_eq!(gemini.cost_real_usd, 6.0);
        let mixed = rows.iter().find(|r| r.model == "gpt-test").unwrap();
        assert_eq!(mixed.requests, 3);
        assert_eq!(mixed.unpriced_requests, 1);
        assert!(!mixed.priced);
        let codex = store.usage_by_model_with_prices(&filter, Some("codex"), &prices).unwrap().remove(0);
        assert_eq!(codex.requests, 2);
        assert_eq!(codex.real_cache_read_tokens, 100_000);
        assert_eq!(codex.real_input_tokens, 472_000);
        assert!((codex.cost_real_usd - 1.364).abs() < 1e-9);
        assert_eq!(codex.cost_real_usd, mixed.cost_real_usd);
    }

    #[tokio::test]
    async fn usage_by_key_groups() {
        let store = SqliteStore::open_in_memory().unwrap();
        rec(&store, "k1", "m1", 100, 10, true).await;
        rec(&store, "k1", "m2", 50, 5, false).await;
        rec(&store, "k2", "m1", 200, 20, true).await;
        let rows = store.usage_by_key(&UsageFilter::default()).unwrap();
        let k1 = rows.iter().find(|r| r.client_key_id == "k1").unwrap();
        assert_eq!(k1.requests, 2);
        assert_eq!(k1.success_requests, 1);
        assert_eq!(k1.input_tokens, 150);
        let k2 = rows.iter().find(|r| r.client_key_id == "k2").unwrap();
        assert_eq!(k2.requests, 1);
    }

    async fn rec_acct(store: &SqliteStore, key: &str, acct: &str, credit: f64, ok: bool) {
        store
            .record(UsageRecord {
                client_key_id: key.into(),
                end_user: String::new(),
                lane: String::new(),
                account_id: acct.into(),
                model: "claude-opus-5-5".into(),
                service_tier: String::new(),
                input_tokens: 1000,
                output_tokens: 10,
                cache_read_tokens: 800,
                cache_creation_tokens: 0,
                real_cache_read_tokens: 0,
                metering_credit: credit,
                success: ok,
            })
            .await
            .unwrap();
    }

    /// 三个号:kiro 启用(带档位)、kiro 停用、cursor;外加一个已删号(只有用量没有账号行)。
    async fn seed_by_account(store: &SqliteStore) {
        {
            let conn = store.conn.lock();
            conn.execute_batch(
                "INSERT INTO accounts (account_id, group_name, provider, disabled, extra) VALUES
                   ('kiro-on',  'G0', 'kiro',   0, '{\"subscription_title\":\"KIRO PRO+\"}'),
                   ('kiro-off', 'G0', 'kiro',   1, '{}'),
                   ('cur-1',    'CUR','cursor', 0, '{}');",
            )
            .unwrap();
        }
        rec_acct(store, "k1", "kiro-on", 1.5, true).await;
        rec_acct(store, "k2", "kiro-on", 2.0, true).await;
        rec_acct(store, "k1", "kiro-on", -3.0, true).await; // 负积分按 0 计
        rec_acct(store, "k1", "kiro-off", 9.0, true).await;
        rec_acct(store, "k1", "cur-1", 0.0, false).await;
        rec_acct(store, "k2", "gone", 0.5, true).await;
    }

    #[tokio::test]
    async fn usage_by_account_groups_and_joins_metadata() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_by_account(&store).await;
        let rows = store.usage_by_account(&UsageFilter::default(), None).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].account_id, "kiro-off", "按积分降序");

        let on = rows.iter().find(|r| r.account_id == "kiro-on").unwrap();
        assert_eq!(on.requests, 3);
        assert_eq!(on.success_requests, 3);
        assert!((on.metering_credit - 3.5).abs() < 1e-9, "负积分须按 0 计: {}", on.metering_credit);
        assert_eq!(on.input_tokens, 3000);
        assert_eq!(on.cache_read_tokens, 2400);
        assert!(on.last_used_at > 0);
        assert_eq!(on.provider.as_deref(), Some("kiro"));
        assert_eq!(on.group_name.as_deref(), Some("G0"));
        assert_eq!(on.disabled, Some(false));
        assert_eq!(on.subscription_title.as_deref(), Some("KIRO PRO+"));

        let off = rows.iter().find(|r| r.account_id == "kiro-off").unwrap();
        assert_eq!(off.disabled, Some(true));
        assert_eq!(off.subscription_title, None, "extra 里没有档位 → None");

        let cur = rows.iter().find(|r| r.account_id == "cur-1").unwrap();
        assert_eq!(cur.success_requests, 0);
        assert_eq!(cur.provider.as_deref(), Some("cursor"));

        let gone = rows.iter().find(|r| r.account_id == "gone").unwrap();
        assert_eq!(gone.provider, None, "已删号元信息全为 None");
        assert_eq!(gone.disabled, None);
        assert_eq!(gone.group_name, None);
    }

    #[tokio::test]
    async fn usage_by_account_respects_key_and_time_filters() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_by_account(&store).await;
        let only_k2 = UsageFilter {
            client_key_id: Some("k2".into()),
            ..Default::default()
        };
        let rows = store.usage_by_account(&only_k2, None).unwrap();
        let ids: Vec<_> = rows.iter().map(|r| r.account_id.as_str()).collect();
        assert_eq!(ids, ["kiro-on", "gone"], "key 筛选只留该客户落到的号");
        assert!((rows[0].metering_credit - 2.0).abs() < 1e-9);

        let future = UsageFilter {
            since_unix: Some(9_999_999_999),
            ..Default::default()
        };
        assert!(store.usage_by_account(&future, None).unwrap().is_empty());
    }

    #[tokio::test]
    async fn usage_by_account_restricts_to_given_ids() {
        let store = SqliteStore::open_in_memory().unwrap();
        seed_by_account(&store).await;
        let wanted = vec!["kiro-off".to_string(), "gone".to_string(), "nobody".to_string()];
        let rows = store
            .usage_by_account(&UsageFilter::default(), Some(&wanted))
            .unwrap();
        let ids: Vec<_> = rows.iter().map(|r| r.account_id.as_str()).collect();
        assert_eq!(ids, ["kiro-off", "gone"], "只算指定的号(停用号也算;无用量的号不出行)");

        // id 限定与 key 筛选叠加:占位符编号须接在 ?3(key)之后。
        let k2 = UsageFilter {
            client_key_id: Some("k2".into()),
            ..Default::default()
        };
        let rows = store.usage_by_account(&k2, Some(&wanted)).unwrap();
        let ids: Vec<_> = rows.iter().map(|r| r.account_id.as_str()).collect();
        assert_eq!(ids, ["gone"]);

        assert!(store
            .usage_by_account(&UsageFilter::default(), Some(&[]))
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn usage_summary_respects_since_filter() {
        let store = SqliteStore::open_in_memory().unwrap();
        rec(&store, "k1", "m1", 100, 10, true).await;
        // since 在未来 → 过滤掉刚写入的行。
        let future = 9_999_999_999i64;
        let s = store
            .usage_summary(&UsageFilter {
                since_unix: Some(future),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(s.requests, 0, "since 在未来应过滤掉所有行");
    }

    // ───────── API key CRUD ─────────

    #[test]
    fn list_api_keys_returns_fields_newest_first() {
        let store = SqliteStore::open_in_memory().unwrap();
        assert!(store.create_api_key("sk-old", Some("老客户"), None).unwrap());
        assert!(store.create_api_key("sk-new", None, None).unwrap());
        {
            // created_at 默认同秒,手动拉开以测排序。
            let conn = store.conn.lock();
            conn.execute("UPDATE api_keys SET created_at=100 WHERE key='sk-old'", [])
                .unwrap();
            conn.execute("UPDATE api_keys SET created_at=200 WHERE key='sk-new'", [])
                .unwrap();
        }
        let rows = store.list_api_keys().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].key, "sk-new", "新建的排前面");
        assert_eq!(rows[0].label, None);
        assert_eq!(rows[0].created_at, 200);
        assert!(!rows[0].disabled);
        assert_eq!(rows[1].key, "sk-old");
        assert_eq!(rows[1].label.as_deref(), Some("老客户"));
    }

    #[test]
    fn list_api_keys_same_second_newest_insert_first() {
        // created_at 秒级精度:同秒创建时按插入序(rowid)倒序兜底,
        // 保证"新建项在顶部"(对抗审查 Skeptic#3)。
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_api_key("sk-aa-tiebreak", None, None).unwrap();
        store.create_api_key("sk-zz-tiebreak", None, None).unwrap();
        {
            let conn = store.conn.lock();
            conn.execute("UPDATE api_keys SET created_at=500", []).unwrap();
        }
        let rows = store.list_api_keys().unwrap();
        assert_eq!(rows[0].key, "sk-zz-tiebreak", "同秒时后插入的排前面");
        assert_eq!(rows[1].key, "sk-aa-tiebreak");
    }

    #[test]
    fn create_api_key_rejects_duplicate() {
        let store = SqliteStore::open_in_memory().unwrap();
        assert!(store.create_api_key("sk-dup", None, None).unwrap(), "首次创建成功");
        assert!(!store.create_api_key("sk-dup", Some("again"), None).unwrap(), "重复创建返回 false");
        // 重复创建不得覆盖已有行。
        let row = store.get_api_key("sk-dup").unwrap().unwrap();
        assert_eq!(row.label, None, "重复创建不能改写已有 label");
    }

    #[test]
    fn get_api_key_none_for_unknown() {
        let store = SqliteStore::open_in_memory().unwrap();
        assert!(store.get_api_key("sk-nope").unwrap().is_none());
    }

    #[tokio::test]
    async fn update_api_key_partial_fields() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_api_key("sk-u", Some("初始"), None).unwrap();

        // 只改 disabled,label 不动。
        let only_disable = ApiKeyPatch { disabled: Some(true), ..Default::default() };
        assert!(store.update_api_key("sk-u", &only_disable).unwrap());
        let row = store.get_api_key("sk-u").unwrap().unwrap();
        assert!(row.disabled);
        assert_eq!(row.label.as_deref(), Some("初始"));
        // 禁用后鉴权应报告 disabled(router 据此拒绝)。
        assert!(store.authenticate("sk-u").await.unwrap().unwrap().disabled);

        // 只改 label,disabled 不动;空串=清空备注 → NULL(与创建路径一致,
        // 避免 ''/NULL 双态,对抗审查 Architect#5)。
        let clear_label = ApiKeyPatch { label: Some(String::new()), ..Default::default() };
        assert!(store.update_api_key("sk-u", &clear_label).unwrap());
        let row = store.get_api_key("sk-u").unwrap().unwrap();
        assert_eq!(row.label, None, "清空备注应落 NULL 而非空串");
        assert!(row.disabled, "改 label 不得动 disabled");

        // 不存在的 key 返回 false。
        let set_label = ApiKeyPatch { label: Some("x".into()), ..Default::default() };
        assert!(!store.update_api_key("sk-ghost", &set_label).unwrap());
        // 全缺省 = 存在性检查。
        assert!(store.update_api_key("sk-u", &ApiKeyPatch::default()).unwrap());
        assert!(!store.update_api_key("sk-ghost", &ApiKeyPatch::default()).unwrap());
    }

    #[tokio::test]
    async fn delete_api_key_removes_only_target() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_api_key("sk-del", None, None).unwrap();
        store.create_api_key("sk-keep", None, None).unwrap();
        // 删除前先留一条 usage,验证历史归属不被联动清除。
        rec(&store, "sk-del", "m1", 10, 1, true).await;

        assert!(store.delete_api_key("sk-del").unwrap());
        assert!(!store.delete_api_key("sk-del").unwrap(), "二次删除返回 false");
        assert!(store.authenticate("sk-del").await.unwrap().is_none(), "删除后鉴权失效");
        assert!(store.get_api_key("sk-keep").unwrap().is_some());
        // usage 历史保留(按 key 统计仍可见)。
        let by_key = store.usage_by_key(&UsageFilter::default()).unwrap();
        assert!(by_key.iter().any(|r| r.client_key_id == "sk-del"));
    }

    // ───────── 分组 CRUD ─────────

    #[test]
    fn groups_crud_lifecycle() {
        let store = SqliteStore::open_in_memory().unwrap();
        assert!(store.create_group("G0", "#7c6cf6", "主组").unwrap());
        assert!(!store.create_group("G0", "", "").unwrap(), "重名返回 false");
        assert!(store.create_group("G1", "", "").unwrap());

        // 计数:G0 挂 1 账号 + 2 key;G1 空。
        store
            .create_account("kiro-01", "G0", "kiro", 1, r#"{"refresh_token":"rt-1"}"#)
            .unwrap();
        store.create_api_key("sk-g0-a", None, Some("G0")).unwrap();
        store.create_api_key("sk-g0-b", None, Some("G0")).unwrap();

        let groups = store.list_groups().unwrap();
        assert_eq!(groups.len(), 2);
        let g0 = groups.iter().find(|g| g.name == "G0").unwrap();
        assert_eq!(g0.color, "#7c6cf6");
        assert_eq!(g0.note, "主组");
        assert_eq!(g0.account_count, 1);
        assert_eq!(g0.key_count, 2);
        let g1 = groups.iter().find(|g| g.name == "G1").unwrap();
        assert_eq!((g1.account_count, g1.key_count), (0, 0));

        // 部分更新:只改 color,note 不动。
        assert!(store.update_group("G0", Some("#ff0000"), None).unwrap());
        let g0 = store.list_groups().unwrap().into_iter().find(|g| g.name == "G0").unwrap();
        assert_eq!(g0.color, "#ff0000");
        assert_eq!(g0.note, "主组");
        assert!(!store.update_group("GX", Some("#000"), None).unwrap());

        // 仍有 key 绑定时**必须拒绝**:删组会把 key 的 group_name 清空,而 router 把空组名
        // 回落到主组 —— 等于把这些客户静默提权成主组的不受限访问。
        assert_eq!(store.delete_group("G0").unwrap(), DeleteGroupOutcome::HasKeys(2));
        assert!(store.get_api_key("sk-g0-a").unwrap().unwrap().group_name == "G0", "被拒的删除不得留痕");

        for k in ["sk-g0-a", "sk-g0-b"] {
            store
                .update_api_key(k, &ApiKeyPatch { group_name: Some("G1".into()), ..Default::default() })
                .unwrap();
        }
        // 仍是账号的 owner 时**也必须拒绝**:删组若顺手把归属清空,这些号会变成没有任何
        // worker 加载的孤儿,而借用它们的别的组会当场全量 503,且删的人看不出因果。
        assert_eq!(store.delete_group("G0").unwrap(), DeleteGroupOutcome::IsOwner(1));
        assert_eq!(
            store.get_account("kiro-01").unwrap().unwrap().group_name,
            "G0",
            "被拒的删除绝不能动账号归属"
        );

        // 账号迁到别的 owner 之后才允许删;成员边一并清理(不留悬空边)。
        store
            .update_account(
                "kiro-01",
                &AccountPatch { group_name: Some("G1".into()), ..Default::default() },
            )
            .unwrap();
        assert_eq!(store.delete_group("G0").unwrap(), DeleteGroupOutcome::Deleted);
        assert_eq!(store.delete_group("G0").unwrap(), DeleteGroupOutcome::NotFound, "二次删除报 NotFound");
        assert!(store.list_group_members("G0").unwrap().is_empty(), "成员边必须一并删掉");
    }

    /// 下线一个组的正确姿势:清空成员边。组还在、key 还绑着,但选不出账号 → 立即 503,
    /// 客户不会被静默提权到主组。这必须是**一步**动作,而不是 GET 一遍再发 N 次 DELETE。
    #[test]
    fn clear_members_is_the_one_step_offline_path() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_group("LOW", "", "").unwrap();
        store.create_group("G0", "", "").unwrap();
        for id in ["a", "b", "c"] {
            store.create_account(id, "G0", "kiro", 2, "{}").unwrap();
            store.upsert_membership(id, "LOW", 0).unwrap();
        }
        store.create_api_key("sk-low", None, Some("LOW")).unwrap();

        assert_eq!(store.clear_group_members("LOW").unwrap(), 3);
        assert!(store.list_group_members("LOW").unwrap().is_empty());
        // key 仍绑在组上(没有被打回未分组 → 不会回落主组拿到全部账号)。
        assert_eq!(store.get_api_key("sk-low").unwrap().unwrap().group_name, "LOW");
        // 归属不受影响:这些号还归 G0 管,G0 的客户照常用。
        assert_eq!(store.list_group_members("G0").unwrap().len(), 3);
    }

    // ───────── 账号 CRUD ─────────

    #[test]
    fn accounts_crud_lifecycle() {
        let store = SqliteStore::open_in_memory().unwrap();
        assert!(store
            .create_account("kiro-01", "G0", "kiro", 2, r#"{"refresh_token":"rt-1","priority":10}"#)
            .unwrap());
        assert!(!store
            .create_account("kiro-01", "G1", "kiro", 1, "{}")
            .unwrap(), "重复 account_id 返回 false");

        let a = store.get_account("kiro-01").unwrap().unwrap();
        assert_eq!(a.group_name, "G0");
        assert_eq!(a.provider, "kiro");
        assert_eq!(a.max_concurrency, 2);
        assert!(!a.disabled);
        assert!(a.extra.contains("rt-1"));

        // 部分更新:换组 + 禁用,extra 不动。
        let patch = AccountPatch {
            group_name: Some("G1".into()),
            disabled: Some(true),
            ..Default::default()
        };
        assert_eq!(store.update_account("kiro-01", &patch).unwrap(), UpdateAccountOutcome::Ok);
        let a = store.get_account("kiro-01").unwrap().unwrap();
        assert_eq!(a.group_name, "G1");
        assert!(a.disabled);
        assert!(a.extra.contains("rt-1"), "未指定 extra 不得改动");

        // 刷新回写:整体替换 extra(rolling refresh_token 持久化)。
        assert!(store
            .update_account_extra("kiro-01", r#"{"refresh_token":"rt-2-rolled"}"#)
            .unwrap());
        let a = store.get_account("kiro-01").unwrap().unwrap();
        assert!(a.extra.contains("rt-2-rolled"));
        assert!(!store.update_account_extra("ghost", "{}").unwrap());

        // 列表 + 删除。
        store.create_account("kiro-02", "G0", "kiro", 1, "{}").unwrap();
        assert_eq!(store.list_accounts().unwrap().len(), 2);
        assert!(store.delete_account("kiro-02").unwrap());
        assert!(!store.delete_account("kiro-02").unwrap());
        assert!(store.get_account("kiro-02").unwrap().is_none());
    }

    #[test]
    fn bump_account_counters_tallies_success_and_failure() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_account("kiro-c", "G0", "kiro", 2, "{}").unwrap();
        // 新号从 0 起算(additive 默认列)。
        let a = store.get_account("kiro-c").unwrap().unwrap();
        assert_eq!(a.success_count, 0);
        assert_eq!(a.failure_count, 0);
        // 3 成功 + 2 失败,独立累加。
        for _ in 0..3 {
            store.bump_account_counters("kiro-c", true).unwrap();
        }
        store.bump_account_counters("kiro-c", false).unwrap();
        store.bump_account_counters("kiro-c", false).unwrap();
        let a = store.get_account("kiro-c").unwrap().unwrap();
        assert_eq!(a.success_count, 3);
        assert_eq!(a.failure_count, 2);
        // list_accounts 也带上计数(前端读取路径)。
        let row = store
            .list_accounts()
            .unwrap()
            .into_iter()
            .find(|r| r.account_id == "kiro-c")
            .unwrap();
        assert_eq!(row.success_count, 3);
        assert_eq!(row.failure_count, 2);
        // 空 account_id 跳过;ghost 账号 UPDATE 影响 0 行——不报错、不建行。
        store.bump_account_counters("", true).unwrap();
        store.bump_account_counters("ghost", false).unwrap();
        assert!(store.get_account("ghost").unwrap().is_none());
    }

    #[test]
    fn merge_account_extra_keeps_unrelated_fields() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .create_account(
                "kiro-m",
                "G0",
                "kiro",
                1,
                r#"{"refresh_token":"rt-old","priority":5,"region":"us-east-1"}"#,
            )
            .unwrap();
        // 模拟刷新回写:只带变化的 token 字段。
        assert!(store
            .merge_account_extra("kiro-m", r#"{"refresh_token":"rt-new","access_token":"at-1"}"#)
            .unwrap());
        let a = store.get_account("kiro-m").unwrap().unwrap();
        assert!(a.extra.contains("rt-new"));
        assert!(a.extra.contains("at-1"));
        assert!(a.extra.contains(r#""priority":5"#), "未触及字段必须保留");
        assert!(a.extra.contains("us-east-1"), "未触及字段必须保留");
        assert!(!store.merge_account_extra("ghost", "{}").unwrap());
    }

    #[test]
    fn group_exists_checks() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_group("G0", "", "").unwrap();
        assert!(store.group_exists("G0").unwrap());
        assert!(!store.group_exists("G0-typo").unwrap());
    }

    #[test]
    fn load_owned_accounts_converts_to_runtime_account() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .create_account(
                "kiro-01",
                "G0",
                "kiro",
                3,
                r#"{"refresh_token":"rt-1","priority":5}"#,
            )
            .unwrap();
        store.create_account("kiro-02", "G1", "kiro", 1, "{}").unwrap();
        // 禁用的账号也要返回(调度器自己看 disabled 字段)。
        store.create_account("kiro-03", "G0", "kiro", 1, "{}").unwrap();
        store
            .update_account("kiro-03", &AccountPatch { disabled: Some(true), ..Default::default() })
            .unwrap();

        let accounts = store.load_owned_accounts("G0").unwrap();
        assert_eq!(accounts.len(), 2, "只取 G0,含禁用账号");
        let a1 = accounts.iter().find(|a| a.account_id == "kiro-01").unwrap();
        assert_eq!(a1.provider, "kiro");
        assert_eq!(a1.max_concurrency, 3);
        assert_eq!(a1.extra_str("refresh_token"), Some("rt-1"));
        assert_eq!(a1.extra.get("priority").and_then(|v| v.as_i64()), Some(5));
        let a3 = accounts.iter().find(|a| a.account_id == "kiro-03").unwrap();
        assert!(a3.disabled);
    }

    /// 暖机号龄事实源:accounts.created_at 必须原样带进运行时 Account,
    /// 丢了它(=0)暖机会对所有号失效(fail-open 到不限速)。
    #[test]
    fn load_owned_accounts_carries_created_at_for_warmup() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_account("k1", "G0", "kiro", 1, "{}").unwrap();
        let row = store.get_account("k1").unwrap().unwrap();
        let accounts = store.load_owned_accounts("G0").unwrap();
        assert_eq!(accounts.len(), 1);
        assert!(row.created_at > 0, "建库即应有建档时刻");
        assert_eq!(accounts[0].created_at, row.created_at, "created_at 必须直通");
    }

    #[test]
    fn import_accounts_yaml_idempotent() {
        let yaml = r#"
groups:
  G0:
    provider: kiro
    accounts:
      - account_id: kiro-01
        refresh_token: rt-1
      - account_id: kiro-02
        refresh_token: rt-2
  G1:
    provider: kiro
    accounts:
      - account_id: kiro-03
        refresh_token: rt-3
"#;
        let cfg: AccountsConfig = serde_yaml::from_str(yaml).unwrap();
        let store = SqliteStore::open_in_memory().unwrap();

        let n = store.import_accounts(&cfg).unwrap();
        assert_eq!(n, 3, "首次导入 3 账号");
        assert_eq!(store.list_groups().unwrap().len(), 2, "组同步建出");
        let a = store.get_account("kiro-01").unwrap().unwrap();
        assert_eq!(a.group_name, "G0");
        assert!(a.extra.contains("rt-1"), "extra 字段(refresh_token)进库");

        // 二次导入:已有行不覆盖(DB 是事实源,yaml 只是首次播种)。
        store.update_account_extra("kiro-01", r#"{"refresh_token":"rt-1-rolled"}"#).unwrap();
        let n = store.import_accounts(&cfg).unwrap();
        assert_eq!(n, 0, "幂等:无新增");
        let a = store.get_account("kiro-01").unwrap().unwrap();
        assert!(a.extra.contains("rt-1-rolled"), "导入不得回滚已 roll 的 token");
    }

    // ───────── per-key 限额 ─────────

    #[tokio::test]
    async fn quota_set_clear_and_over_quota_in_auth() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_api_key("sk-q", None, None).unwrap();

        // 无限额:over_quota = false。
        assert!(!store.authenticate("sk-q").await.unwrap().unwrap().over_quota);

        // 设限额 100:未用 → false。
        let set = ApiKeyPatch { quota_tokens: Some(100), ..Default::default() };
        assert!(store.update_api_key("sk-q", &set).unwrap());
        let row = store.get_api_key("sk-q").unwrap().unwrap();
        assert_eq!(row.quota_tokens, Some(100));
        assert!(!store.authenticate("sk-q").await.unwrap().unwrap().over_quota);

        // 消耗 120(input 100 + output 20)→ 超限。
        rec(&store, "sk-q", "m1", 100, 20, true).await;
        let row = store.get_api_key("sk-q").unwrap().unwrap();
        assert_eq!(row.used_tokens, 120, "used = input+output");
        assert!(store.authenticate("sk-q").await.unwrap().unwrap().over_quota);

        // 重置已用 → 恢复。
        let reset = ApiKeyPatch { reset_used: true, ..Default::default() };
        assert!(store.update_api_key("sk-q", &reset).unwrap());
        assert!(!store.authenticate("sk-q").await.unwrap().unwrap().over_quota);

        // 清除限额(<=0)→ NULL,不限。
        rec(&store, "sk-q", "m1", 500, 0, true).await;
        let clear = ApiKeyPatch { quota_tokens: Some(0), ..Default::default() };
        assert!(store.update_api_key("sk-q", &clear).unwrap());
        let row = store.get_api_key("sk-q").unwrap().unwrap();
        assert_eq!(row.quota_tokens, None);
        assert!(!store.authenticate("sk-q").await.unwrap().unwrap().over_quota);
    }

    #[tokio::test]
    async fn record_skips_quota_bump_for_unattributed() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_api_key("sk-other", None, None).unwrap();
        // 未归属 usage(client_key_id 空)不影响任何 key 的 used_tokens。
        rec(&store, "", "m1", 999, 1, true).await;
        assert_eq!(store.get_api_key("sk-other").unwrap().unwrap().used_tokens, 0);
    }

    #[tokio::test]
    async fn file_backed_stats_see_writes_from_main_connection() {
        // 守卫:统计查询走独立读连接后,必须仍能看到主连接的已提交写入
        // (WAL 跨连接可见性),否则 admin 看板会展示陈旧/空数据。
        let path = std::env::temp_dir().join(format!(
            "gw-store-stats-test-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let store = SqliteStore::open(&path).unwrap();
            rec(&store, "k1", "m1", 100, 10, true).await;
            let s = store.usage_summary(&UsageFilter::default()).unwrap();
            assert_eq!(s.requests, 1, "统计读连接必须看到主连接的写入");
            assert!(store.create_api_key("sk-file-guard-1", None, None).unwrap());
            assert_eq!(store.list_api_keys().unwrap().len(), 1);
        }
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    #[tokio::test]
    async fn usage_record_saturates_huge_token_count() {
        // u64 超 i64::MAX 时应饱和(不静默回绕成负数,污染计费)。
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .record(UsageRecord {
                client_key_id: String::new(),
                end_user: String::new(),
                lane: String::new(),
                account_id: "big".into(),
                model: "m".into(),
                service_tier: String::new(),
                input_tokens: u64::MAX,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
                success: true,
            })
            .await
            .unwrap();
        let conn = store.conn.lock();
        let in_t: i64 = conn
            .query_row(
                "SELECT input_tokens FROM usage_records WHERE account_id='big'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(in_t, i64::MAX, "超 i64 的 token 数应饱和而非回绕成负数");
    }

    fn mk_log(account: &str, model: &str, success: bool) -> RequestLog {
        RequestLog {
            client_key_id: "k1".into(),
            end_user: "yapi:u123".into(),
            lane: String::new(),
            account_id: account.into(),
            model: model.into(),
            stream: true,
            success,
            status_code: Some(if success { 200 } else { 429 }),
            error_kind: if success { None } else { Some("rate_limited".into()) },
            duration_ms: Some(1234),
            ttfb_ms: Some(200),
            input_tokens: 10,
            output_tokens: 20,
            cache_read_tokens: 5,
            cache_creation_tokens: 0,
            reported_tokens: 999,
            real_cache_read_tokens: 3,
            metering_credit: 0.4321,
            client_payload: format!(r#"{{"model":"{model}","orig":true}}"#),
            kiro_payload: format!(r#"{{"conversationState":"for-{account}"}}"#),
            response_payload: format!(r#"{{"type":"message","role":"assistant","model":"{model}"}}"#),
            blobs: Vec::new(),
        }
    }

    fn mk_blob(hash: &str) -> LogBlob {
        LogBlob {
            hash: hash.into(),
            media_type: "image/png".into(),
            data: format!("data-of-{hash}"),
            bytes: 10,
        }
    }

    #[test]
    fn reqlog_row_ncols_matches_column_list() {
        assert_eq!(SqliteStore::REQLOG_ROW_COLS.split(',').count(), SqliteStore::REQLOG_ROW_NCOLS);
    }

    #[test]
    fn request_log_roundtrip_and_detail() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.insert_request_log(&mk_log("kiro-1", "claude-opus-4-8", true), 2000).unwrap();

        let rows = store
            .list_request_logs(&RequestLogFilter::default(), 100)
            .unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.account_id, "kiro-1");
        assert_eq!(row.model, "claude-opus-4-8");
        assert!(row.stream && row.success);
        assert_eq!(row.reported_tokens, 999);
        assert_eq!(row.end_user, "yapi:u123", "终端用户列往返");
        // 真/credit 列往返:真实命中 + Kiro 原生计费(f64)正确存读。
        assert_eq!(row.real_cache_read_tokens, 3);
        assert!((row.metering_credit - 0.4321).abs() < 1e-9);

        // 详情含完整 payload。
        let detail = store.get_request_log(row.id).unwrap().expect("应存在");
        assert!(detail.kiro_payload.contains("for-kiro-1"));
        assert!(detail.client_payload.contains("\"orig\":true"));
        assert_eq!(detail.row.end_user, "yapi:u123");
        // 模型回复(response_payload)gzip 往返无损。
        assert!(detail.response_payload.contains("\"role\":\"assistant\""));
        // 不存在的 id → None。
        assert!(store.get_request_log(999_999).unwrap().is_none());
    }

    #[test]
    fn request_log_blobs_dedup_and_returned_in_detail() {
        let store = SqliteStore::open_in_memory().unwrap();
        // 两条日志各引用同一张图(同 hash)→ log_blobs 只存一份(去重)。
        let mut l1 = mk_log("a", "opus", true);
        l1.blobs = vec![mk_blob("hashX"), mk_blob("hashY")];
        store.insert_request_log(&l1, 2000).unwrap();
        let mut l2 = mk_log("b", "opus", true);
        l2.blobs = vec![mk_blob("hashX")]; // 与 l1 共享 hashX
        store.insert_request_log(&l2, 2000).unwrap();

        assert_eq!(store.count_log_blobs(), 2, "hashX 去重 → 共 2 个唯一 blob");
        // 详情按 log 取回各自引用的 blob。
        let rows = store
            .list_request_logs(&RequestLogFilter::default(), 100)
            .unwrap();
        let id_l2 = rows[0].id; // 最新
        let id_l1 = rows[1].id;
        let d1 = store.get_request_log(id_l1).unwrap().unwrap();
        let mut hashes1: Vec<_> = d1.blobs.iter().map(|b| b.hash.clone()).collect();
        hashes1.sort();
        assert_eq!(hashes1, vec!["hashX", "hashY"]);
        let d2 = store.get_request_log(id_l2).unwrap().unwrap();
        assert_eq!(d2.blobs.len(), 1);
        assert_eq!(d2.blobs[0].hash, "hashX");
    }

    #[test]
    fn request_log_blob_gc_removes_orphans_on_trim() {
        let store = SqliteStore::open_in_memory().unwrap();
        // cap=1:每插一条就把更早的全裁掉,其独有 blob 应被 GC。
        let mut l1 = mk_log("a", "opus", true);
        l1.blobs = vec![mk_blob("only-in-1")];
        store.insert_request_log(&l1, 1).unwrap();
        assert_eq!(store.count_log_blobs(), 1);

        let mut l2 = mk_log("b", "opus", true);
        l2.blobs = vec![mk_blob("only-in-2")];
        store.insert_request_log(&l2, 1).unwrap(); // l1 被裁,only-in-1 应被 GC
        assert_eq!(store.count_log_blobs(), 1, "孤儿 blob 应随裁剪清掉");
        let rows = store
            .list_request_logs(&RequestLogFilter::default(), 100)
            .unwrap();
        assert_eq!(rows.len(), 1);
        let d = store.get_request_log(rows[0].id).unwrap().unwrap();
        assert_eq!(d.blobs.len(), 1);
        assert_eq!(d.blobs[0].hash, "only-in-2");
    }

    fn count_blob_refs(store: &SqliteStore) -> i64 {
        store
            .conn
            .lock()
            .query_row("SELECT COUNT(*) FROM log_blob_refs", [], |r| r.get(0))
            .unwrap()
    }

    fn blob_hashes(store: &SqliteStore) -> Vec<String> {
        let conn = store.conn.lock();
        let mut stmt = conn.prepare("SELECT hash FROM log_blobs ORDER BY hash").unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn request_log_dedupes_blobs_within_one_log() {
        let store = SqliteStore::open_in_memory().unwrap();
        // client 与 upstream 各带同一张图:首个(client,有 media_type)生效,同 hash 只入库一次。
        let mut upstream_copy = mk_blob("hashX");
        upstream_copy.media_type = String::new();
        let mut log = mk_log("a", "opus", true);
        log.blobs = vec![mk_blob("hashX"), upstream_copy, mk_blob("hashY"), mk_blob("hashX")];
        store.insert_request_log(&log, 2000).unwrap();

        assert_eq!(store.count_log_blobs(), 2);
        assert_eq!(count_blob_refs(&store), 2);
        let rows = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap();
        let mut d = store.get_request_log(rows[0].id).unwrap().unwrap();
        d.blobs.sort_by(|a, b| a.hash.cmp(&b.hash));
        assert_eq!(d.blobs.len(), 2);
        assert_eq!(d.blobs[0].hash, "hashX");
        assert_eq!(d.blobs[0].media_type, "image/png", "首次出现的 media_type 生效");
        assert_eq!(d.blobs[0].data, "data-of-hashX");
        assert_eq!(d.blobs[1].hash, "hashY");
    }

    #[test]
    fn insert_log_blob_skips_existing_hash() {
        let store = SqliteStore::open_in_memory().unwrap();
        let conn = store.conn.lock();
        assert!(SqliteStore::insert_log_blob(&conn, &mk_blob("h")).unwrap(), "新 hash 写入");
        let mut again = mk_blob("h");
        again.data = "different-data-must-not-be-written".into();
        again.media_type = "image/jpeg".into();
        assert!(!SqliteStore::insert_log_blob(&conn, &again).unwrap(), "已存在的 hash 不再写");
        let (data, mt): (String, String) = conn
            .query_row("SELECT data, media_type FROM log_blobs WHERE hash='h'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(data, "data-of-h");
        assert_eq!(mt, "image/png");
    }

    #[test]
    fn request_log_trim_gc_removes_only_unreferenced_blobs() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut l1 = mk_log("a", "opus", true);
        l1.blobs = vec![mk_blob("shared"), mk_blob("only1")];
        store.insert_request_log(&l1, 2).unwrap();
        let mut l2 = mk_log("b", "opus", true);
        l2.blobs = vec![mk_blob("shared")];
        store.insert_request_log(&l2, 2).unwrap();
        let mut l3 = mk_log("c", "opus", true);
        l3.blobs = vec![mk_blob("only3")];
        store.insert_request_log(&l3, 2).unwrap(); // 裁掉 l1:only1 孤儿,shared 仍被 l2 引用
        assert_eq!(blob_hashes(&store), vec!["only3", "shared"]);

        store.insert_request_log(&mk_log("d", "opus", true), 2).unwrap(); // 裁掉 l2
        assert_eq!(blob_hashes(&store), vec!["only3"]);
        assert_eq!(count_blob_refs(&store), 1);
        let rows = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap();
        assert_eq!(rows.len(), 2);
        let d3 = store.get_request_log(rows[1].id).unwrap().unwrap();
        assert_eq!(d3.blobs.len(), 1);
        assert_eq!(d3.blobs[0].data, "data-of-only3");
    }

    #[test]
    fn request_log_full_blob_sweep_runs_periodically_not_every_trim() {
        let store = SqliteStore::open_in_memory().unwrap();
        for i in 0..3 {
            store.insert_request_log(&mk_log(&format!("a{i}"), "m", true), 1).unwrap();
        }
        // 不经裁剪路径的孤儿(如旧版本遗留):日常裁剪只看被裁日志的 hash,不碰它。
        store
            .conn
            .lock()
            .execute("INSERT INTO log_blobs (hash, data) VALUES ('stray', 'x')", [])
            .unwrap();
        store.insert_request_log(&mk_log("b", "m", true), 1).unwrap();
        assert_eq!(blob_hashes(&store), vec!["stray"]);
        // 到节拍则全量扫一遍。
        store.log_trims.store(LOG_BLOB_FULL_GC_EVERY, Ordering::Relaxed);
        store.insert_request_log(&mk_log("c", "m", true), 1).unwrap();
        assert!(blob_hashes(&store).is_empty());
    }

    #[test]
    fn gzip_log_json_matches_serialized_text() {
        let v = serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "中文 😀 \"quoted\" \\ \n\t\u{1}"}],
            "n": [1, -2, 3.5, 1e300, 0.1],
            "big": "x".repeat(300_000),
            "nested": {"null": null, "t": true, "empty": {}, "arr": []},
        });
        let text = serde_json::to_string(&v).unwrap();
        let gz = gzip_log_json(&v, usize::MAX).unwrap();
        assert_eq!(&gz[..2], &[0x1f, 0x8b]);
        assert_eq!(ungzip_text(gz), text);
        // 恰好等于上限仍流式;超一字节交还调用方走截断路径。
        assert_eq!(ungzip_text(gzip_log_json(&v, text.len()).unwrap()), text);
        assert!(gzip_log_json(&v, text.len() - 1).is_none());
        assert_eq!(
            ungzip_text(gzip_log_json(&serde_json::Value::Null, 16).unwrap()),
            "null"
        );
    }

    #[test]
    fn old_schema_request_log_db_upgrades_and_gcs() {
        let path = std::env::temp_dir().join(format!(
            "gw-store-oldlog-test-{}.db",
            std::process::id()
        ));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
        {
            // 旧版库:无 response_payload/真命中列、无 idx_blobref_hash、报文是明文 TEXT,
            // 并带一个遗留孤儿 blob。
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE request_logs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
                    client_key_id TEXT NOT NULL DEFAULT '', account_id TEXT NOT NULL DEFAULT '',
                    model TEXT NOT NULL DEFAULT '', stream INTEGER NOT NULL DEFAULT 0,
                    success INTEGER NOT NULL DEFAULT 1, status_code INTEGER, error_kind TEXT,
                    duration_ms INTEGER, ttfb_ms INTEGER,
                    input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
                    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                    cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
                    reported_tokens INTEGER NOT NULL DEFAULT 0,
                    client_payload TEXT NOT NULL DEFAULT '', kiro_payload TEXT NOT NULL DEFAULT '');
                 CREATE TABLE log_blobs (hash TEXT PRIMARY KEY, media_type TEXT NOT NULL DEFAULT '',
                    data TEXT NOT NULL, bytes INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')));
                 CREATE TABLE log_blob_refs (log_id INTEGER NOT NULL, hash TEXT NOT NULL,
                    PRIMARY KEY (log_id, hash));
                 INSERT INTO request_logs (account_id, model, client_payload, kiro_payload)
                    VALUES ('old1', 'm', '{\"legacy\":1}', 'k1'), ('old2', 'm', '{\"legacy\":2}', 'k2');
                 INSERT INTO log_blobs (hash, media_type, data, bytes) VALUES
                    ('legacy-shared', 'image/png', 'LS', 2), ('legacy-only1', '', 'L1', 2),
                    ('legacy-orphan', '', 'LO', 2);
                 INSERT INTO log_blob_refs (log_id, hash) VALUES
                    (1, 'legacy-shared'), (1, 'legacy-only1'), (2, 'legacy-shared');",
            )
            .unwrap();
        }
        {
            let store = SqliteStore::open(&path).unwrap();
            let has_idx: i64 = store
                .conn
                .lock()
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_blobref_hash'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(has_idx, 1, "旧库打开即补 refs(hash) 索引");
            let rows = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap();
            assert_eq!(rows.len(), 2);
            let old2 = store.get_request_log(rows[0].id).unwrap().unwrap();
            assert_eq!(old2.client_payload, "{\"legacy\":2}");
            assert_eq!(old2.response_payload, "");
            assert_eq!(old2.blobs.len(), 1);

            // cap=2 裁掉 old1:legacy-only1 由定向 GC 清掉,遗留孤儿由本进程首次裁剪的全量扫描清掉,
            // legacy-shared 仍被 old2 引用。
            let mut l = mk_log("new", "m", true);
            l.blobs = vec![mk_blob("legacy-shared"), mk_blob("fresh")];
            store.insert_request_log(&l, 2).unwrap();
            assert_eq!(blob_hashes(&store), vec!["fresh", "legacy-shared"]);
            let rows = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap();
            assert_eq!(rows.len(), 2);
            let newest = store.get_request_log(rows[0].id).unwrap().unwrap();
            assert_eq!(newest.client_payload, l.client_payload);
            assert_eq!(newest.response_payload, l.response_payload);
            let shared = newest.blobs.iter().find(|b| b.hash == "legacy-shared").unwrap();
            assert_eq!(shared.data, "LS", "已有 hash 保留旧数据");
        }
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }

    #[test]
    fn request_log_payload_gzip_roundtrip_full_text() {
        let store = SqliteStore::open_in_memory().unwrap();
        // 超过旧 512KiB 截断阈值的大报文:gzip 全文存储,详情应原样取回(不截断)。
        let big_text = "中文长正文 abc ".repeat(60_000); // ~ 数百 KB
        let mut log = mk_log("a", "opus", true);
        log.client_payload = format!(r#"{{"messages":[{{"role":"user","content":"{big_text}"}}]}}"#);
        store.insert_request_log(&log, 2000).unwrap();
        let rows = store.list_request_logs(&RequestLogFilter::default(), 50).unwrap();
        let d = store.get_request_log(rows[0].id).unwrap().unwrap();
        assert_eq!(d.client_payload, log.client_payload, "大报文应 gzip 全文无损取回");
        assert!(d.client_payload.len() > 512 * 1024, "确实超过旧截断阈值");
    }

    #[test]
    fn request_log_gzipped_entry_matches_plain_entry() {
        let store = SqliteStore::open_in_memory().unwrap();
        let big_text = "中文长正文 abc 😀 ".repeat(40_000);
        let mut log = mk_log("a", "opus", true);
        log.client_payload = format!(r#"{{"messages":[{{"role":"user","content":"{big_text}"}}]}}"#);
        log.blobs = vec![mk_blob("hashP")];
        store.insert_request_log(&log, 2000).unwrap();

        let payloads = GzippedLogPayloads {
            client: gzip_log_payload(log.client_payload.clone()),
            upstream: gzip_log_payload(log.kiro_payload.clone()),
            response: gzip_log_payload(log.response_payload.clone()),
        };
        let mut meta = log.clone();
        meta.client_payload = String::new();
        meta.kiro_payload = String::new();
        meta.response_payload = String::new();
        store.insert_request_log_gzipped(&meta, &payloads, 2000).unwrap();

        let rows = store.list_request_logs(&RequestLogFilter::default(), 50).unwrap();
        assert_eq!(rows.len(), 2);
        let gz = store.get_request_log(rows[0].id).unwrap().unwrap();
        let plain = store.get_request_log(rows[1].id).unwrap().unwrap();
        assert_eq!(gz.client_payload, plain.client_payload);
        assert_eq!(gz.kiro_payload, plain.kiro_payload);
        assert_eq!(gz.response_payload, plain.response_payload);
        assert_eq!(gz.client_payload, log.client_payload);
        assert_eq!(gz.blobs.len(), 1);
        assert_eq!(gz.blobs[0].hash, "hashP");
        assert_eq!(gz.row.model, "opus");
        assert_eq!(gz.row.reported_tokens, plain.row.reported_tokens);
        assert_eq!(gz.row.metering_credit, plain.row.metering_credit);
    }

    #[test]
    fn ungzip_handles_legacy_plaintext_and_gzip() {
        // 旧明文(无 gzip magic)原样返回;gzip 字节正确解压。
        assert_eq!(ungzip_text(b"{\"plain\":true}".to_vec()), "{\"plain\":true}");
        let gz = gzip_text("hello gzip");
        assert!(gz.len() >= 2 && gz[0] == 0x1f && gz[1] == 0x8b, "应是 gzip 字节");
        assert_eq!(ungzip_text(gz), "hello gzip");
    }

    /// 分块拼回的全文 + 最大块长。
    fn chunked(p: StoredLogPayload, chunk: usize) -> (String, usize) {
        let (mut out, mut max) = (Vec::new(), 0);
        for c in p.into_chunks(chunk) {
            let c = c.unwrap();
            max = max.max(c.len());
            out.extend_from_slice(&c);
        }
        (String::from_utf8(out).unwrap(), max)
    }

    fn chunked_text(p: StoredLogPayload, chunk: usize) -> String {
        chunked(p, chunk).0
    }

    #[test]
    fn request_log_meta_matches_full_detail_without_bodies() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut log = mk_log("a", "opus", true);
        log.client_payload = format!(r#"{{"messages":"{}"}}"#, "中文 😀 abc ".repeat(30_000));
        log.response_payload = String::new();
        log.blobs = vec![mk_blob("hashM")];
        store.insert_request_log(&log, 2000).unwrap();
        let id = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap()[0].id;

        let full = store.get_request_log(id).unwrap().unwrap();
        let meta = store.get_request_log_meta(id).unwrap().unwrap();
        assert_eq!(serde_json::to_value(&meta.row).unwrap(), serde_json::to_value(&full.row).unwrap());
        assert_eq!(meta.payloads.client.bytes, full.client_payload.len() as i64);
        assert_eq!(meta.payloads.kiro.bytes, full.kiro_payload.len() as i64);
        assert_eq!(meta.payloads.response.bytes, 0, "空回复的体积为 0");
        assert!(meta.payloads.client.stored_bytes > 0);
        assert!(meta.payloads.client.stored_bytes < meta.payloads.client.bytes, "存储的是压缩字节");
        assert_eq!(
            meta.blobs,
            vec![LogBlobMeta { hash: "hashM".into(), media_type: "image/png".into(), bytes: 10 }]
        );
        let json = serde_json::to_string(&meta).unwrap();
        assert!(!json.contains("data-of-hashM"), "轻量详情不含媒体正文");
        assert!(!json.contains("中文"), "轻量详情不含报文正文");
        assert!(store.get_request_log_meta(999_999).unwrap().is_none());
    }

    #[test]
    fn request_log_payload_by_kind_matches_full_detail() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut log = mk_log("a", "opus", true);
        log.client_payload = "中文长正文 abc 😀 ".repeat(20_000);
        store.insert_request_log(&log, 2000).unwrap();
        let id = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap()[0].id;
        let full = store.get_request_log(id).unwrap().unwrap();
        for (kind, want) in [
            (LogPayloadKind::Client, &full.client_payload),
            (LogPayloadKind::Upstream, &full.kiro_payload),
            (LogPayloadKind::Response, &full.response_payload),
        ] {
            let p = store.get_request_log_payload(id, kind).unwrap().unwrap();
            assert!(matches!(p, StoredLogPayload::Gzip(_)));
            assert_eq!(&p.into_text(), want);
            for chunk in [7, 4096, 64 * 1024, 16 << 20] {
                let p = store.get_request_log_payload(id, kind).unwrap().unwrap();
                let (text, max) = chunked(p, chunk);
                assert_eq!(&text, want, "chunk={chunk}");
                assert!(max <= chunk, "每块不超过 chunk={chunk}");
            }
        }
        assert!(store.get_request_log_payload(999_999, LogPayloadKind::Client).unwrap().is_none());

        // 一块即一次有界解压:取第一块只产出 chunk 字节。
        let p = store.get_request_log_payload(id, LogPayloadKind::Client).unwrap().unwrap();
        let first = p.into_chunks(1024).next().unwrap().unwrap();
        assert_eq!(first.as_slice(), &full.client_payload.as_bytes()[..1024]);
        // 空报文不产出任何块。
        let mut empty = mk_log("a", "opus", true);
        empty.response_payload = String::new();
        store.insert_request_log(&empty, 2000).unwrap();
        let id2 = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap()[0].id;
        let p = store.get_request_log_payload(id2, LogPayloadKind::Response).unwrap().unwrap();
        assert_eq!(p.into_chunks(1024).count(), 0);
    }

    #[test]
    fn request_log_payload_legacy_plain_and_corrupt_rows() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.insert_request_log(&mk_log("a", "opus", true), 2000).unwrap();
        let id = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap()[0].id;
        store
            .conn
            .lock()
            .execute(
                "UPDATE request_logs SET client_payload = '旧明文行 abc', \
                 kiro_payload = x'1f8b0800deadbeef00000000000000000000ffff', \
                 response_payload = x'1f8b0800deadbeef00000000000000000000000000' WHERE id = ?1",
                [id],
            )
            .unwrap();
        let full = store.get_request_log(id).unwrap().unwrap();
        let meta = store.get_request_log_meta(id).unwrap().unwrap();
        assert_eq!(full.client_payload, "旧明文行 abc");
        assert_eq!(meta.payloads.client.bytes, full.client_payload.len() as i64, "明文行按 UTF-8 字节计");
        assert_eq!(meta.payloads.client.stored_bytes, meta.payloads.client.bytes);
        // ISIZE==0 但压缩字节 > 20 的损坏 gzip:不得伪装成 0 字节空报文,退回非零存储体积。
        assert_eq!(meta.payloads.response.stored_bytes, 21);
        assert_eq!(meta.payloads.response.bytes, 21, "损坏 gzip(ISIZE==0, len>20)不得报 0");

        let p = store.get_request_log_payload(id, LogPayloadKind::Client).unwrap().unwrap();
        assert!(matches!(p, StoredLogPayload::Plain(_)));
        assert_eq!(chunked_text(p, 4), full.client_payload);
        // 损坏的 gzip:旧全文还原(`into_text`)保留 lossy 兼容兜底,新分块接口(`into_chunks`)显式报 Err。
        let p = store.get_request_log_payload(id, LogPayloadKind::Upstream).unwrap().unwrap();
        assert_eq!(p.into_text(), full.kiro_payload);
        let p = store.get_request_log_payload(id, LogPayloadKind::Upstream).unwrap().unwrap();
        assert!(p.into_chunks(4).next().unwrap().is_err(), "损坏 gzip 首块应显式返回 Err");
        let p = store.get_request_log_payload(id, LogPayloadKind::Response).unwrap().unwrap();
        assert!(p.into_chunks(64).next().unwrap().is_err(), "ISIZE==0 的损坏 gzip 首块应显式返回 Err");
    }

    #[test]
    fn request_log_blob_only_served_for_owning_log() {
        let store = SqliteStore::open_in_memory().unwrap();
        let mut l1 = mk_log("a", "opus", true);
        l1.blobs = vec![mk_blob("hashX"), mk_blob("hashY")];
        store.insert_request_log(&l1, 2000).unwrap();
        let mut l2 = mk_log("b", "opus", true);
        l2.blobs = vec![mk_blob("hashX")];
        store.insert_request_log(&l2, 2000).unwrap();
        let rows = store.list_request_logs(&RequestLogFilter::default(), 10).unwrap();
        let (id_l2, id_l1) = (rows[0].id, rows[1].id);

        let y = store.get_request_log_blob(id_l1, "hashY").unwrap().expect("l1 引用了 hashY");
        assert_eq!((y.data.as_str(), y.media_type.as_str(), y.bytes), ("data-of-hashY", "image/png", 10));
        assert!(store.get_request_log_blob(id_l2, "hashX").unwrap().is_some());
        assert!(store.get_request_log_blob(id_l2, "hashY").unwrap().is_none(), "别的日志的 blob 不给");
        assert!(store.get_request_log_blob(999_999, "hashX").unwrap().is_none());
        assert!(store.get_request_log_blob(id_l1, "nope").unwrap().is_none());
    }

    #[test]
    fn request_log_pagination_offset_and_count() {
        let store = SqliteStore::open_in_memory().unwrap();
        for i in 0..5 {
            store
                .insert_request_log(&mk_log(&format!("acc{i}"), "m", true), 2000)
                .unwrap();
        }
        // 总数不受 limit/offset 影响。
        assert_eq!(store.count_request_logs(&RequestLogFilter::default()).unwrap(), 5);
        // 第一页(limit 2, offset 0):最新两条 acc4/acc3(id 降序)。
        let p1 = store
            .list_request_logs(&RequestLogFilter { limit: 2, offset: 0, ..Default::default() }, 50)
            .unwrap();
        assert_eq!(p1.iter().map(|r| r.account_id.as_str()).collect::<Vec<_>>(), vec!["acc4", "acc3"]);
        // 第二页(offset 2):acc2/acc1。
        let p2 = store
            .list_request_logs(&RequestLogFilter { limit: 2, offset: 2, ..Default::default() }, 50)
            .unwrap();
        assert_eq!(p2.iter().map(|r| r.account_id.as_str()).collect::<Vec<_>>(), vec!["acc2", "acc1"]);
        // 末页越界(offset 4, limit 2):仅 acc0 一条。
        let p3 = store
            .list_request_logs(&RequestLogFilter { limit: 2, offset: 4, ..Default::default() }, 50)
            .unwrap();
        assert_eq!(p3.len(), 1);
        assert_eq!(p3[0].account_id, "acc0");
    }

    #[test]
    fn request_log_ring_trim_keeps_latest_cap() {
        let store = SqliteStore::open_in_memory().unwrap();
        for i in 0..5 {
            store
                .insert_request_log(&mk_log(&format!("acc{i}"), "m", true), 3)
                .unwrap();
        }
        let rows = store
            .list_request_logs(&RequestLogFilter::default(), 100)
            .unwrap();
        // 只保留最新 3 条(acc2/acc3/acc4),id 降序。
        assert_eq!(rows.len(), 3);
        let accounts: Vec<_> = rows.iter().map(|r| r.account_id.as_str()).collect();
        assert_eq!(accounts, vec!["acc4", "acc3", "acc2"]);
    }

    #[test]
    fn request_log_filters_by_account_model_success() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.insert_request_log(&mk_log("a", "opus", true), 2000).unwrap();
        store.insert_request_log(&mk_log("a", "sonnet", false), 2000).unwrap();
        store.insert_request_log(&mk_log("b", "opus", true), 2000).unwrap();

        let by_account = store
            .list_request_logs(
                &RequestLogFilter { account_id: Some("a".into()), ..Default::default() },
                100,
            )
            .unwrap();
        assert_eq!(by_account.len(), 2);

        let by_model = store
            .list_request_logs(
                &RequestLogFilter { model: Some("opus".into()), ..Default::default() },
                100,
            )
            .unwrap();
        assert_eq!(by_model.len(), 2);

        let failures = store
            .list_request_logs(
                &RequestLogFilter { success: Some(false), ..Default::default() },
                100,
            )
            .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].model, "sonnet");
        assert_eq!(failures[0].error_kind.as_deref(), Some("rate_limited"));

        // limit 生效。
        let limited = store
            .list_request_logs(&RequestLogFilter { limit: 1, ..Default::default() }, 100)
            .unwrap();
        assert_eq!(limited.len(), 1);
    }

    #[test]
    fn list_request_logs_query_plan_avoids_full_table_overflow_sort() {
        let store = SqliteStore::open_in_memory().unwrap();
        let explain = |f: &RequestLogFilter| -> Vec<String> {
            let (sql, params) = SqliteStore::list_request_logs_sql(f, 50);
            let conn = store.stats_conn.lock();
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map(rusqlite::params_from_iter(params), |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };

        // 1) 默认 7 天分页：内层仅用覆盖索引 idx_reqlog_created 挑 id，外层按 INTEGER PRIMARY KEY 回表，
        //    绝不在排序阶段读取位于 payload 后的 end_user/lane/service_tier 溢出页。
        let default_plan = explain(&RequestLogFilter {
            since_unix: Some(1_700_000_000),
            limit: 50,
            ..Default::default()
        });
        assert!(
            default_plan.iter().any(|d| d.contains("COVERING INDEX idx_reqlog_created")),
            "默认查询内层必须命中覆盖索引: {default_plan:?}"
        );
        assert!(
            default_plan.iter().any(|d| d.contains("INTEGER PRIMARY KEY (rowid=?)")),
            "默认查询外层必须按主键回表: {default_plan:?}"
        );

        // 2) 按账号筛选：内层命中覆盖索引 idx_reqlog_account，外层主键回表。
        let acct_plan = explain(&RequestLogFilter {
            since_unix: Some(1_700_000_000),
            account_id: Some("codex-1".into()),
            limit: 50,
            ..Default::default()
        });
        assert!(
            acct_plan.iter().any(|d| d.contains("COVERING INDEX idx_reqlog_account")),
            "按账号查询内层必须命中覆盖索引: {acct_plan:?}"
        );
        assert!(
            acct_plan.iter().any(|d| d.contains("INTEGER PRIMARY KEY (rowid=?)")),
            "按账号查询外层必须按主键回表: {acct_plan:?}"
        );

        // 3) 按 model/success 筛选（前置列）：仍走延迟关联主键回表。
        let model_plan = explain(&RequestLogFilter {
            since_unix: Some(1_700_000_000),
            model: Some("gpt-6.3-astra".into()),
            success: Some(true),
            limit: 50,
            ..Default::default()
        });
        assert!(
            model_plan.iter().any(|d| d.contains("INTEGER PRIMARY KEY (rowid=?)")),
            "model/success 筛选必须走延迟关联: {model_plan:?}"
        );

        // 4) 仅按 lane 筛选（无 account_id）：走主键倒序扫描，禁止 TEMP B-TREE（凑满 limit 即停扫）。
        let lane_plan = explain(&RequestLogFilter {
            since_unix: Some(1_700_000_000),
            lane: Some("codex".into()),
            limit: 50,
            ..Default::default()
        });
        assert!(
            lane_plan.iter().all(|d| !d.contains("TEMP B-TREE")),
            "仅按 lane 筛选不得触发 TEMP B-TREE 全表排完再截断: {lane_plan:?}"
        );
    }

    #[test]
    fn list_request_logs_deferred_join_and_lane_scan_preserve_exact_filtering_and_paging() {
        let store = SqliteStore::open_in_memory().unwrap();
        let specs = [
            ("acc-a", "gpt-6.3-astra", "codex", "u1", "priority", true),
            ("acc-b", "gemini-4-neon", "agy", "u2", "", true),
            ("acc-a", "gpt-6.3-astra", "codex", "u1", "flex", false),
            ("acc-c", "gpt-6.3-astra", "codex", "u3", "default", true),
            ("acc-b", "gemini-4-carbon", "google-plan", "u2", "", true),
            ("acc-a", "gpt-6.3-astra", "codex", "u1", "priority", true),
        ];
        for (idx, (acc, model, lane, end_user, tier, ok)) in specs.iter().enumerate() {
            let mut log = mk_log(acc, model, *ok);
            log.lane = (*lane).into();
            log.end_user = (*end_user).into();
            // 放入一定体积的 payload，模拟大 BLOB 之后的尾部列读取。
            log.client_payload = format!(r#"{{"idx":{idx},"pad":"{}"}}"#, "X".repeat(32_768));
            let diag = if tier.is_empty() {
                None
            } else {
                Some(gw_core::provider::NativeDiagnostics {
                    service_tier: Some((*tier).into()),
                    ..Default::default()
                })
            };
            store.insert_request_log_with_diag(&log, diag.as_ref(), 2000).unwrap();
        }

        // 默认分页：验证 id 严格降序且尾部列（end_user/lane/service_tier）完整无误。
        let p1 = store
            .list_request_logs(&RequestLogFilter { limit: 2, offset: 0, ..Default::default() }, 50)
            .unwrap();
        assert_eq!(p1.len(), 2);
        assert!(p1[0].id > p1[1].id);
        assert_eq!((p1[0].lane.as_str(), p1[0].end_user.as_str(), p1[0].service_tier.as_str()), ("codex", "u1", "priority"));
        assert_eq!((p1[1].lane.as_str(), p1[1].end_user.as_str(), p1[1].service_tier.as_str()), ("google-plan", "u2", ""));

        // 仅按 lane 筛选（走 +created_at 主键倒序扫描）+ 分页偏移：与 count 完全一致。
        let lane_filter = RequestLogFilter {
            lane: Some("codex".into()),
            limit: 2,
            offset: 1,
            ..Default::default()
        };
        assert_eq!(store.count_request_logs(&lane_filter).unwrap(), 4);
        let lane_rows = store.list_request_logs(&lane_filter, 50).unwrap();
        assert_eq!(lane_rows.len(), 2);
        assert!(lane_rows[0].id > lane_rows[1].id);
        assert_eq!(lane_rows[0].account_id, "acc-c");
        assert_eq!(lane_rows[1].account_id, "acc-a");
        assert!(!lane_rows[1].success);

        // account_id + lane 组合筛选。
        let combo_filter = RequestLogFilter {
            account_id: Some("acc-a".into()),
            lane: Some("codex".into()),
            success: Some(true),
            limit: 10,
            ..Default::default()
        };
        assert_eq!(store.count_request_logs(&combo_filter).unwrap(), 2);
        let combo_rows = store.list_request_logs(&combo_filter, 50).unwrap();
        assert_eq!(combo_rows.len(), 2);
        assert!(combo_rows[0].id > combo_rows[1].id);

        // 越界分页与空时间窗口返回空集。
        assert!(store
            .list_request_logs(&RequestLogFilter { limit: 10, offset: 99, ..Default::default() }, 50)
            .unwrap()
            .is_empty());
        assert!(store
            .list_request_logs(
                &RequestLogFilter {
                    since_unix: Some(i64::MAX - 1),
                    lane: Some("codex".into()),
                    limit: 10,
                    ..Default::default()
                },
                50,
            )
            .unwrap()
            .is_empty());
    }

    // ───────── 分组归属与鉴权 ─────────

    /// 存量库热升级:旧 schema(无 account_groups 表)+ 已有账号 → 建表流程补表并回填,
    /// 且 groups 元数据原样保留。生产库是老库,这条挂了就等于上线即炸。
    #[test]
    fn schema_upgrade_creates_membership_table_on_legacy_db() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE groups (name TEXT PRIMARY KEY, color TEXT NOT NULL DEFAULT '', \
             note TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL DEFAULT 0);
             INSERT INTO groups (name, color, note) VALUES ('G0', '#111', '主组');
             CREATE TABLE accounts (account_id TEXT PRIMARY KEY, group_name TEXT NOT NULL DEFAULT '', \
             provider TEXT NOT NULL DEFAULT 'kiro', max_concurrency INTEGER NOT NULL DEFAULT 2, \
             disabled INTEGER NOT NULL DEFAULT 0, extra TEXT NOT NULL DEFAULT '{}', \
             created_at INTEGER NOT NULL DEFAULT 0);
             INSERT INTO accounts (account_id, group_name, extra) \
             VALUES ('power', 'G0', '{\"priority\":0}'), ('promax', 'G0', '{\"priority\":100}');",
        )
        .unwrap();
        SqliteStore::setup_schema(&mut conn).unwrap();
        let color: String = conn
            .query_row("SELECT color FROM groups WHERE name='G0'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(color, "#111", "升级不得动既有组元数据");
        let mut stmt = conn
            .prepare("SELECT account_id, priority FROM account_groups WHERE group_name='G0' ORDER BY 1")
            .unwrap();

        let rows: Vec<(String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            rows,
            vec![("power".to_string(), 0), ("promax".to_string(), 100)],
            "回填后组内排序必须与升级前的 extra.priority 一致"
        );
    }

    /// 存量库热升级:旧 request_logs / usage_records 没有 end_user 列 → 补列、旧行回填空串,
    /// 新写入带上终端用户。生产库是老库,这条挂了就等于上线即炸。
    #[tokio::test]
    async fn schema_upgrade_adds_end_user_columns_on_legacy_db() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE usage_records (id INTEGER PRIMARY KEY, client_key_id TEXT NOT NULL DEFAULT '', \
             account_id TEXT NOT NULL DEFAULT '', model TEXT NOT NULL DEFAULT '', \
             input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0, \
             cache_read_tokens INTEGER NOT NULL DEFAULT 0, cache_creation_tokens INTEGER NOT NULL DEFAULT 0, \
             success INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL DEFAULT 0);
             INSERT INTO usage_records (client_key_id, account_id) VALUES ('sk-old', 'a');
             CREATE TABLE request_logs (id INTEGER PRIMARY KEY AUTOINCREMENT, created_at INTEGER NOT NULL DEFAULT 0, \
             client_key_id TEXT NOT NULL DEFAULT '', account_id TEXT NOT NULL DEFAULT '', \
             model TEXT NOT NULL DEFAULT '', stream INTEGER NOT NULL DEFAULT 0, success INTEGER NOT NULL DEFAULT 1, \
             status_code INTEGER, error_kind TEXT, duration_ms INTEGER, ttfb_ms INTEGER, \
             input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0, \
             cache_read_tokens INTEGER NOT NULL DEFAULT 0, cache_creation_tokens INTEGER NOT NULL DEFAULT 0, \
             reported_tokens INTEGER NOT NULL DEFAULT 0, client_payload TEXT NOT NULL DEFAULT '', \
             kiro_payload TEXT NOT NULL DEFAULT '');
             INSERT INTO request_logs (client_key_id) VALUES ('sk-old');",
        )
        .unwrap();
        SqliteStore::setup_schema(&mut conn).unwrap();
        SqliteStore::setup_schema(&mut conn).unwrap();
        for table in ["usage_records", "request_logs"] {
            let v: String = conn
                .query_row(&format!("SELECT end_user FROM {table} WHERE client_key_id='sk-old'"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(v, "", "{table}:旧行回填空串");
        }

        // 新库:用量与请求日志都带终端用户落库。
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .record(UsageRecord {
                client_key_id: "sk-shared".into(),
                end_user: "yapi:u123".into(),
                lane: String::new(),
                account_id: "a".into(),
                model: "m".into(),
                service_tier: String::new(),
                input_tokens: 1,
                output_tokens: 1,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
                success: true,
            })
            .await
            .unwrap();
        let v: String = store
            .conn
            .lock()
            .query_row("SELECT end_user FROM usage_records WHERE client_key_id='sk-shared'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, "yapi:u123");

        // 校验旧表热升级也补齐了 Codex 诊断 5 列（reasoning_output_tokens 允许 NULL 区分缺失与 0）
        let (reasoning, sb, engaged, reasons, tier): (Option<i64>, Option<i64>, i64, String, String) = conn
            .query_row(
                "SELECT reasoning_output_tokens, safety_buffering, sb_engaged, sb_reasons, service_tier \
                 FROM request_logs WHERE client_key_id='sk-old'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!((reasoning, sb, engaged, reasons.as_str(), tier.as_str()), (None, None, 0, "", ""));

        // 新库写入与回填诊断往返（区分 None / Some(0) / Some(420)）
        let diag_none = gw_core::provider::NativeDiagnostics {
            reasoning_output_tokens: None,
            safety_buffering: None,
            ..Default::default()
        };
        let log_none_id = store
            .insert_request_log_with_diag(&mk_log("codex-0", "gpt-6.3-astra", true), Some(&diag_none), 100)
            .unwrap();
        assert_eq!(store.get_request_log_diag(log_none_id).unwrap().unwrap().reasoning_output_tokens, None);

        let diag_zero = gw_core::provider::NativeDiagnostics {
            reasoning_output_tokens: Some(0),
            ..Default::default()
        };
        let log_zero_id = store
            .insert_request_log_with_diag(&mk_log("codex-z", "gpt-6.3-astra", true), Some(&diag_zero), 100)
            .unwrap();
        assert_eq!(store.get_request_log_diag(log_zero_id).unwrap().unwrap().reasoning_output_tokens, Some(0));

        let diag = gw_core::provider::NativeDiagnostics {
            reasoning_output_tokens: Some(420),
            safety_buffering: Some(false),
            sb_engaged: 2,
            sb_reasons: Some("user_risk".into()),
            service_tier: Some("priority".into()),
            tps: Some(48.5),
            incomplete_reason: Some("max_output_tokens".into()),
            ..Default::default()
        };
        let log_id = store
            .insert_request_log_with_diag(&mk_log("codex-1", "gpt-6.3-astra", true), Some(&diag), 100)
            .unwrap();
        let read_back = store.get_request_log_diag(log_id).unwrap().unwrap();
        assert_eq!(read_back.reasoning_output_tokens, Some(420));
        assert_eq!(read_back.safety_buffering, Some(false));
        assert_eq!(read_back.sb_engaged, 2);
        assert_eq!(read_back.sb_reasons.as_deref(), Some("user_risk"));
        assert_eq!(read_back.service_tier.as_deref(), Some("priority"));
        assert_eq!(read_back.tps, Some(48.5));
        assert_eq!(read_back.incomplete_reason.as_deref(), Some("max_output_tokens"));

        // None 路径应保持 tps / incomplete_details 为 NULL -> None
        let read_none = store.get_request_log_diag(log_none_id).unwrap().unwrap();
        assert_eq!(read_none.tps, None);
        assert_eq!(read_none.incomplete_reason, None);

        // 回归(R4 P2 #13): update_request_log_diag_by_id 按精确 log_id 回填，
        // 并发同号同模型两条日志互不覆盖。
        let first_id = store
            .insert_request_log_with_diag(&mk_log("codex-2", "gpt-6.3-astra", true), None, 100)
            .unwrap();
        let second_id = store
            .insert_request_log_with_diag(&mk_log("codex-2", "gpt-6.3-astra", true), None, 100)
            .unwrap();
        assert_ne!(first_id, second_id);
        assert!(store.update_request_log_diag_by_id(first_id, &diag).unwrap());
        let first_diag = store.get_request_log_diag(first_id).unwrap().unwrap();
        let second_diag = store.get_request_log_diag(second_id).unwrap().unwrap();
        assert_eq!(first_diag.reasoning_output_tokens, Some(420));
        assert_eq!(first_diag.tps, Some(48.5));
        assert_eq!(second_diag.reasoning_output_tokens, None);
        assert_eq!(second_diag.tps, None);
        assert!(!store.update_request_log_diag_by_id(999_999, &diag).unwrap());
    }

    #[test]
    fn normalize_codex_proxy_key_handles_schemes_auth_ports_and_ipv6() {
        assert_eq!(
            normalize_codex_proxy_key("http://u1:p1@Proxy.Example.com:8080/path"),
            Some("proxy.example.com:8080".to_owned())
        );
        assert_eq!(
            normalize_codex_proxy_key("https://1.2.3.4"),
            Some("1.2.3.4:443".to_owned())
        );
        assert_eq!(
            normalize_codex_proxy_key("http://1.2.3.4/"),
            Some("1.2.3.4:80".to_owned())
        );
        assert_eq!(
            normalize_codex_proxy_key("http://[2001:DB8::1]:3128"),
            Some("[2001:db8::1]:3128".to_owned())
        );
        assert_eq!(
            normalize_codex_proxy_key("http://[2001:0db8:0000:0000:0000:0000:0000:0001]:3128"),
            Some("[2001:db8::1]:3128".to_owned()),
            "展开与压缩 IPv6 必须归一化为相同键"
        );
        assert_eq!(
            normalize_codex_proxy_key("https://[2001:DB8::1]"),
            Some("[2001:db8::1]:443".to_owned())
        );
        assert_eq!(normalize_codex_proxy_key(""), None);
        assert_eq!(normalize_codex_proxy_key("ftp://1.2.3.4:21"), None);
    }

    #[test]
    fn codex_proxy_uniqueness_atomic_restore_and_rebalance_swap() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_group("codex", "", "").unwrap();

        let e1 = r#"{"proxy":"http://u1:p1@10.0.0.1:8080","refresh_token":"  rt-a  "}"#;
        let e2_same_proxy = r#"{"proxy":"http://u2:p2@10.0.0.1:8080/","refresh_token":"rt-b"}"#;
        let e2_dup_rt = r#"{"proxy":"http://10.0.0.2:8080","refresh_token":"rt-a"}"#;

        assert_eq!(
            store.create_account_atomic("cx-1", "codex", "codex", 1, false, e1).unwrap(),
            CreateAccountOutcome::Created
        );
        // 写入时应自动 trim 掉 refresh_token 空白
        let stored_e1: serde_json::Value =
            serde_json::from_str(&store.get_account("cx-1").unwrap().unwrap().extra).unwrap();
        assert_eq!(stored_e1["refresh_token"].as_str(), Some("rt-a"));

        assert_eq!(
            store.create_account_atomic("cx-2", "codex", "codex", 1, false, e2_same_proxy).unwrap(),
            CreateAccountOutcome::CodexProxyConflict {
                owner: "cx-1".into(),
                proxy_key: "10.0.0.1:8080".into(),
            }
        );
        assert_eq!(
            store.create_account_atomic("cx-2", "codex", "codex", 1, false, e2_dup_rt).unwrap(),
            CreateAccountOutcome::DuplicateRefreshToken { owner: "cx-1".into() }
        );
        // 停用态允许先落库同代理，再通过原子 PATCH（改代理 + restore）一步恢复。
        assert_eq!(
            store.create_account_atomic("cx-2", "codex", "codex", 1, true, e2_same_proxy).unwrap(),
            CreateAccountOutcome::Created
        );
        // 直接 restore 不改代理必须被拦
        assert!(store.restore_account("cx-2").is_err());
        // extra_merge=true 传入非字符串 extra.proxy（如数字或 null）+ restore 必须在事务内拒绝
        let bad_proxy_patch = AccountPatch {
            extra: Some(r#"{"proxy":123}"#.into()),
            ..Default::default()
        };
        assert!(matches!(
            store
                .update_and_restore_account_from_admin(
                    "cx-2",
                    &bad_proxy_patch,
                    Some(AccountExtraEdit::Merge),
                    true
                )
                .unwrap(),
            UpdateAccountOutcome::InvalidCodexProxy { .. }
        ));
        assert!(store.get_account("cx-2").unwrap().unwrap().disabled);

        // 原子 PATCH 同步改代理并 restore 必须一步成功
        let patch = AccountPatch {
            extra: Some(r#"{"proxy":"http://10.0.0.2:8080"}"#.into()),
            ..Default::default()
        };
        assert_eq!(
            store
                .update_and_restore_account_from_admin("cx-2", &patch, Some(AccountExtraEdit::Merge), true)
                .unwrap(),
            UpdateAccountOutcome::Ok
        );
        assert!(!store.get_account("cx-2").unwrap().unwrap().disabled);

        // 模拟并发 OAuth 刷新已把 cx-1 的 refresh_token 滚动为 rt-a-rotated，再执行代理重均衡：
        // apply_egress_rebalance_atomic 仅合并 proxy 键，绝不覆盖并发刷新后的 refresh_token！
        store
            .merge_account_extra("cx-1", r#"{"refresh_token":"rt-a-rotated"}"#)
            .unwrap();
        store
            .apply_egress_rebalance_atomic(&[
                ("cx-1".into(), "http://10.0.0.2:8080".into()),
                ("cx-2".into(), "http://u1:p1@10.0.0.1:8080".into()),
            ])
            .unwrap();
        assert_eq!(
            store.find_codex_proxy_conflict("10.0.0.2:8080", None).unwrap().as_deref(),
            Some("cx-1")
        );
        assert_eq!(
            store.find_codex_proxy_conflict("10.0.0.1:8080", None).unwrap().as_deref(),
            Some("cx-2")
        );
        let after_e1: serde_json::Value =
            serde_json::from_str(&store.get_account("cx-1").unwrap().unwrap().extra).unwrap();
        assert_eq!(
            after_e1["refresh_token"].as_str(),
            Some("rt-a-rotated"),
            "仅更新 proxy 的原子重均衡绝不能覆盖并发刷新的 refresh_token"
        );

        // 重均衡若让 cx-1 抢占未改动的 cx-2 代理，必须整批回滚拒绝
        let err = store.apply_egress_rebalance_atomic(&[(
            "cx-1".into(),
            "http://10.0.0.1:8080".into(),
        )]);
        assert!(err.is_err());
        assert_eq!(
            store.find_codex_proxy_conflict("10.0.0.2:8080", None).unwrap().as_deref(),
            Some("cx-1")
        );
    }

    #[test]
    fn migration_quarantines_duplicate_codex_proxies_and_handles_swapped_keys() {
        let mut conn = Connection::open_in_memory().unwrap();
        // 模拟已有唯一索引且存在历史互换旧键 + 两个启用中 Codex 账号（含展开/压缩 IPv6）撞车
        conn.execute_batch(
            r#"
            CREATE TABLE accounts (
                account_id TEXT PRIMARY KEY,
                group_name TEXT NOT NULL DEFAULT '',
                provider TEXT NOT NULL DEFAULT 'kiro',
                max_concurrency INTEGER NOT NULL DEFAULT 2,
                disabled INTEGER NOT NULL DEFAULT 0,
                extra TEXT NOT NULL DEFAULT '{}',
                created_at INTEGER NOT NULL DEFAULT 0,
                codex_proxy_key TEXT
            );
            CREATE UNIQUE INDEX idx_accounts_codex_proxy_key
                ON accounts(codex_proxy_key)
                WHERE provider = 'codex' AND disabled = 0 AND codex_proxy_key IS NOT NULL;
            INSERT INTO accounts (account_id, group_name, provider, max_concurrency, disabled, extra, codex_proxy_key)
            VALUES
                ('cx-1', 'G0', 'codex', 1, 0, '{"proxy":"http://[2001:db8::1]:8080"}', '[2001:db8::2]:8080'),
                ('cx-2', 'G0', 'codex', 1, 0, '{"proxy":"http://[2001:0db8:0000:0000::1]:8080"}', NULL),
                ('cx-3', 'G0', 'codex', 1, 0, '{"proxy":"http://[2001:db8::2]:8080"}', '[2001:db8::1]:8080');
            "#,
        )
        .unwrap();

        // 迁移必须成功：互换旧键不报错，cx-1 占 [2001:db8::1]:8080，cx-2 被持久化隔离（disabled=1），cx-3 占 [2001:db8::2]:8080
        SqliteStore::setup_schema(&mut conn).unwrap();
        let rows: Vec<(String, i64, Option<String>)> = {
            let mut stmt = conn
                .prepare("SELECT account_id, disabled, codex_proxy_key FROM accounts ORDER BY account_id ASC")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(
            rows,
            vec![
                ("cx-1".into(), 0, Some("[2001:db8::1]:8080".into())),
                ("cx-2".into(), 1, None),
                ("cx-3".into(), 0, Some("[2001:db8::2]:8080".into())),
            ]
        );
    }

    #[test]
    fn migration_relaxes_legacy_not_null_reasoning_output_tokens() {
        let dir = std::env::temp_dir().join(format!(
            "gw-store-mig-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("legacy.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            // 模拟 4ffe268 版本建出的带 NOT NULL 约束的 request_logs 表
            conn.execute_batch(
                r#"
                CREATE TABLE request_logs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    created_at INTEGER NOT NULL DEFAULT 0,
                    client_key_id TEXT NOT NULL DEFAULT '',
                    account_id TEXT NOT NULL DEFAULT '',
                    model TEXT NOT NULL DEFAULT '',
                    stream INTEGER NOT NULL DEFAULT 0,
                    success INTEGER NOT NULL DEFAULT 1,
                    status_code INTEGER,
                    error_kind TEXT,
                    duration_ms INTEGER,
                    ttfb_ms INTEGER,
                    input_tokens INTEGER NOT NULL DEFAULT 0,
                    output_tokens INTEGER NOT NULL DEFAULT 0,
                    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                    cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
                    reported_tokens INTEGER NOT NULL DEFAULT 0,
                    real_cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                    metering_credit REAL NOT NULL DEFAULT 0,
                    client_payload TEXT NOT NULL DEFAULT '',
                    kiro_payload TEXT NOT NULL DEFAULT '',
                    response_payload TEXT NOT NULL DEFAULT '',
                    end_user TEXT NOT NULL DEFAULT '',
                    reasoning_output_tokens INTEGER NOT NULL DEFAULT 0,
                    safety_buffering INTEGER,
                    sb_engaged INTEGER NOT NULL DEFAULT 0,
                    sb_reasons TEXT NOT NULL DEFAULT '',
                    service_tier TEXT NOT NULL DEFAULT ''
                );
                INSERT INTO request_logs (id, client_key_id, account_id, model, reasoning_output_tokens)
                VALUES (42, 'sk-legacy', 'codex-1', 'gpt-6.3-astra', 128);
                "#,
            )
            .unwrap();
        }
        let store = SqliteStore::open(&db_path).unwrap();
        // 历史行与 id 必须完整保留
        assert_eq!(
            store.get_request_log_diag(42).unwrap().unwrap().reasoning_output_tokens,
            Some(128)
        );
        // 新写入带 None（SQL NULL）的普通日志与诊断日志必须成功
        let id = store
            .insert_request_log_with_diag(&mk_log("codex-2", "gpt-6.3-astra", true), None, 100)
            .unwrap();
        assert_eq!(
            store.get_request_log_diag(id).unwrap().unwrap().reasoning_output_tokens,
            None
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tab_newline_padded_refresh_tokens_are_normalized_and_enforced_everywhere() {
        let mut conn = Connection::open_in_memory().unwrap();
        // 存量库含 \t / \n 填充的 refresh_token（SQLite 默认 TRIM() 剥不掉），且有两个启用号共享同一真实令牌
        conn.execute_batch(
            r#"
            CREATE TABLE accounts (
                account_id TEXT PRIMARY KEY,
                group_name TEXT NOT NULL DEFAULT '',
                provider TEXT NOT NULL DEFAULT 'kiro',
                max_concurrency INTEGER NOT NULL DEFAULT 2,
                disabled INTEGER NOT NULL DEFAULT 0,
                extra TEXT NOT NULL DEFAULT '{}',
                created_at INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO accounts (account_id, group_name, provider, max_concurrency, disabled, extra)
            VALUES
                ('cx-1', 'G0', 'codex', 1, 0, '{"proxy":"http://10.0.0.1:8080","refresh_token":"\trt-same\n"}'),
                ('cx-2', 'G0', 'codex', 1, 0, '{"proxy":"http://10.0.0.2:8080","refresh_token":"rt-same"}');
            "#,
        )
        .unwrap();
        SqliteStore::setup_schema(&mut conn).unwrap();
        // cx-1 的 refresh_token 已用 Rust str::trim() 归一化；cx-2 被持久化隔离（disabled=1）
        let (e1, d1): (String, i64) = conn
            .query_row("SELECT extra, disabled FROM accounts WHERE account_id='cx-1'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        let d2: i64 = conn
            .query_row("SELECT disabled FROM accounts WHERE account_id='cx-2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(d1, 0);
        assert_eq!(d2, 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&e1).unwrap()["refresh_token"].as_str(),
            Some("rt-same")
        );

        // 并发凭据写入路径（merge_account_extra / update_account_extra / apply_account_extra_changes）同样阻止撞车
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_group("codex", "", "").unwrap();
        store
            .create_account_atomic(
                "cx-a",
                "codex",
                "codex",
                1,
                false,
                r#"{"proxy":"http://10.0.0.1:8080","refresh_token":"rt-1"}"#,
            )
            .unwrap();
        store
            .create_account_atomic(
                "cx-b",
                "codex",
                "codex",
                1,
                false,
                r#"{"proxy":"http://10.0.0.2:8080","refresh_token":"rt-2"}"#,
            )
            .unwrap();
        assert!(store
            .merge_account_extra("cx-b", r#"{"refresh_token":"\trt-1\n"}"#)
            .is_err());
        assert!(store
            .update_account_extra(
                "cx-b",
                r#"{"proxy":"http://10.0.0.2:8080","refresh_token":"\trt-1\n"}"#,
            )
            .is_err());
    }

    #[test]
    fn concurrent_normalization_does_not_discard_rotated_refresh_token_in_apply_extra_changes() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_group("codex", "", "").unwrap();
        // 模拟库内已被 admin 归一化后的 "rt-old"，而内存刷新任务基于旧快照（带填充 "  rt-old\t"）完成了旋转
        store
            .create_account_atomic(
                "cx-1",
                "codex",
                "codex",
                1,
                false,
                r#"{"proxy":"http://10.0.0.1:8080","refresh_token":"rt-old","access_token":"at-old"}"#,
            )
            .unwrap();
        let mut changes = gw_core::account::ExtraChanges::new();
        changes.insert(
            "refresh_token".into(),
            gw_core::account::ExtraChange {
                previous: Some(serde_json::Value::String("  rt-old\t".into())),
                value: Some(serde_json::Value::String("  rt-new  ".into())),
                requires_credentials: false,
                revision: 1,
            },
        );
        changes.insert(
            "access_token".into(),
            gw_core::account::ExtraChange {
                previous: Some(serde_json::Value::String("at-old\n".into())),
                value: Some(serde_json::Value::String("at-new".into())),
                requires_credentials: false,
                revision: 1,
            },
        );
        let persisted = store
            .apply_account_extra_changes("cx-1", &changes)
            .unwrap()
            .expect("账号应存在");
        // 不得因填充差异判为冲突而丢弃新令牌，且返回值与库内值均为归一化后的新令牌
        assert_eq!(
            persisted.get("refresh_token").and_then(|v| v.as_str()),
            Some("rt-new")
        );
        assert_eq!(
            persisted.get("access_token").and_then(|v| v.as_str()),
            Some("at-new")
        );
        let stored: serde_json::Value =
            serde_json::from_str(&store.get_account("cx-1").unwrap().unwrap().extra).unwrap();
        assert_eq!(stored["refresh_token"].as_str(), Some("rt-new"));
    }

    #[tokio::test]
    async fn usage_records_service_tier_hot_migration_and_reqlog_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "caio-service-tier-mig-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("control.db");
        {
            let raw = rusqlite::Connection::open(&db_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE usage_records (id INTEGER PRIMARY KEY AUTOINCREMENT, created_at INTEGER NOT NULL DEFAULT 0, \
                 client_key_id TEXT NOT NULL DEFAULT '', account_id TEXT NOT NULL DEFAULT '', model TEXT NOT NULL DEFAULT '', \
                 input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0, \
                 cache_read_tokens INTEGER NOT NULL DEFAULT 0, cache_creation_tokens INTEGER NOT NULL DEFAULT 0, \
                 real_cache_read_tokens INTEGER NOT NULL DEFAULT 0, metering_credit REAL NOT NULL DEFAULT 0, \
                 success INTEGER NOT NULL DEFAULT 1, end_user TEXT NOT NULL DEFAULT '', lane TEXT NOT NULL DEFAULT '');
                 INSERT INTO usage_records (client_key_id, account_id, model, input_tokens, output_tokens) \
                 VALUES ('sk-old', 'codex-1', 'gpt-6.3-astra', 1000, 100);",
            )
            .unwrap();
        }
        let migrated = SqliteStore::open(&db_path).unwrap();
        let old_tier: String = migrated
            .conn
            .lock()
            .query_row(
                "SELECT service_tier FROM usage_records WHERE client_key_id = 'sk-old'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_tier, "", "旧库热升级回填 service_tier=''");
        drop(migrated);
        let _ = std::fs::remove_dir_all(&dir);

        let store = SqliteStore::open_in_memory().unwrap();
        store
            .record(UsageRecord {
                client_key_id: "k".into(),
                end_user: String::new(),
                lane: "codex".into(),
                account_id: "codex-tier".into(),
                model: "gpt-6.3-astra".into(),
                service_tier: "priority".into(),
                input_tokens: 100,
                output_tokens: 20,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
                success: true,
            })
            .await
            .unwrap();
        let saved: String = store
            .conn
            .lock()
            .query_row(
                "SELECT service_tier FROM usage_records WHERE account_id = 'codex-tier'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(saved, "priority");

        let mut log = mk_log("codex-tier", "gpt-6.3-astra", true);
        log.lane = "codex".into();
        let diag = gw_core::provider::NativeDiagnostics {
            service_tier: Some("priority".into()),
            ..Default::default()
        };
        store
            .insert_request_log_with_diag(&log, Some(&diag), 100)
            .unwrap();
        let listed = store
            .list_request_logs(&RequestLogFilter::default(), 10)
            .unwrap();
        assert_eq!(listed[0].service_tier, "priority");
    }

    /// suspend 生命周期往返:条件写(含退役置 disabled)→ 读回 → 人工恢复
    /// (epoch 递增)→ 旧 epoch / 同 epoch 旧 revision 的写入被拒(竞态不落旧状态)。
    #[test]
    fn suspend_lifecycle_roundtrip_and_restore() {
        let s = SqliteStore::open_in_memory().unwrap();
        s.create_account("a", "G0", "kiro", 2, "{}").unwrap();
        let lc = gw_core::store::SuspendLifecycle {
            suspend_streak: 2,
            reason: Some("temporarily_suspended".into()),
            retry_at: Some(1_800_000_000),
            epoch: 0,
            revision: 1,
        };
        assert!(s.persist_suspend_lifecycle("a", &lc, false).unwrap());
        let m = s.load_suspend_lifecycles().unwrap();
        assert_eq!(m.get("a"), Some(&lc));
        // 同 epoch 的**乱序**写:rev 3 先落,rev 2 后到必须落败(二轮阻断#1)。
        let newer = gw_core::store::SuspendLifecycle { revision: 3, ..lc.clone() };
        assert!(s.persist_suspend_lifecycle("a", &newer, false).unwrap());
        let stale = gw_core::store::SuspendLifecycle { revision: 2, ..lc.clone() };
        assert!(!s.persist_suspend_lifecycle("a", &stale, false).unwrap());
        assert_eq!(
            s.load_suspend_lifecycles().unwrap().get("a").unwrap().revision,
            3,
            "同 epoch 旧 revision 不得覆盖新状态"
        );
        // 退役:覆盖为 retired 且同事务置 disabled=1。
        let retired = gw_core::store::SuspendLifecycle {
            suspend_streak: 3,
            reason: Some("suspended_retired".into()),
            retry_at: None,
            epoch: 0,
            revision: 4,
        };
        assert!(s.persist_suspend_lifecycle("a", &retired, true).unwrap());
        assert!(s.get_account("a").unwrap().unwrap().disabled, "退役必须置 disabled=1");
        // 人工恢复:disabled=0 + 行清零 + epoch 递增、revision 归零。
        assert!(s.restore_account("a").unwrap());
        assert!(!s.get_account("a").unwrap().unwrap().disabled);
        let m = s.load_suspend_lifecycles().unwrap();
        let row = m.get("a").expect("恢复写清零行而不是删行");
        assert_eq!(row.suspend_streak, 0);
        assert_eq!(row.reason, None);
        assert_eq!(row.retry_at, None);
        assert_eq!(row.epoch, 1, "恢复必须递增 epoch");
        assert_eq!(row.revision, 0, "恢复必须归零 revision");
        // 竞态:worker 队列里的旧状态写不回(且不会重新置 disabled)。
        assert!(!s.persist_suspend_lifecycle("a", &retired, true).unwrap());
        assert!(!s.get_account("a").unwrap().unwrap().disabled, "落败的退役写不得反写 disabled");
        assert_eq!(s.load_suspend_lifecycles().unwrap().get("a").unwrap().epoch, 1);
        // 恢复后的新转换(epoch=1, rev=1)正常生效,且读回 epoch 确实前进(三轮阻断:
        // SET 漏 epoch=excluded.epoch 时,这里读回的仍是旧 epoch)。
        let next = gw_core::store::SuspendLifecycle { epoch: 1, revision: 1, ..lc.clone() };
        assert!(s.persist_suspend_lifecycle("a", &next, false).unwrap());
        let row = s.load_suspend_lifecycles().unwrap().remove("a").unwrap();
        assert_eq!((row.epoch, row.revision), (1, 1), "更大 epoch 写后读回必须前进");
        // 旧 epoch 的高 revision 写在 epoch 前进后必败(含 set_disabled)。
        let stale_hi_rev = gw_core::store::SuspendLifecycle { epoch: 0, revision: 99, ..retired.clone() };
        assert!(!s.persist_suspend_lifecycle("a", &stale_hi_rev, true).unwrap());
        assert!(!s.get_account("a").unwrap().unwrap().disabled);
        // 删除后 restore 不得重插生命周期行(三轮中#2)。
        // 删号:生命周期行同事务删除;之后迟到的写不得重插孤儿行。
        assert!(s.delete_account("a").unwrap());
        assert!(s.load_suspend_lifecycles().unwrap().get("a").is_none());
        assert!(!s.persist_suspend_lifecycle("a", &next, false).unwrap(),
            "账号已删,迟到写不得重插孤儿行");
        assert!(!s.restore_account("a").unwrap(), "账号已删,恢复必须 false");
        assert!(s.load_suspend_lifecycles().unwrap().get("a").is_none(),
            "删除后 restore 不得重插生命周期行");
    }


    /// key 未分组 / 分组行不存在时**鉴权不得失败**(写成 JOIN 会让这类 key 直接 401,
    /// 是最容易踩的回归)。
    #[tokio::test]
    async fn authenticate_tolerates_missing_group() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.add_api_key("sk-nogroup", None).unwrap();
        let a = store.authenticate("sk-nogroup").await.unwrap().unwrap();
        assert_eq!(a.group_name, "", "未分组 key 照常通过鉴权");

        // 分组名指向一个并不存在的组行(历史脏数据):同样不得报错。
        store
            .update_api_key(
                "sk-nogroup",
                &ApiKeyPatch { group_name: Some("GHOST".into()), ..Default::default() },
            )
            .unwrap();
        let a = store.authenticate("sk-nogroup").await.unwrap().unwrap();
        assert_eq!(a.group_name, "GHOST", "悬空组名不得让鉴权失败");
    }

    // ───────── 成员边(账号↔分组 N:M) ─────────

    /// 建号即建边。**没有成员边的号对所有客户都不可见** —— 号在 accounts 表里躺着、
    /// 导入日志一切正常,却永远不会被选中,是最难查的一类"配了没生效"。
    #[test]
    fn creating_account_also_creates_owner_membership() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_group("G0", "", "").unwrap();
        store
            .create_account("a", "G0", "kiro", 2, r#"{"priority":0}"#)
            .unwrap();
        store.create_account("b", "G0", "kiro", 2, "{}").unwrap();
        assert_eq!(
            store.list_group_members("G0").unwrap(),
            vec![("a".to_string(), 0), ("b".to_string(), 100)],
            "组内优先级取自 extra.priority,缺省 100(与调度器历史默认一致)"
        );
    }

    /// 同一个号在两个组里可以排到**不同的层** —— 这正是旧模型(priority 挂在账号上)
    /// 做不到、进而逼出影子组和档位区间的那件事。
    #[test]
    fn same_account_ranks_differently_per_group() {
        let store = SqliteStore::open_in_memory().unwrap();
        for g in ["G0", "LOW"] {
            store.create_group(g, "", "").unwrap();
        }
        store
            .create_account("power", "G0", "kiro", 2, r#"{"priority":0}"#)
            .unwrap();
        store
            .create_account("promax", "G0", "kiro", 2, r#"{"priority":100}"#)
            .unwrap();
        // 低价组:小号当主力(0)、主力号当兜底(100)—— 与 G0 完全相反。
        assert_eq!(store.upsert_membership("promax", "LOW", 0).unwrap(), MembershipOutcome::Ok);
        assert_eq!(store.upsert_membership("power", "LOW", 100).unwrap(), MembershipOutcome::Ok);

        let views = store.load_group_memberships("G0").unwrap();
        assert_eq!(views["G0"], HashMap::from([("power".into(), 0), ("promax".into(), 100)]));
        assert_eq!(views["LOW"], HashMap::from([("promax".into(), 0), ("power".into(), 100)]));
        // 反向:两张视图的排序必须真的相反,而不是恰好都一样。
        assert_ne!(views["G0"]["power"], views["LOW"]["power"]);
    }

    /// upsert 是"存在即改优先级";悬空边(账号或组不存在)必须写不进去 ——
    /// 悬空边不报错,只会让该组静默少一个号,比立即失败难查得多。
    #[test]
    fn membership_upsert_updates_and_rejects_dangling() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_group("G0", "", "").unwrap();
        store.create_account("a", "G0", "kiro", 2, "{}").unwrap();

        assert_eq!(store.upsert_membership("a", "G0", 7).unwrap(), MembershipOutcome::Ok);
        assert_eq!(store.list_group_members("G0").unwrap(), vec![("a".to_string(), 7)]);

        assert_eq!(store.upsert_membership("ghost", "G0", 0).unwrap(), MembershipOutcome::MissingAccountOrGroup, "账号不存在不得建边");
        assert_eq!(store.upsert_membership("a", "NOPE", 0).unwrap(), MembershipOutcome::MissingAccountOrGroup, "分组不存在不得建边");
        assert_eq!(store.list_group_members("G0").unwrap().len(), 1, "被拒的写入不得留痕");

        assert!(store.remove_membership("a", "G0").unwrap());
        assert!(!store.remove_membership("a", "G0").unwrap(), "重复删返回 false");
        assert!(store.list_group_members("G0").unwrap().is_empty());
    }

    /// admin 账号列表页用的**配置态全景**:账号与成员边同一快照,组名升序保证展示稳定。
    #[test]
    fn list_accounts_with_memberships_pairs_every_account_with_its_edges() {
        let store = SqliteStore::open_in_memory().unwrap();
        // 建组顺序故意与字典序相反,证明返回顺序来自 ORDER BY 而不是插入顺序。
        for g in ["G0", "ZED", "GLOW", "GECO"] {
            store.create_group(g, "", "").unwrap();
        }
        store.create_account("multi", "G0", "kiro", 2, "{}").unwrap();
        store.create_account("lonely", "G0", "kiro", 2, "{}").unwrap();
        // 建边同样按反字典序写入。
        store.upsert_membership("multi", "ZED", 100).unwrap();
        store.upsert_membership("multi", "GLOW", 0).unwrap();
        store.upsert_membership("multi", "GECO", 100).unwrap();

        let edges_of = |store: &SqliteStore, id: &str| {
            store
                .list_accounts_with_memberships()
                .unwrap()
                .into_iter()
                .find(|(row, _)| row.account_id == id)
                .map(|(_, edges)| edges)
        };

        assert_eq!(
            edges_of(&store, "multi").unwrap(),
            vec![
                ("G0".to_string(), 100), // create_account 自动建的归属边
                ("GECO".to_string(), 100),
                ("GLOW".to_string(), 0),
                ("ZED".to_string(), 100),
            ],
            "同一账号的边按组名升序,且组内优先级逐条对上"
        );

        // 归属边是 create_account 自动建的,所以"没有额外成员边"的号仍有 1 条。
        assert_eq!(edges_of(&store, "lonely").unwrap(), vec![("G0".to_string(), 100)]);

        // 反向断言:删掉一条边后,那个组不得再出现在该账号的列表里。
        assert!(store.remove_membership("multi", "GLOW").unwrap());
        let after = edges_of(&store, "multi").unwrap();
        assert!(
            !after.iter().any(|(g, _)| g == "GLOW"),
            "删边后 GLOW 不得再出现,否则前端会显示一个已经不存在的成员关系"
        );
        assert_eq!(after.len(), 3);

        // 一条边都没有的账号:**行仍在**,边是空 vec —— 前端据此显示红色"无分组"。
        // 这正是 2026-07-29 那种"号在库里、不在任何组、谁也用不到"的形态。
        store.create_account("orphan", "", "kiro", 2, "{}").unwrap();
        assert_eq!(
            edges_of(&store, "orphan"),
            Some(vec![]),
            "未分组账号必须照样出现在列表里,只是边为空;漏掉这行运维就永远看不见这个号"
        );
    }

    /// 改**归属**是从边的另一头破坏"一组一 owner":边一条没动,却把边另一端的 owner
    /// 换了。`upsert_membership` 拦不住这条路径,必须在 `update_account` 里拦。
    #[test]
    fn changing_owner_that_would_split_a_group_is_rejected() {
        let store = SqliteStore::open_in_memory().unwrap();
        // 归属组叫 OWN(而不是复用 G0),这样"共享的成员组"与"归属组"是两个东西,
        // 测的就是纯粹的成员边冲突。冲突组按组名升序取第一个 → LOW < OWN。
        for g in ["OWN", "G1", "LOW"] {
            store.create_group(g, "", "").unwrap();
        }
        store.create_account("a", "OWN", "kiro", 2, "{}").unwrap();
        store.create_account("b", "OWN", "kiro", 2, "{}").unwrap();
        // a 与 b 同属 LOW,且都归属 OWN —— 合法。
        store.upsert_membership("a", "LOW", 0).unwrap();
        store.upsert_membership("b", "LOW", 100).unwrap();

        // 只改 a 的归属、一条边都不动 → 必须被拒,否则 LOW 立刻横跨 OWN/G1 两个 owner。
        let outcome = store
            .update_account(
                "a",
                &AccountPatch { group_name: Some("G1".into()), ..Default::default() },
            )
            .unwrap();
        assert_eq!(
            outcome,
            UpdateAccountOutcome::CrossOwner {
                group: "LOW".into(),
                existing: "OWN".into(),
                incoming: "G1".into(),
            }
        );
        assert_eq!(
            store.get_account("a").unwrap().unwrap().group_name,
            "OWN",
            "被拒的更新绝不能留下痕迹"
        );

        // 反向断言一:把 a 的共享边全部拆掉之后,改归属就该放行。
        assert!(store.remove_membership("a", "LOW").unwrap());
        assert!(store.remove_membership("a", "OWN").unwrap());
        assert_eq!(
            store
                .update_account(
                    "a",
                    &AccountPatch { group_name: Some("G1".into()), ..Default::default() }
                )
                .unwrap(),
            UpdateAccountOutcome::Ok
        );

        // 反向断言二:不碰归属的 patch 不受这条校验影响。
        assert_eq!(
            store
                .update_account("b", &AccountPatch { disabled: Some(true), ..Default::default() })
                .unwrap(),
            UpdateAccountOutcome::Ok
        );
    }

    /// worker 只拿**自己名下**账号的边:跨 owner 的号由对应 worker 各自持有,
    /// 谁也不越界管别人的号(单一持有者约束)。
    #[test]
    fn memberships_are_scoped_to_owner() {
        let store = SqliteStore::open_in_memory().unwrap();
        for g in ["G0", "G1", "LOW", "OTHER"] {
            store.create_group(g, "", "").unwrap();
        }
        store.create_account("mine", "G0", "kiro", 2, "{}").unwrap();
        store.create_account("theirs", "G1", "kiro", 2, "{}").unwrap();
        store.upsert_membership("mine", "LOW", 0).unwrap();
        store.upsert_membership("theirs", "OTHER", 0).unwrap();

        // 每个 worker 只拿自己名下账号的边:别人的组连出现都不该出现。
        let g0 = store.load_group_memberships("G0").unwrap();
        assert_eq!(g0["LOW"], HashMap::from([("mine".into(), 0)]));
        assert!(!g0.contains_key("OTHER"), "不得看到别的 owner 的组");
        let g1 = store.load_group_memberships("G1").unwrap();
        assert_eq!(g1["OTHER"], HashMap::from([("theirs".into(), 0)]));
        assert!(!g1.contains_key("LOW"));
    }

    /// **一个组的成员必须同属一个 owner**。跨 owner 时组内 priority 不再是全局排序:
    /// router 只按会话数选 worker,被选中的 worker 只看得见自己那部分成员,可能直接用
    /// 兜底层而另一 owner 的主力号闲着 —— "小号优先、压满才溢出"当场失效。
    #[test]
    fn group_members_must_share_one_owner() {
        let store = SqliteStore::open_in_memory().unwrap();
        for g in ["G0", "G1", "LOW"] {
            store.create_group(g, "", "").unwrap();
        }
        store.create_account("a", "G0", "kiro", 2, "{}").unwrap();
        store.create_account("b", "G1", "kiro", 2, "{}").unwrap();

        assert_eq!(store.upsert_membership("a", "LOW", 0).unwrap(), MembershipOutcome::Ok);
        assert_eq!(
            store.upsert_membership("b", "LOW", 100).unwrap(),
            MembershipOutcome::CrossOwner { existing: "G0".into(), incoming: "G1".into() },
            "第二个 owner 的号必须被拒"
        );
        assert_eq!(store.list_group_members("LOW").unwrap(), vec![("a".to_string(), 0)],
            "被拒的写入不得留痕");

        // 同 owner 的第二个号照常可加 —— 护栏不是把组锁成单成员。
        store.create_account("a2", "G0", "kiro", 2, "{}").unwrap();
        assert_eq!(store.upsert_membership("a2", "LOW", 100).unwrap(), MembershipOutcome::Ok);

        // 批量同理:筛出的号跨了 owner 就**整批**拒绝,不做部分写入。
        assert_eq!(
            store.bulk_add_members("LOW", None, None, 0).unwrap(),
            Err(MembershipOutcome::CrossOwner { existing: "G0".into(), incoming: "G1".into() })
        );
        assert_eq!(store.list_group_members("LOW").unwrap().len(), 2, "整批拒绝不得半写");
    }

    /// 220 个号手工点不现实,批量按条件加成员必须能用;且筛选维度要真的起作用。
    #[test]
    fn bulk_add_members_filters_by_subscription_and_owner() {
        let store = SqliteStore::open_in_memory().unwrap();
        for g in ["G0", "G1", "LOW"] {
            store.create_group(g, "", "").unwrap();
        }
        store
            .create_account("p1", "G0", "kiro", 2, r#"{"subscription_title":"KIRO POWER"}"#)
            .unwrap();
        store
            .create_account("m1", "G0", "kiro", 2, r#"{"subscription_title":"KIRO PRO MAX"}"#)
            .unwrap();
        store
            .create_account("m2", "G1", "kiro", 2, r#"{"subscription_title":"KIRO PRO MAX"}"#)
            .unwrap();

        // 只要 G0 名下的 PRO MAX:订阅维度和 owner 维度都必须生效。
        let n = store
            .bulk_add_members("LOW", Some("G0"), Some("KIRO PRO MAX"), 0)
            .unwrap();
        assert_eq!(n, Ok(1));
        assert_eq!(store.list_group_members("LOW").unwrap(), vec![("m1".to_string(), 0)]);

        // 不筛订阅 → G0 名下两个号都进来,且已存在的边被改成新优先级。
        store.bulk_add_members("LOW", Some("G0"), None, 55).unwrap().unwrap();
        assert_eq!(
            store.list_group_members("LOW").unwrap(),
            vec![("m1".to_string(), 55), ("p1".to_string(), 55)]
        );
        assert_eq!(
            store.bulk_add_members("NOPE", None, None, 0).unwrap(),
            Err(MembershipOutcome::MissingAccountOrGroup),
            "组不存在应明确报错,而不是静默 0 边"
        );
    }

    /// 老库升级:回填必须让新模型的起点与旧行为**逐条等价**(每个号在原组、
    /// 优先级还是 extra.priority),且**幂等 + 只补不覆盖** —— 否则运维手工调过的
    /// 组内优先级会在下次重启时被账号上的旧值悄悄冲掉。
    #[test]
    fn backfill_reproduces_legacy_layout_and_never_overwrites() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_group("G0", "", "").unwrap();
        {
            // 模拟老库:账号在,但成员边表是空的。
            let conn = store.conn.lock();
            conn.execute("DELETE FROM account_groups", []).unwrap();
            conn.execute(
                "INSERT INTO accounts (account_id, group_name, extra) VALUES \
                 ('power','G0','{\"priority\":0}'), ('promax','G0','{\"priority\":100}'), \
                 ('nopri','G0','{}'), ('orphan','','{}')",
                [],
            )
            .unwrap();
            SqliteStore::backfill_account_groups(&conn).unwrap();
        }
        assert_eq!(
            store.list_group_members("G0").unwrap(),
            vec![("power".to_string(), 0), ("nopri".to_string(), 100), ("promax".to_string(), 100)],
            "回填后每个号在原组、优先级沿用 extra.priority(缺省 100)"
        );
        assert!(
            !store.list_group_members("G0").unwrap().iter().any(|(id, _)| id == "orphan"),
            "未分组的号不该被凭空塞进任何组"
        );

        // 运维手工把 promax 提成主力,再触发一次回填(重启)——不得被冲回 100。
        store.upsert_membership("promax", "G0", 0).unwrap();
        {
            let conn = store.conn.lock();
            SqliteStore::backfill_account_groups(&conn).unwrap();
        }
        assert_eq!(
            store.list_group_members("G0").unwrap().iter().find(|(id, _)| id == "promax"),
            Some(&("promax".to_string(), 0)),
            "回填只补不覆盖:重启不得冲掉手工调整"
        );
    }

    #[test]
    fn egress_atomic_replace_cas_delete_and_outbox() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .create_account(
                "agy-e1",
                "G0",
                "agy",
                2,
                &serde_json::json!({
                    "refresh_token": "1//agy-rt",
                    "proxy": "socks5h://u:p@198.51.100.10:1080",
                    "egress_lease_id": "lease-1",
                    "egress_proxy_id": "p-jp",
                    "egress_geo": {"country_code": "JP", "ip_type": "isp", "stability": "static"},
                    "agy_disabled": true,
                    "google_plan_refresh_token": "1//gp-rt",
                    "google_plan_dpop_key": "dpop-k",
                    "google_plan_proxy": "socks5h://u:p@198.51.100.10:1080",
                    "google_plan_egress_lease_id": "gp-lease-1",
                    "google_plan_egress_proxy_id": "p-jp"
                })
                .to_string(),
            )
            .unwrap();
        let row = store.get_account("agy-e1").unwrap().unwrap();

        // 1. Replace + 掩码代理：必须自动保留服务端 egress_* 与 google_plan_egress_* 租约元数据，不入 outbox
        let replace_patch = AccountPatch {
            group_name: None,
            max_concurrency: None,
            disabled: None,
            extra: Some(
                serde_json::json!({
                    "refresh_token": "***rt",
                    "proxy": "socks5h://u:***@198.51.100.10:1080",
                    "agy_disabled": true,
                    "google_plan_refresh_token": "***gp",
                    "google_plan_dpop_key": "***dpop",
                    "google_plan_proxy": "socks5h://u:***@198.51.100.10:1080"
                })
                .to_string(),
            ),
        };
        let (out, diff) = store
            .update_account_admin_atomic(
                "agy-e1",
                &replace_patch,
                Some(AccountExtraEdit::Replace {
                    allow_credential_drop: false,
                }),
                false,
                &EgressAdminUpdateOptions {
                    unbind_google_plan: false,
                    expected_state: Some(ExpectedAccountEgressState {
                        created_at: row.created_at,
                        primary_lease_id: Some("lease-1".into()),
                        gp_lease_id: Some("gp-lease-1".into()),
                    }),
                    enqueue_outbox: true,
                },
            )
            .unwrap();
        assert_eq!(out, UpdateAccountOutcome::Ok);
        assert_eq!(diff, AdminUpdateLeaseDiff::default());
        assert!(store.list_egress_pending_releases(10).unwrap().is_empty());
        let after_replace: serde_json::Value =
            serde_json::from_str(&store.get_account("agy-e1").unwrap().unwrap().extra).unwrap();
        assert_eq!(after_replace["egress_lease_id"], serde_json::json!("lease-1"));
        assert_eq!(
            after_replace["google_plan_egress_lease_id"],
            serde_json::json!("gp-lease-1")
        );

        // 2. CAS 并发冲突：旧基线不匹配返回 LeaseConflict，不写库也不入 outbox
        let (out_cas, _) = store
            .update_account_admin_atomic(
                "agy-e1",
                &AccountPatch {
                    group_name: None,
                    max_concurrency: None,
                    disabled: None,
                    extra: Some(serde_json::json!({"proxy": null}).to_string()),
                },
                Some(AccountExtraEdit::Merge),
                false,
                &EgressAdminUpdateOptions {
                    unbind_google_plan: false,
                    expected_state: Some(ExpectedAccountEgressState {
                        created_at: row.created_at,
                        primary_lease_id: Some("stale-lease".into()),
                        gp_lease_id: Some("gp-lease-1".into()),
                    }),
                    enqueue_outbox: true,
                },
            )
            .unwrap();
        assert_eq!(out_cas, UpdateAccountOutcome::LeaseConflict);

        // 3. 单事务同时切换主代理 + unbind_google_plan=true：旧主租约与旧 3P 租约一并原子入 outbox
        let (out_swap, diff_swap) = store
            .update_account_admin_atomic(
                "agy-e1",
                &AccountPatch {
                    group_name: None,
                    max_concurrency: None,
                    disabled: None,
                    extra: Some(
                        serde_json::json!({
                            "proxy": "socks5h://u:p@203.0.113.20:1080",
                            "egress_lease_id": "lease-2",
                            "egress_proxy_id": "p-us"
                        })
                        .to_string(),
                    ),
                },
                Some(AccountExtraEdit::Merge),
                false,
                &EgressAdminUpdateOptions {
                    unbind_google_plan: true,
                    expected_state: Some(ExpectedAccountEgressState {
                        created_at: row.created_at,
                        primary_lease_id: Some("lease-1".into()),
                        gp_lease_id: Some("gp-lease-1".into()),
                    }),
                    enqueue_outbox: true,
                },
            )
            .unwrap();
        assert_eq!(out_swap, UpdateAccountOutcome::Ok);
        assert_eq!(diff_swap.released_primary_lease_id.as_deref(), Some("lease-1"));
        assert_eq!(diff_swap.released_gp_lease_id.as_deref(), Some("gp-lease-1"));
        let pending = store.list_egress_pending_releases(10).unwrap();
        assert_eq!(pending.len(), 2);
        store.remove_egress_pending_release("lease-1").unwrap();
        store.remove_egress_pending_release("gp-lease-1").unwrap();

        // 4. 旧版重均衡必须拒绝覆盖已绑定外部租约的账号
        let rebal_err = store
            .apply_egress_rebalance_atomic(&[("agy-e1".into(), "http://10.0.0.9:8080".into())])
            .expect_err("已绑定 gw-egress 永久租约的账号必须被旧版重均衡拒绝");
        assert!(rebal_err.to_string().contains("gw-egress"));

        // 5. sync-existing CAS 元数据回填：代理漂移返回 false
        let mut sync_patch = serde_json::Map::new();
        sync_patch.insert("egress_lease_id".into(), serde_json::json!("lease-sync"));
        assert!(!store
            .merge_account_egress_metadata_cas(
                "agy-e1",
                row.created_at,
                "proxy",
                "socks5h://u:p@198.51.100.10:1080",
                "egress_lease_id",
                Some("lease-2"),
                &sync_patch,
            )
            .unwrap());

        // 6. 原子删号返回精确删除行并将最新租约 lease-2 入 outbox
        let deleted = store.delete_account_returning_row("agy-e1").unwrap().unwrap();
        assert_eq!(deleted.account_id, "agy-e1");
        let after_del = store.list_egress_pending_releases(10).unwrap();
        assert_eq!(after_del.len(), 1);
        assert_eq!(after_del[0].lease_id, "lease-2");
    }

    #[test]
    fn egress_outbox_blocks_cas_reclaim_is_atomic_on_failure_and_avoids_starvation() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_group("AGY", "", "").unwrap();
        store
            .create_account(
                "agy-race",
                "AGY",
                "agy",
                2,
                &serde_json::json!({
                    "refresh_token": "1//rt-race",
                    "proxy": "socks5h://u:p@198.51.100.10:1080"
                })
                .to_string(),
            )
            .unwrap();
        let row = store.get_account("agy-race").unwrap().unwrap();

        // M2: 原子首次失败入队 attempts == 1，二次冲突递增为 2
        store
            .enqueue_egress_pending_release_failed("lease-poison-0", "ctx-1", "500 err1")
            .unwrap();
        let list1 = store.list_egress_pending_releases(10).unwrap();
        assert_eq!(list1.len(), 1);
        assert_eq!(list1[0].attempts, 1);
        assert_eq!(list1[0].last_error.as_deref(), Some("500 err1"));

        store
            .enqueue_egress_pending_release_failed("lease-poison-0", "ctx-2", "500 err2")
            .unwrap();
        let list2 = store.list_egress_pending_releases(10).unwrap();
        assert_eq!(list2[0].attempts, 2);
        assert_eq!(list2[0].context, "ctx-2");
        assert_eq!(list2[0].last_error.as_deref(), Some("500 err2"));

        // H2: list_egress_pending_release_ids 包含待释放 ID，且 CAS 事务原子拒绝认领 outbox 中的租约
        let ids = store.list_egress_pending_release_ids().unwrap();
        assert!(ids.contains("lease-poison-0"));

        let mut claim_patch = serde_json::Map::new();
        claim_patch.insert("egress_lease_id".into(), serde_json::json!("lease-poison-0"));
        claim_patch.insert("egress_proxy_id".into(), serde_json::json!("p-jp"));
        assert!(
            !store
                .merge_account_egress_metadata_cas(
                    "agy-race",
                    row.created_at,
                    "proxy",
                    "socks5h://u:p@198.51.100.10:1080",
                    "egress_lease_id",
                    None,
                    &claim_patch,
                )
                .unwrap(),
            "已进入 outbox 待释放队列的租约必须被 CAS 原子拒绝认领"
        );
        let after_refused: serde_json::Value =
            serde_json::from_str(&store.get_account("agy-race").unwrap().unwrap().extra).unwrap();
        assert!(after_refused.get("egress_lease_id").is_none());

        // M3: 64 条反复失败（attempts=2）的旧条目之后的新条目（attempts=0 与 attempts=1）必须排在最前面
        for i in 1..64 {
            let lid = format!("lease-poison-{i}");
            store
                .enqueue_egress_pending_release_failed(&lid, "poison", "403 permanent")
                .unwrap();
            store
                .record_egress_pending_release_failure(&lid, "403 permanent")
                .unwrap();
        }
        store
            .enqueue_egress_pending_release("lease-fresh-0", "fresh-tx", None)
            .unwrap();
        store
            .enqueue_egress_pending_release_failed("lease-fresh-1", "fresh-fail", "502 transient")
            .unwrap();

        let batch = store.list_egress_pending_releases(64).unwrap();
        assert_eq!(batch.len(), 64);
        assert_eq!(batch[0].lease_id, "lease-fresh-0");
        assert_eq!(batch[0].attempts, 0);
        assert_eq!(batch[1].lease_id, "lease-fresh-1");
        assert_eq!(batch[1].attempts, 1);
    }

    #[test]
    fn rt_dead_fp_is_server_protected_across_replace_merge_and_clears_on_rt_rotation() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_group("codex", "", "").unwrap();
        store
            .create_account(
                "codex-rt-prot",
                "codex",
                "codex",
                1,
                &serde_json::json!({
                    "refresh_token": "rt-dead-1",
                    "access_token": "at-1",
                    "chatgpt_account_id": "ws-1",
                    "proxy": "http://127.0.0.1:8080",
                    "rt_dead_fp": "0123456789abcdef"
                })
                .to_string(),
            )
            .unwrap();

        // 1) Replace 模式未回传 rt_dead_fp（且未换 RT）-> 必须自动保留原 rt_dead_fp
        let replace_patch = AccountPatch {
            extra: Some(
                serde_json::json!({
                    "refresh_token": "rt-dead-1",
                    "access_token": "at-1",
                    "chatgpt_account_id": "ws-1",
                    "proxy": "http://127.0.0.1:8080",
                    "codex_client_mode": "cli"
                })
                .to_string(),
            ),
            ..AccountPatch::default()
        };
        assert_eq!(
            store
                .update_account_from_admin(
                    "codex-rt-prot",
                    &replace_patch,
                    AccountExtraEdit::Replace {
                        allow_credential_drop: false,
                    },
                )
                .unwrap(),
            UpdateAccountOutcome::Ok
        );
        let after_replace: serde_json::Value =
            serde_json::from_str(&store.get_account("codex-rt-prot").unwrap().unwrap().extra)
                .unwrap();
        assert_eq!(
            after_replace.get("rt_dead_fp").and_then(|v| v.as_str()),
            Some("0123456789abcdef"),
            "Replace PATCH 未换 RT 时不得擦除服务端独占 rt_dead_fp"
        );

        // 2) Merge 模式企图置 null 或伪造 rt_dead_fp -> 忽略，仍保留原值
        let merge_null_patch = AccountPatch {
            extra: Some(serde_json::json!({ "rt_dead_fp": null }).to_string()),
            ..AccountPatch::default()
        };
        assert_eq!(
            store
                .update_account_from_admin(
                    "codex-rt-prot",
                    &merge_null_patch,
                    AccountExtraEdit::Merge,
                )
                .unwrap(),
            UpdateAccountOutcome::Ok
        );
        let after_merge_null: serde_json::Value =
            serde_json::from_str(&store.get_account("codex-rt-prot").unwrap().unwrap().extra)
                .unwrap();
        assert_eq!(
            after_merge_null.get("rt_dead_fp").and_then(|v| v.as_str()),
            Some("0123456789abcdef"),
            "Merge PATCH rt_dead_fp=null 不得清除锁存"
        );

        // 3) Merge 模式换绑新 refresh_token -> 自动清除旧 rt_dead_fp
        let rotate_patch = AccountPatch {
            extra: Some(serde_json::json!({ "refresh_token": "rt-fresh-2" }).to_string()),
            ..AccountPatch::default()
        };
        assert_eq!(
            store
                .update_account_from_admin("codex-rt-prot", &rotate_patch, AccountExtraEdit::Merge)
                .unwrap(),
            UpdateAccountOutcome::Ok
        );
        let after_rotate: serde_json::Value =
            serde_json::from_str(&store.get_account("codex-rt-prot").unwrap().unwrap().extra)
                .unwrap();
        assert!(
            after_rotate.get("rt_dead_fp").is_none(),
            "换绑新 refresh_token 时必须自动清除旧 rt_dead_fp"
        );

        // 4) apply_account_extra_changes 写入 rt_dead_fp=null 必须直接删键，绝不残留 JSON null
        let set_dead = gw_core::account::ExtraChanges::from([(
            gw_core::account::RT_DEAD_FP_KEY.to_owned(),
            gw_core::account::ExtraChange {
                previous: None,
                value: Some(serde_json::json!("fedcba9876543210")),
                revision: 1,
                requires_credentials: false,
            },
        )]);
        let after_set = store
            .apply_account_extra_changes("codex-rt-prot", &set_dead)
            .unwrap()
            .unwrap();
        assert_eq!(
            after_set
                .get(gw_core::account::RT_DEAD_FP_KEY)
                .and_then(|v| v.as_str()),
            Some("fedcba9876543210")
        );
        let clear_dead = gw_core::account::ExtraChanges::from([(
            gw_core::account::RT_DEAD_FP_KEY.to_owned(),
            gw_core::account::ExtraChange {
                previous: Some(serde_json::json!("fedcba9876543210")),
                value: Some(serde_json::Value::Null),
                revision: 2,
                requires_credentials: false,
            },
        )]);
        let after_clear = store
            .apply_account_extra_changes("codex-rt-prot", &clear_dead)
            .unwrap()
            .unwrap();
        assert!(
            !after_clear.contains_key(gw_core::account::RT_DEAD_FP_KEY),
            "apply_account_extra_changes 写 rt_dead_fp=null 必须删键而不残留 null"
        );
    }

    #[test]
    fn reauth_codex_if_unchanged_checks_user_workspace_proxy_aba_and_clears_rt_dead_fp() {
        use base64::Engine as _;
        let make_jwt = |claims: serde_json::Value| {
            let h = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(r#"{"alg":"RS256","typ":"JWT"}"#);
            let p = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
            format!("{h}.{p}.sig")
        };

        let store = SqliteStore::open_in_memory().unwrap();
        store.create_group("CODEX", "", "").unwrap();
        let old_id_token = make_jwt(serde_json::json!({
            "email": "alice@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "ws-team-1",
                "chatgpt_user_id": "user-alice"
            }
        }));
        store
            .create_account_atomic(
                "cx-1",
                "CODEX",
                "codex",
                1,
                false,
                &serde_json::json!({
                    "proxy": "http://10.0.0.1:8080",
                    "access_token": "at_old",
                    "refresh_token": "rt_old",
                    "id_token": old_id_token,
                    "chatgpt_account_id": "ws-team-1",
                    "email": "alice@example.com",
                    "rt_dead_fp": "deadfp123"
                })
                .to_string(),
            )
            .unwrap();
        let row = store.get_account("cx-1").unwrap().unwrap();

        // 1) 同工作区不同用户（bob vs alice）-> IdentityMismatch
        let bob_id_token = make_jwt(serde_json::json!({
            "email": "bob@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "ws-team-1",
                "chatgpt_user_id": "user-bob"
            }
        }));
        let bob_fields: serde_json::Map<String, serde_json::Value> = serde_json::from_value(
            serde_json::json!({
                "access_token": "at_bob",
                "refresh_token": "rt_bob",
                "id_token": bob_id_token,
                "chatgpt_account_id": "ws-team-1",
                "chatgpt_user_id": "user-bob",
                "email": "bob@example.com"
            }),
        )
        .unwrap();
        assert_eq!(
            store
                .reauth_codex_if_unchanged(
                    "cx-1",
                    "CODEX",
                    Some("http://10.0.0.1:8080"),
                    Some(row.created_at),
                    &bob_fields
                )
                .unwrap(),
            CodexReauthOutcome::IdentityMismatch
        );

        // 2) 新凭据缺失 chatgpt_account_id -> IdentityMismatch（不得静默放行）
        let no_ws_id_token = make_jwt(serde_json::json!({
            "email": "alice@example.com",
            "https://api.openai.com/auth": { "chatgpt_user_id": "user-alice" }
        }));
        let no_ws_fields: serde_json::Map<String, serde_json::Value> = serde_json::from_value(
            serde_json::json!({
                "access_token": "at_nows",
                "refresh_token": "rt_nows",
                "id_token": no_ws_id_token,
                "chatgpt_user_id": "user-alice",
                "email": "alice@example.com"
            }),
        )
        .unwrap();
        assert_eq!(
            store
                .reauth_codex_if_unchanged(
                    "cx-1",
                    "CODEX",
                    Some("http://10.0.0.1:8080"),
                    Some(row.created_at),
                    &no_ws_fields
                )
                .unwrap(),
            CodexReauthOutcome::IdentityMismatch
        );

        // 3) 代理漂移或 created_at 漂移 -> Drifted
        let alice_new_token = make_jwt(serde_json::json!({
            "email": "ALICE@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "ws-team-1",
                "chatgpt_user_id": "user-alice"
            }
        }));
        let alice_fields: serde_json::Map<String, serde_json::Value> = serde_json::from_value(
            serde_json::json!({
                "access_token": "at_alice_new",
                "refresh_token": "rt_alice_new",
                "id_token": alice_new_token,
                "chatgpt_account_id": "ws-team-1",
                "chatgpt_user_id": "user-alice",
                "email": "ALICE@example.com",
                "proxy": "http://evil-override:9999"
            }),
        )
        .unwrap();
        assert_eq!(
            store
                .reauth_codex_if_unchanged(
                    "cx-1",
                    "CODEX",
                    Some("http://10.0.0.99:8080"),
                    Some(row.created_at),
                    &alice_fields
                )
                .unwrap(),
            CodexReauthOutcome::Drifted
        );
        assert_eq!(
            store
                .reauth_codex_if_unchanged(
                    "cx-1",
                    "CODEX",
                    Some("http://10.0.0.1:8080"),
                    Some(row.created_at + 1),
                    &alice_fields
                )
                .unwrap(),
            CodexReauthOutcome::Drifted
        );

        // 4) 合法同用户续签 -> Ok，更新凭据、保留原 proxy、清除 rt_dead_fp
        assert_eq!(
            store
                .reauth_codex_if_unchanged(
                    "cx-1",
                    "CODEX",
                    Some("http://10.0.0.1:8080"),
                    Some(row.created_at),
                    &alice_fields
                )
                .unwrap(),
            CodexReauthOutcome::Ok
        );
        let updated = store.get_account("cx-1").unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&updated.extra).unwrap();
        assert_eq!(extra["refresh_token"], "rt_alice_new");
        assert_eq!(extra["proxy"], "http://10.0.0.1:8080");
        assert!(extra.get(gw_core::account::RT_DEAD_FP_KEY).is_none());
    }

    #[test]
    fn kilo_usage_real_cost_deducts_cached_tokens_and_rebalance_protects_kilo() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.create_group("KILO", "", "").unwrap();
        store
            .create_account_atomic(
                "kilo-u1",
                "KILO",
                "kilo",
                2,
                false,
                r#"{"refresh_token":"kilo_rt_12345678901234","dpop_key":"k1","access_token":"old_at","expires_at":"2099-01-01T00:00:00Z","proxy":"http://10.0.0.5:8080"}"#,
            )
            .unwrap();

        // 1. 记录 1M total input（其中 900k cached_tokens）、100k output，real_cache_read_tokens=0 模拟历史行
        store
            .conn
            .lock()
            .execute(
                "INSERT INTO usage_records (account_id, model, input_tokens, output_tokens, cache_read_tokens, real_cache_read_tokens, lane, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, 'kilo', 1800000000)",
                rusqlite::params!["kilo-u1", "gpt-6.3-astra", 1_000_000i64, 100_000i64, 900_000i64],
            )
            .unwrap();
        let rows = store.usage_by_model(&UsageFilter::default()).unwrap();
        assert_eq!(rows.len(), 1);
        // 100k uncached * $8/M = $0.80, 900k cached * $0.40/M = $0.36, 100k output * $40/M = $4.00 -> total $5.16
        let expected_cost = 0.80 + 0.36 + 4.00;
        assert!(
            (rows[0].cost_real_usd - expected_cost).abs() < 1e-6,
            "Kilo real_cost 必须扣除缓存读取而非全额按 $8/M 计费: got {} expected {}",
            rows[0].cost_real_usd,
            expected_cost
        );

        // 2. 全量重均衡（only_unassigned=false）在 DB 事务层禁止覆盖 kilo 账号出口
        let err = store
            .apply_egress_rebalance_atomic_with_opts(
                &[("kilo-u1".into(), "http://10.0.0.9:8080".into())],
                false,
                true,
            )
            .unwrap_err();
        assert!(err.to_string().contains("Kilo"));

        // 3. 轮换 kilo 的 dpop_key（未传新 access_token）应自动清空旧 access_token/expires_at
        let patch = gw_core::store::AccountPatch {
            extra: Some(r#"{"dpop_key":"k2"}"#.into()),
            ..Default::default()
        };
        let (outcome, _) = store
            .update_account_admin_atomic(
                "kilo-u1",
                &patch,
                Some(AccountExtraEdit::Merge),
                false,
                &EgressAdminUpdateOptions::default(),
            )
            .unwrap();
        assert!(matches!(outcome, UpdateAccountOutcome::Ok));
        let row = store.get_account("kilo-u1").unwrap().unwrap();
        let ex: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert!(ex.get("access_token").is_none());
        assert!(ex.get("expires_at").is_none());

        // 4. create_account_atomic 与 update_account_admin_atomic 均须物理剥离 null 服务端租约键
        store
            .create_account_atomic(
                "kilo-null-lease",
                "KILO",
                "kilo",
                2,
                false,
                r#"{"refresh_token":"kilo_rt_null_test_1234","dpop_key":"k1","proxy":"http://10.0.0.6:8080","egress_lease_id":null,"egress_proxy_id":null,"egress_geo":null}"#,
            )
            .unwrap();
        let row_null = store.get_account("kilo-null-lease").unwrap().unwrap();
        let ex_null: serde_json::Value = serde_json::from_str(&row_null.extra).unwrap();
        let obj_null = ex_null.as_object().unwrap();
        assert!(
            !obj_null.contains_key("egress_lease_id")
                && !obj_null.contains_key("egress_proxy_id")
                && !obj_null.contains_key("egress_geo"),
            "create_account_atomic 必须剥离 null 服务端租约键: {ex_null}"
        );

        // 5. kilo_only_owners 仅返回纯 kilo 组，不混入其他 provider 或混合组
        store.create_group("DARIO", "", "").unwrap();
        store
            .create_account_atomic("dario-1", "DARIO", "claude-dario", 2, false, "{}")
            .unwrap();
        store.create_group("MIXED", "", "").unwrap();
        store
            .create_account_atomic("mix-k", "MIXED", "kilo", 2, false, "{}")
            .unwrap();
        store
            .create_account_atomic("mix-d", "MIXED", "claude-dario", 2, false, "{}")
            .unwrap();
        let kilo_owners = store.kilo_only_owners().unwrap();
        assert!(kilo_owners.contains("KILO"));
        assert!(!kilo_owners.contains("DARIO"));
        assert!(!kilo_owners.contains("MIXED"));
    }
}
