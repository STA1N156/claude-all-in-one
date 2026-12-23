//! worker 角色 —— 实际反代。
//!
//! 绑定固定出口(egress)+ 管理一组账号(account_group)。
//! 暴露 `/v1/messages`(和对外一样,绑 localhost 高位端口)+ `/health`。
//! 选号走组内 v52 会话亲和调度(见 [`scheduler`]):同会话钉同账号,最大化 Kiro
//! prefix cache 命中(缓存按上游账号隔离)。

mod alert_email;
mod alert_qmsg;
mod gates;
pub(crate) mod pool_breaker;
mod cost_index;
mod scheduler;
pub(crate) use scheduler::PREFERRED_LOAD_KEY;
mod chat;
mod native;
mod control;
mod account_ops;
mod quota_refresh;
mod errors;
mod refresh_flight;
mod refresh_guard;
mod request_log;
mod response;
mod startup;
#[cfg(test)]
mod dual_lane_tests;
#[cfg(test)]
mod quota_retry_tests;

use chat::*;
use native::*;
use control::*;
use errors::*;
use refresh_guard::{refreshed_extra_delta, REFRESH_TOKEN_KEY};
use request_log::*;
use response::*;
use gates::{
    batch_guard_gate, conv_refusal_gate, conv_refusal_lane_blocked_peek,
    conv_refusal_reject_response, pool_breaker_gate, refusal_guard_gate, refusal_guard_record,
    refusal_guard_record_state_keyed, refusal_repeat_response, request_screen_gate,
    save_refusal_evidence_keyed, stdin_contamination_gate, user_guard_gate,
};

pub use startup::run;

use std::path::Path;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use gw_core::account::Account;
use gw_core::config::{AccountsConfig, InstancesConfig, SystemConfig};
use gw_core::error::{UpstreamError, UpstreamErrorKind};
use gw_core::openai::{Wire, WireFrame};
use gw_core::provider::{
    AccountQuota, CallCtx, ChatRequest, ChatUsage, NativeItem, NativeRequest, NativeStream,
    Provider, SseEvent, StreamItem,
};
use gw_core::store::{RequestLog, UsageRecord, UsageSink};
use gw_store::SqliteStore;

use crate::egress;
use crate::registry::Registry;
use scheduler::AccountScheduler;

/// 设置热调链路的**可观测状态**:worker 此刻真正在用的值 + 最近一次同步的结果。
///
/// ## 为什么需要它
///
/// 热调链路有两处**静默**失败:overlay 解析失败会每 30s 跳过一轮并**永久**保持旧配置
/// (只留一行 error 日志);本版本不认识的字段会被无声忽略(镜像比写库的那个旧时发生)。
/// 两者在面板上与「保存成功」完全无法区分,于是「我改了没生效」变成一个查不下去的问题 ——
/// 只能靠翻业务数据反推(如观察计费命中率有没有跳变),而那要等几分钟且需要有流量。
///
/// 把 worker **实际生效的值**回显出来,「没生效」与「生效了但我看早了」才分得开。
#[derive(Clone, Default)]
struct SettingsSync {
    /// 最近一次**成功应用**的 unix 秒。0 = 启动后一次都没成功过。
    applied_at: i64,
    /// 最近一次同步的错误(空 = 正常)。非空时 [`Self::applied_at`] 停在上次成功的时刻,
    /// 「现在 − applied_at」就是配置已经僵住多久 —— 这正是静默失效唯一的外部特征。
    error: String,
    /// 本版本不认识、已被忽略的 overlay 字段。非空 = 本进程镜像比写库的那个旧,
    /// 表现为「别的设置都生效,就这一个不生效」。
    unknown: Vec<String>,
    /// worker **应用之后**在用的关键热调值(不是 DB 里存的那份)。
    effective: serde_json::Value,
    /// 本 worker 的 provider 是否真的热应用 **provider 级**设置(缓存计费/图像/实验开关)。
    /// `false` 时 [`Self::effective`] 里那半边是「算得出但没生效」——必须让面板知道,
    /// 否则它会对着一份从未应用的值报「一致」。scheduler 那半边不受影响,一直是热的。
    provider_hot: bool,
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 合并 `quota_cache` 缓存快照与 `provider.cached_account_quota()` 内存实时快照（纯内存只读，无任何 I/O）。
fn merge_cached_and_live_quota(
    cached: Option<AccountQuota>,
    live: Option<AccountQuota>,
) -> Option<AccountQuota> {
    match (cached, live) {
        (None, None) => None,
        (Some(c), None) => Some(c),
        (None, Some(l)) => Some(l),
        (Some(mut base), Some(live)) => {
            if live.plan_tier.is_some() {
                base.plan_tier = live.plan_tier;
            }
            if live.currency.is_some() && base.currency.is_none() {
                base.currency = live.currency;
            }
            if live.reset_credits.is_some() {
                base.reset_credits = live.reset_credits;
            }
            if live.reset_cards.is_some() {
                base.reset_cards = live.reset_cards;
            }
            if live.on_demand.is_some() {
                base.on_demand = live.on_demand;
            }
            for mut fresh in live.windows {
                match base.windows.iter_mut().find(|w| w.label == fresh.label) {
                    Some(old)
                        if fresh.observed_at > old.observed_at
                            || (fresh.observed_at.is_none() && old.observed_at.is_none()) =>
                    {
                        fresh.reset_at = fresh
                            .reset_at
                            .or(old.reset_at.filter(|t| Some(*t) > fresh.observed_at));
                        fresh.window_secs = fresh.window_secs.or(old.window_secs);
                        *old = fresh;
                    }
                    None => base.windows.push(fresh),
                    _ => {}
                }
            }
            if base.limit <= 0.0 && !base.windows.is_empty() {
                base.percent_used = base
                    .windows
                    .iter()
                    .map(|w| w.percent_used)
                    .fold(0.0, f64::max);
            }
            Some(base)
        }
    }
}

/// worker 此刻在用的**全部**热调值,键名与 `GET /settings` 的应然值逐字对齐。
///
/// 走 `SystemSettings::from_effective` 而不是手写字段清单,有三个理由:
///
/// 1. **手写清单会制造新的盲区**。漏掉的字段在面板上会得出「一致」这个错误结论,
///    而漏掉的恰恰是没人想到的那个(对抗审查三个视角都点了这条)。
/// 2. **键名天然对齐**。应然值就是同一个类型序列化出来的,前端逐键比对不需要映射表。
/// 3. **`default_proxy` 传 `None`**:代理 URL 里可能带 `user:pass@`,而这份数据要经
///    admin 上到浏览器。应然值那边有 `redact_proxy_url` 掩码,这边最省事也最稳的做法
///    是**根本不回显它** —— 少一个字段,少一条泄漏路径。
fn effective_view(eff: &gw_core::config::SystemConfig) -> serde_json::Value {
    serde_json::to_value(gw_core::config::SystemSettings::from_effective(eff, None))
        .unwrap_or(serde_json::Value::Null)
}

/// 掉进面板的错误串要先脱敏:serde 的类型错误会把出错的**值**嵌进消息里,
/// 而那个值可能是 `socks5://user:pass@host`(对抗审查 Architect#6)。
fn redact_err(msg: &str) -> String {
    crate::admin::redact_proxy_url(msg)
}

/// 构造协议守卫拦截的预警文本(纯安全枚举字段,不含 URL/IP/凭据/邮箱,适配通用通知机器人)。
pub(crate) fn format_guard_blocked_notify(
    provider: &str,
    group: &str,
    account_id: &str,
    code: &str,
    field: &str,
    available: usize,
    total: usize,
) -> String {
    format!(
        "[协议守卫拦截] 组 {group} ({provider}) 账号 {account_id} 触发 {code} (字段 {field})，当前可用账号 {available}/{total}，请核查后台或日志"
    )
}

/// 观测 provider 协议守卫是否已锁存（含后台版本监控自行锁存场景，P2-05）；
/// 若已锁存则走统一去重告警入口 `record_guard_blocked` 派发告警。
fn observe_tripped_protocol_guard(st: &WorkerState) -> bool {
    let Some(h) = st.provider.feature_config_health() else {
        return false;
    };
    let tripped = h.get("tripped").and_then(|v| v.as_bool()) == Some(true)
        || h.get("blocked").and_then(|v| v.as_bool()) == Some(true);
    if !tripped {
        return false;
    }
    let scope = h
        .get("scope")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(st.provider.family());
    let code = h
        .get("code")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("protocol_guard");
    let field = h
        .get("field")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("guard");
    let seq = h.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
    let msg = format!("guard_blocked: scope={scope} code={code} field={field} seq={seq}");
    let err = UpstreamError::new(UpstreamErrorKind::GuardBlocked, msg)
        .with_delivery(gw_core::error::RequestDelivery::NotSubmitted);
    record_guard_blocked(st, st.provider.family(), &err);
    true
}

/// 将 provider 内部在异步流或控制面静默记录的单号协议守卫拦截转发到统一告警管线（邮件/Qmsg/Webhook）。
fn flush_provider_guard_block_notifications(st: &WorkerState) {
    for (account_id, err) in st.provider.drain_guard_block_notifications() {
        record_guard_blocked(st, &account_id, &err);
    }
}

/// 记录账号级协议守卫拦截并按 60 分钟冷却去重发送通知(不禁用账号、不阻塞请求)。
fn record_guard_blocked(st: &WorkerState, account_id: &str, err: &UpstreamError) {
    let ev = st.scheduler.mark_guard_blocked(account_id, &err.message);
    if !ev.should_notify {
        return;
    }
    let (available, total) = {
        let views = st.group_views.read();
        st.scheduler.unblocked_available_counts(views.get(&st.group))
    };
    alert_email::spawn_guard_alert(
        st.provider.family(),
        &st.group,
        account_id,
        &ev.code,
        &ev.field,
        available,
        total,
    );
    let Some(store) = st.store.clone() else {
        return;
    };
    let text = format_guard_blocked_notify(
        st.provider.family(),
        &st.group,
        account_id,
        &ev.code,
        &ev.field,
        available,
        total,
    );
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            pool_breaker::send_notify(&store, text).await;
        });
    }
}

/// AGY 嵌入式第三方通道（Google Plan / 3P）的全局热调策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ThirdPartyPolicy {
    enabled: bool,
    priority: gw_core::account::GlobalThirdPartyPriority,
}

impl Default for ThirdPartyPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            priority: gw_core::account::GlobalThirdPartyPriority::ThirdPartyFirst,
        }
    }
}

impl ThirdPartyPolicy {
    fn from_system(sys: &SystemConfig) -> Self {
        let priority = gw_core::account::GlobalThirdPartyPriority::parse(&sys.agy_third_party_priority)
            .unwrap_or(gw_core::account::GlobalThirdPartyPriority::ThirdPartyFirst);
        Self {
            enabled: sys.agy_third_party_enabled,
            priority,
        }
    }
}

/// 在闭区间 `[min, max]` 内生成随机 `u64`（用于 3P 错峰间隔抖动）。
pub(super) fn random_range_u64(min: u64, max: u64) -> u64 {
    if min >= max {
        return min;
    }
    let span = (max as u128 - min as u128) + 1;
    let r = uuid::Uuid::new_v4().as_u128();
    (min as u128 + (r % span)) as u64
}
/// 嵌入式第三方（`google-plan`）通道槽位：
/// - 默认未开启或无绑定号时不构造、不起后台任务；
/// - 构造失败仅记日志降级为 `None`，绝不阻断宿主 AGY worker 启动；
/// - 运行期热开 `agy_third_party_enabled` 并绑定/同步首个 3P 号时按需懒挂载。
#[derive(Default)]
struct ThirdPartySlot {
    state: parking_lot::RwLock<Option<Arc<WorkerState>>>,
    builder: Option<Arc<startup::EmbeddedThirdPartyBuilder>>,
}

impl ThirdPartySlot {
    fn none() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn ready(tp: Arc<WorkerState>) -> Self {
        Self {
            state: parking_lot::RwLock::new(Some(tp)),
            builder: None,
        }
    }

    fn lazy(builder: Arc<startup::EmbeddedThirdPartyBuilder>) -> Self {
        Self {
            state: parking_lot::RwLock::new(None),
            builder: Some(builder),
        }
    }

    fn get(&self) -> Option<Arc<WorkerState>> {
        self.state.read().clone()
    }

    fn is_loaded(&self) -> bool {
        self.state.read().is_some()
    }

    fn has_builder(&self) -> bool {
        self.builder.is_some()
    }

    fn builder(&self) -> Option<&Arc<startup::EmbeddedThirdPartyBuilder>> {
        self.builder.as_ref()
    }
}

struct WorkerState {
    instance: u32,
    egress_desc: String,
    group: String,
    provider: Arc<dyn Provider>,
    /// 号池熔断运行时（`google-plan` 通道使用 `Scope::GooglePlan`；其它通道为 `None`，Kiro 仍走全局静态熔断器）。
    breaker: Option<Arc<pool_breaker::Runtime>>,
    /// 嵌入式第三方（`google-plan`）通道槽位：仅在 `provider.family() == "agy"` worker 上按需构造。
    /// 持有独立的 `GooglePlanProvider`、`AccountScheduler`、`Scope::GooglePlan` 熔断器与额度窗口持久化，
    /// 与宿主 AGY worker 共享 `store`、`usage_sink`、`pending_writes` 与 `group_views`。
    third_party: ThirdPartySlot,
    /// 写入 SQLite `accounts.extra` 时的键前缀：普通 worker 为 `None`，
    /// 嵌入式 `third_party` `WorkerState` 为 `Some(GOOGLE_PLAN_EXTRA_PREFIX)`，确保 3P 刷新的凭据
    /// 只写入 `google_plan_*` 键而绝不覆盖 AGY 的 `access_token`/`refresh_token`/`expires_at`。
    extra_write_prefix: Option<&'static str>,
    /// 全局 3P 开关与默认优先级（启动初载 + 30s 设置热同步；与嵌入式 3P 通道共享同一把锁，确保热关瞬时生效）。
    third_party_policy: Arc<parking_lot::RwLock<ThirdPartyPolicy>>,
    /// 是否允许挂载无鉴权内网控制面路由（loopback 或 `GW_TRUST_INTERNAL_CONTROL=1/true/yes`）。
    pub(crate) control_routes_enabled: bool,
    /// 设置热调的可观测状态,见 [`SettingsSync`]。`/health` 直接回显。
    settings_sync: parking_lot::RwLock<SettingsSync>,
    /// 原生 Responses 请求解压后的体积上限,与 `/v1/responses` 入站 DefaultBodyLimit 同源
    /// (`effective_max_responses_body_bytes`,只用于原生链路)。
    max_body_bytes: usize,
    /// 组内账号 v52 会话亲和调度器(选号 + 并发 + 冷却/禁用生命周期 + 凭证真值)。
    scheduler: AccountScheduler,
    /// per-account 刷新单飞锁:同一账号同时只允许一个 in-flight refresh(契约 H4)。
    /// 避免两个首请求并发刷新、互相覆盖 rolling refresh_token 导致一方 invalid_grant。
    refresh_locks: parking_lot::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// 401/403 被拒刷新的冷却表:account_id → 上次**成功**刷新时刻。
    /// 2026-09-09 实态:bot7-3/grokbot1 在一小时内被「401 → 同号刷新 → 再 401 → 再刷」
    /// 风暴反复打 oauth/token,最终 shouldLogout 终态死亡(疑似 RT 轮换重用检测/高频
    /// 风控)。token 本来 60 天有效,高频刷新零收益高风险 → 同账号 10 分钟内只允许
    /// 一次被拒刷新,再 401 直接拿新 token 重试,仍失败就交上层判死,绝不连环刷。
    rejection_refresh_at: parking_lot::Mutex<
        std::collections::HashMap<String, std::time::Instant>,
    >,
    /// usage 落库汇(#130)。打开失败时为 None(降级:usage 仅记日志不入库)。
    usage_sink: Option<Arc<dyn UsageSink>>,
    /// 在途异步 usage / 请求日志落库登记(停机排空时尽力等它们收尾)。
    pending_writes: Arc<PendingWrites>,
    /// 按账号共享的单飞刷新任务表 + 在途刷新计数(停机按刷新总上限等它们落库)。
    /// 宿主 AGY 与嵌入式 `third_party` 各自持有独立实例，避免同 `account_id` 互相碰撞。
    refresh_flights: Arc<refresh_flight::RefreshFlights>,
    /// 控制面库(账号事实源):刷新后回写 rolling refresh_token、30s 周期 sync 账号集。
    /// None = 库打开失败(降级:账号只来自 yaml 启动快照,改动需重启)。
    store: Option<Arc<SqliteStore>>,
    /// 账号配额缓存(account_id → (配额或 None, 上次**尝试**时刻)),由后台 sweep 按活跃度刷新。
    /// 关键:成功与失败都写入时刻 → 失败也受 TTL 节流(否则每次 /health 都重打上游,
    /// 审查 Skeptic#5)。value 的 `Option` 为 None 表示"查过但失败/无配额"。
    quota_cache: parking_lot::Mutex<
        std::collections::HashMap<String, (Option<AccountQuota>, std::time::Instant)>,
    >,
    /// 配额刷新在途去重:同账号同时只一个 getUsageLimits 在跑。
    quota_inflight: parking_lot::Mutex<std::collections::HashSet<String>>,
    /// 配额刷新并发上限信号量:防 /health 一次性给上百个账号同时刷新造成 stampede
    /// (审查 Architect#4)。后台任务先抢 permit 再打上游。
    quota_sem: Arc<tokio::sync::Semaphore>,
    /// 账号集同步串行锁(审查 Skeptic#1/Architect#1):30s 周期循环与 `/sync` 端点
    /// 并发跑 `sync_accounts_from_db` 时,若不串行"读 DB 快照 → 应用 scheduler",
    /// 旧快照可能最后应用,把刚导入的账号从内存移掉(等下轮才回来)。
    sync_lock: tokio::sync::Mutex<()>,
    /// **分组成员视图快照**:组名 → 该组在本 worker 名下的成员集与组内优先级。
    /// 与账号集同一轮同步(同一把 `sync_lock`),admin 改完可用 `/sync` 立即推送。
    /// 经 `Arc` 与嵌入式 `third_party` 共享，保证双通道成员视图严格原子一致。
    ///
    /// 查不到的组名一律当**空视图**处理(→ 503),**绝不回落成全量池** —— 那等于
    /// 把一个受限分组的请求以全量权限放行,是静默提权。
    group_views: Arc<parking_lot::RwLock<std::collections::HashMap<String, scheduler::GroupView>>>,
    /// worker 的 egress client(provider 已持有同一个;此处保留供诊断)。
    _client: reqwest::Client,
}

/// 配额刷新最大并发(stampede 护栏):上百账号同时被查看也只 N 个在打上游。
const QUOTA_MAX_CONCURRENCY: usize = 3;
/// 额度窗口冷却提前解除的门槛:**每个**窗口的已用比例都低于它才算额度已恢复。
/// 留 10% 余量而不是贴着 100%:刚用满的号上游统计可能略滞后(显示 97%),贴线判会
/// 放回去→再撞满→再冷却,每分钟来回一次。
const QUOTA_LIFT_MAX_PERCENT: f64 = 90.0;

/// 配额是否明显有余量(用于提前解除额度窗口冷却)。没有分窗口数据的配额(如 Kiro 月度积分)
/// 一律不算——那类号不会进额度窗口冷却,也不该被这里放出来。
fn quota_has_headroom(q: &AccountQuota) -> bool {
    !q.windows.is_empty()
        && q.windows
            .iter()
            .all(|w| w.percent_used.is_finite() && w.percent_used < QUOTA_LIFT_MAX_PERCENT)
}

/// 把一个过去的墙钟时刻换算成单调时钟时刻(被动额度快照的上游查询时刻 → `lift_quota_window`)。
/// 时刻在未来(墙钟回拨/快照异常)或早于单调时钟起点 → `None`(调用方保守地不解除冷却)。
fn instant_from_system_time(t: std::time::SystemTime) -> Option<std::time::Instant> {
    let age = std::time::SystemTime::now().duration_since(t).ok()?;
    std::time::Instant::now().checked_sub(age)
}

/// 后台配额轮询一轮间隔下/上限(秒)。🟢 对齐 static_flow(240–300s + 抖动)。
/// worker 自身每轮兜底刷新一遍账号配额,不依赖 /health 被打。
/// 也是活跃号的额度查询间隔(闲置号见 [`QUOTA_IDLE_POLL_SECS`])。
const QUOTA_POLL_MIN_SECS: u64 = 240;
const QUOTA_POLL_MAX_SECS: u64 = 300;
/// 闲置号(近 [`QUOTA_ACTIVE_WINDOW_SECS`] 内没起跑过)的额度查询间隔。
///
/// 2026-12-12 排查「没人用的号也掉模型」:旧逻辑下 router 高频轮询 worker `/health`,每次都给
/// **全部**号(含 1200+ 停用号)里缓存超 60 秒的查一次 getUsageLimits,查额度要有效令牌 → 每个号
/// 每小时刷新一次令牌、全天候不停。真实 IDE 只在有人用时才和上游通信,这种「几千个号 24 小时被查
/// 额度、刷令牌」的形态本身就像在批量操作账号。现在:`/health` 只读缓存;活跃号照旧每轮查;
/// 闲置号隔很久才查一次;停用号不查额度,只做低频 RT 保活(见 [`RT_KEEPALIVE_SECS`])。
const QUOTA_IDLE_POLL_SECS: u64 = 6 * 3600;
/// 「活跃号」窗口:这么久内起跑过的号按 [`QUOTA_POLL_MIN_SECS`] 正常轮询额度。
const QUOTA_ACTIVE_WINDOW_SECS: u64 = 1800;
/// 停用号的 RT 保活间隔:距上次换到令牌超过这么久才刷新一次(防 RT 长期不用失效),不查额度。
/// 上游没给 RT 的失效时间,取保守值;以前是每小时一次。
const RT_KEEPALIVE_SECS: i64 = 3 * 86400;
/// 每轮 sweep 最多给几个停用号做 RT 保活:摊开,不在同一时刻集中刷一批号。
const RT_KEEPALIVE_PER_SWEEP: usize = 5;

/// 停用号 RT 保活的上次**尝试**时刻(本进程内)。RT 已死的号刷新失败后令牌过期时刻不会前进,
/// 不记尝试时刻就会每轮被重新选中、再失败一次,还占满保活名额(2026-12-12 上线后实测 5 个死号
/// 每 5 分钟各失败一次)。这里只做退避,不改号的状态:失效判定可能被号池熔断计数。
static RT_KEEPALIVE_TRIED: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// 停用号保活时上游明确判定 RT 已失效(TokenInvalid)后,在号的 extra 里记下这条 RT 的指纹。
/// 之后**不再对这条 RT 刷新**(用户 12-12:「失败的就不再刷新了」);号重新导入换了新 RT 时指纹对不上,
/// 自动恢复保活,不用手动清标记。网络抖动等临时失败不记,只按 [`RT_KEEPALIVE_SECS`] 退避。
const RT_DEAD_FP_KEY: &str = gw_core::account::RT_DEAD_FP_KEY;

/// `reset_account?force=true` 持久化清理 Codex `rt_dead_fp` 的显式结果。
pub(super) enum ClearDeadRtOutcome {
    Cleared,
    CredentialConflict,
    NotFound,
    PersistFailed(String),
}

/// refresh_token 的指纹(sha256 前 16 个十六进制字符),只用来比对是不是同一条 RT,不可逆推。
fn rt_fingerprint(rt: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(rt.as_bytes())[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// 这个号当前的 RT 是不是已被确认失效(标记的指纹与当前 RT 一致)。没有 RT 的号也不保活。
fn rt_marked_dead(dead_fp: Option<&str>, rt: Option<&str>) -> bool {
    match rt.map(str::trim).filter(|r| !r.is_empty()) {
        None => true,
        Some(rt) => dead_fp
            .map(str::trim)
            .is_some_and(|fp| !fp.is_empty() && fp == rt_fingerprint(rt)),
    }
}

/// 距上次保活尝试够不够久(没试过 = 够)。
fn rt_keepalive_backoff_over(last_tried: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    last_tried.is_none_or(|t| now.saturating_duration_since(t).as_secs() >= RT_KEEPALIVE_SECS as u64)
}

/// 后台轮询该不该给这个(未停用的)号查额度。`idle_secs` = 距上次起跑秒数(本进程没用过 = None),
/// `cache_age` = 距上次查询(成功或失败)多久(从没查过 = None)。
fn quota_poll_due(idle_secs: Option<u64>, cache_age: Option<std::time::Duration>) -> bool {
    let Some(age) = cache_age else {
        return true; // 从没查过:查一次,补齐面板与订阅档位。
    };
    let active = idle_secs.is_some_and(|s| s <= QUOTA_ACTIVE_WINDOW_SECS);
    let floor = if active { QUOTA_POLL_MIN_SECS } else { QUOTA_IDLE_POLL_SECS };
    age.as_secs() >= floor
}

/// 停用号该不该做一次 RT 保活。`expires_at` = 当前 access token 的过期时刻(unix 秒;换票时写入,
/// 约等于上次刷新时刻 + 1 小时)。没有过期信息的号按「该刷」处理一次(刷完就有了)。
fn rt_keepalive_due(expires_at: Option<i64>, now_unix: i64) -> bool {
    match expires_at {
        Some(exp) => now_unix - exp >= RT_KEEPALIVE_SECS - 3600,
        None => true,
    }
}

/// 启动后首轮配额 sweep 的短延迟:让启动握手/warm 先跑,但远早于 240s,避免"重启后无人看
/// dashboard 时前几分钟配额全空"的冷启动窗口(对抗审查 Skeptic#5)。
const QUOTA_POLL_WARMUP_SECS: u64 = 20;

/// 在 `[min, max]` 内取一个秒数。沿用 `SystemTime` 亚秒纳秒做熵:
/// 抖动只为打散轮询时刻、避免精确固定间隔成为可识别指纹(防封),不需密码学强度随机。
fn jittered_secs(min: u64, max: u64) -> u64 {
    if min >= max {
        return min;
    }
    let span = max - min + 1;
    let entropy = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    min + (entropy % span)
}

impl WorkerState {
    /// 读取已挂载的嵌入式 3P 运行态（无锁竞争读克隆）。
    pub(super) fn third_party_state(&self) -> Option<Arc<WorkerState>> {
        self.third_party.get()
    }

    /// 本 worker 是否对外具备嵌入式 3P 能力：已挂载，或 AGY worker 具备懒构造器且 `agy_third_party_enabled == true`。
    pub(super) fn has_embedded_third_party_capability(&self) -> bool {
        self.control_routes_enabled
            && (self.third_party.is_loaded()
                || (self.provider.family() == "agy"
                    && self.third_party.has_builder()
                    && self.third_party_policy.read().enabled))
    }

    /// 按需构造嵌入式 3P 通道（幂等、线程安全、失败仅降级日志绝不抛错影响宿主 AGY）：
    /// - 仅在 `agy_third_party_enabled == true` 且存在懒构造器时执行；
    /// - `require_bound == true` 时还要求 `host_accounts` 至少有一个已绑定 3P 的账号。
    pub(super) fn ensure_embedded_third_party(
        &self,
        host_accounts: &[Arc<Account>],
        require_bound: bool,
    ) -> Option<Arc<WorkerState>> {
        if let Some(tp) = self.third_party.get() {
            return Some(tp);
        }
        if !self.third_party_policy.read().enabled {
            return None;
        }
        let builder = self.third_party.builder()?;
        if require_bound
            && !host_accounts
                .iter()
                .any(|a| gw_core::account::has_google_plan_binding(a.as_ref()))
        {
            return None;
        }
        let _guard = builder.lock_build();
        if let Some(tp) = self.third_party.get() {
            return Some(tp);
        }
        match builder.try_build(host_accounts) {
            Ok(tp) => {
                *self.third_party.state.write() = Some(tp.clone());
                Some(tp)
            }
            Err(e) => {
                tracing::error!(
                    instance = self.instance,
                    group = %self.group,
                    "构造 AGY 嵌入式 3P (google-plan) 通道失败，已降级关闭 3P，不影响 AGY 主通道运行: {e}"
                );
                None
            }
        }
    }

    #[allow(dead_code)]
    fn note_account_issue(
        &self,
        account_id: &str,
        error: &UpstreamError,
        generation: Option<Option<i64>>,
        expected_cred_gen: Option<u64>,
    ) {
        self.note_account_issue_with_gens(account_id, error, generation, expected_cred_gen, None);
    }

    fn note_account_issue_with_gens(
        &self,
        account_id: &str,
        error: &UpstreamError,
        generation: Option<Option<i64>>,
        expected_root_cred_gen: Option<u64>,
        expected_at_gen: Option<u64>,
    ) {
        if self.provider.family() != "google-plan" {
            return;
        }
        // google-plan 的 7 天常规 RT 过期只返回裸 TokenInvalid（不带 account_issue），不触发整池熔断；
        // 只有上游 403 kill-switch 显式带 AccountIssue::Suspended 才上报 GooglePlan 独立熔断器。
        let issue = error.account_issue;
        if let (Some(breaker), Some(issue), Some(generation)) = (&self.breaker, issue, generation) {
            let is_cred_issue = issue == gw_core::error::AccountIssue::CredentialInvalid
                || error.kind == UpstreamErrorKind::TokenInvalid;
            let root_stale = expected_root_cred_gen
                .is_some_and(|exp| exp != 0 && self.scheduler.credential_gen(account_id) != Some(exp));
            let at_stale = error.kind == UpstreamErrorKind::TokenInvalid
                && expected_at_gen
                    .is_some_and(|exp| exp != 0 && self.scheduler.at_gen(account_id) != Some(exp));
            // P2-H6：根凭据轮换后的迟到回声既不得误报 CredentialInvalid，也不得误报 Suspended 触发整池熔断；
            // 纯 AT 刷新仅过滤旧 AT 的 TokenInvalid（不丢弃 Suspended）。
            let stale = if is_cred_issue {
                root_stale || at_stale
            } else if issue == gw_core::error::AccountIssue::Suspended {
                root_stale
            } else {
                false
            };
            if stale {
                tracing::info!(
                    account = %account_id,
                    issue = ?issue,
                    expected_root_cred_gen = ?expected_root_cred_gen,
                    current_root_cred_gen = ?self.scheduler.credential_gen(account_id),
                    expected_at_gen = ?expected_at_gen,
                    current_at_gen = ?self.scheduler.at_gen(account_id),
                    "忽略旧凭据/令牌世代的账号异常回声，避免误杀刚续签的新凭据或误触熔断"
                );
                return;
            }
            breaker.note_issue(account_id, issue, generation);
        }
    }

    async fn guarded_chat(
        self: &Arc<Self>,
        req: &ChatRequest,
        ctx: &CallCtx,
    ) -> Result<gw_core::provider::ChatStream, UpstreamError> {
        let Some(breaker) = &self.breaker else {
            return self.provider.chat_ref(req, ctx).await;
        };
        let cred_gen = self.scheduler.credential_gen(&ctx.account.account_id);
        let at_gen = self.scheduler.at_gen(&ctx.account.account_id);
        let invoke = async {
            let generation = breaker.refusal_generation()?;
            Ok::<_, UpstreamError>((generation, self.provider.chat_ref(req, ctx).await))
        };
        let (generation, result) = breaker.run(invoke).await??;
        let mut stream = match result {
            Ok(stream) => stream,
            Err(error) => {
                self.note_account_issue_with_gens(
                    &ctx.account.account_id,
                    &error,
                    Some(generation),
                    cred_gen,
                    at_gen,
                );
                return Err(error);
            }
        };
        let st = self.clone();
        let account_id = ctx.account.account_id.clone();
        let mut cancellation = breaker.subscribe();
        Ok(Box::pin(async_stream::stream! {
            loop {
                let item = match st.breaker.as_ref() {
                    Some(breaker) => match breaker.wait(&mut cancellation, stream.next()).await {
                        Ok(item) => item,
                        Err(error) => {
                            drop(stream);
                            yield Err(error);
                            return;
                        }
                    },
                    None => stream.next().await,
                };
                let Some(item) = item else { break };
                if let Err(error) = &item {
                    st.note_account_issue_with_gens(
                        &account_id,
                        error,
                        Some(generation),
                        cred_gen,
                        at_gen,
                    );
                    if error.account_issue.is_some() {
                        drop(stream);
                        yield item;
                        return;
                    }
                }
                yield item;
            }
        }))
    }
    /// 取该账号的 per-account 刷新锁(单飞:同账号同时只一个刷新;
    /// flush_dirty_extras / 配额回填同表取锁,互斥持久化)。
    fn refresh_lock(&self, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock_for(&self.refresh_locks, account_id)
    }

    /// 刷新任务完成后按当前调度器状态解析 `(account, root_cred_gen, at_gen)` 并校验租约世代未漂移。
    fn resolve_post_refresh_gens(
        &self,
        account_id: &str,
        expected_root_gen: Option<u64>,
    ) -> Result<(Arc<Account>, u64, u64), UpstreamError> {
        let Some((fresh, root_gen, at_gen)) = self.scheduler.account_with_cred_gens(account_id) else {
            return Err(UpstreamError::new(
                UpstreamErrorKind::Other,
                format!("账号 {account_id} 已在刷新期间被移除或解绑"),
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
            .as_collateral_failure());
        };
        if expected_root_gen.is_some_and(|exp| root_gen != exp)
            || (expected_root_gen.is_some()
                && !self.scheduler.is_lease_still_valid(account_id, root_gen))
        {
            return Err(UpstreamError::new(
                UpstreamErrorKind::Other,
                "账号路由或状态在刷新期间已变更，中止旧租约重试",
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
            .as_collateral_failure());
        }
        Ok((fresh, root_gen, at_gen))
    }

    /// 确保账号持有**未过期**的 access_token。
    async fn ensure_credentialed(
        self: &Arc<Self>,
        account: Arc<Account>,
    ) -> Result<Arc<Account>, gw_core::error::UpstreamError> {
        self.ensure_credentialed_with_gens(account, 0, 0)
            .await
            .map(|(a, _, _)| a)
    }

    /// 与 [`Self::ensure_credentialed`] 相同，返回与账号快照匹配的 `root_cred_gen`（向后兼容包装）。
    #[cfg_attr(not(test), allow(dead_code))]
    async fn ensure_credentialed_with_gen(
        self: &Arc<Self>,
        account: Arc<Account>,
        current_gen: u64,
    ) -> Result<(Arc<Account>, u64), gw_core::error::UpstreamError> {
        self.ensure_credentialed_with_gens(account, current_gen, 0)
            .await
            .map(|(a, rg, _)| (a, rg))
    }

    /// 在调用 `refresh_auth` 前检查号池熔断状态（P2-H5）：
    /// 锁等待结束后若熔断器已触发，立即放弃刷新、绝不再向已熔断的上游发请求。
    fn check_breaker_before_refresh(&self) -> Result<(), UpstreamError> {
        if let Some(breaker) = &self.breaker {
            if breaker.blocking_message_peek().is_some() {
                return Err(pool_breaker::paused_error());
            }
        }
        Ok(())
    }

    /// 与 [`Self::ensure_credentialed`] 相同，同时返回 `(account, root_cred_gen, at_gen)`（H3 + P2-H4）。
    /// 走按账号共享的单飞任务（[`refresh_flight`]）：即使调用方断开取消，已发起的刷新与落库仍会完整收尾。
    async fn ensure_credentialed_with_gens(
        self: &Arc<Self>,
        account: Arc<Account>,
        current_root_gen: u64,
        current_at_gen: u64,
    ) -> Result<(Arc<Account>, u64, u64), gw_core::error::UpstreamError> {
        if has_fresh_token(self.provider.as_ref(), &account) {
            return Ok((account, current_root_gen, current_at_gen));
        }
        self.check_breaker_before_refresh()?;
        let expected = (current_root_gen != 0).then_some(current_root_gen);
        let st = Arc::clone(self);
        let account_id = account.account_id.clone();
        let flight = self.refresh_flights.join_or_start(
            self,
            &account_id,
            refresh_flight::FlightKind::Refresh,
            move || async move { st.refresh_locked_for_flight(account, expected).await },
        );
        let _ = refresh_flight::wait_for(flight).await?;
        self.resolve_post_refresh_gens(&account_id, expected)
    }

    /// 强制刷新该账号一次:**无条件**走单飞锁 + 上游 refresh_auth,忽略 token 新鲜度。
    ///
    /// 人工“刷新 token”按钮用——操作者要真正向上游换一次,以验证 refresh_token 可用 /
    /// 轮换 rt 后立即拿到新 access_token。锁内取 scheduler 最新副本作基底(拿当前 rolling
    /// refresh_token、不抹并发 merge 字段),不因 fresh 提前返回。
    /// 该号已有在途刷新时加入它(结果就是一次真实刷新),不再另起一次。
    async fn force_refresh(
        self: &Arc<Self>,
        account: Arc<Account>,
    ) -> Result<Arc<Account>, gw_core::error::UpstreamError> {
        self.force_refresh_with_gens(account)
            .await
            .map(|(a, _, _)| a)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    async fn force_refresh_with_gen(
        self: &Arc<Self>,
        account: Arc<Account>,
    ) -> Result<(Arc<Account>, u64), gw_core::error::UpstreamError> {
        self.force_refresh_with_gens(account)
            .await
            .map(|(a, rg, _)| (a, rg))
    }

    async fn force_refresh_with_gens(
        self: &Arc<Self>,
        account: Arc<Account>,
    ) -> Result<(Arc<Account>, u64, u64), gw_core::error::UpstreamError> {
        self.check_breaker_before_refresh()?;
        let st = Arc::clone(self);
        let account_id = account.account_id.clone();
        let flight = self.refresh_flights.join_or_start(
            self,
            &account_id,
            refresh_flight::FlightKind::Refresh,
            move || async move {
                let lock = st.refresh_lock(&account.account_id);
                let _guard = lock.lock().await;
                st.check_breaker_before_refresh()?;
                let Some(base) = st.scheduler.account(&account.account_id) else {
                    return Err(UpstreamError::new(
                        UpstreamErrorKind::Other,
                        format!("账号 {} 已在刷新期间被移除或解绑", account.account_id),
                    )
                    .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
                    .as_collateral_failure());
                };
                st.do_refresh_and_persist(base, None, true).await
            },
        );
        let _ = refresh_flight::wait_for(flight).await?;
        self.resolve_post_refresh_gens(&account_id, None)
    }

    /// chat 收 403/401 TokenInvalid 后的同号刷新:**仅当** scheduler 现存 access_token 仍是
    /// 这枚被拒 token(并发请求尚未替我刷过)才真打上游;否则直接返回最新副本。
    ///
    /// 走按号共享的单飞任务(见 [`refresh_flight`]):加入的若是别人的普通刷新、结果仍是
    /// 这枚被拒 token(它判 token 还新鲜、没真刷),再起一次自己的。
    async fn refresh_after_rejection(
        self: &Arc<Self>,
        account: Arc<Account>,
        rejected_token: Option<&str>,
    ) -> Result<Arc<Account>, gw_core::error::UpstreamError> {
        self.refresh_after_rejection_with_gens(account, rejected_token, 0)
            .await
            .map(|(a, _, _)| a)
    }

    /// chat 收 403/401 TokenInvalid 后的同号刷新（向后兼容包装）。
    #[cfg_attr(not(test), allow(dead_code))]
    async fn refresh_after_rejection_with_gen(
        self: &Arc<Self>,
        account: Arc<Account>,
        rejected_token: Option<&str>,
    ) -> Result<(Arc<Account>, u64), gw_core::error::UpstreamError> {
        self.refresh_after_rejection_with_gens(account, rejected_token, 0)
            .await
            .map(|(a, rg, _)| (a, rg))
    }

    /// chat 收 403/401 TokenInvalid 后的同号刷新，返回 `(account, root_cred_gen, at_gen)`（H3 + M2 + P2-H4/H5）。
    async fn refresh_after_rejection_with_gens(
        self: &Arc<Self>,
        account: Arc<Account>,
        rejected_token: Option<&str>,
        expected_root_gen: u64,
    ) -> Result<(Arc<Account>, u64, u64), gw_core::error::UpstreamError> {
        self.check_breaker_before_refresh()?;
        let expected = (expected_root_gen != 0).then_some(expected_root_gen);
        let account_id = account.account_id.clone();
        let rejected = rejected_token.map(str::to_owned);
        let first = self
            .rejection_flight(
                account.clone(),
                rejected.clone(),
                expected,
                refresh_flight::FlightKind::Refresh,
            )
            .await;
        let _ = match first {
            // 加入的是别人的普通刷新且它没换 token:第二次只与其它 403 重刷共享,
            // 不会再加入普通刷新(那条只看有效期、可能又原样交回被拒 token)。最多两次。
            Ok(got) if got.extra_str("access_token") == rejected.as_deref() => {
                self.rejection_flight(
                    account,
                    rejected,
                    expected,
                    refresh_flight::FlightKind::RejectionRetry,
                )
                .await?
            }
            other => other?,
        };
        self.resolve_post_refresh_gens(&account_id, expected)
    }

    async fn rejection_flight(
        self: &Arc<Self>,
        account: Arc<Account>,
        rejected: Option<String>,
        expected_root_gen: Option<u64>,
        kind: refresh_flight::FlightKind,
    ) -> Result<Arc<Account>, gw_core::error::UpstreamError> {
        let st = Arc::clone(self);
        let account_id = account.account_id.clone();
        let flight = self
            .refresh_flights
            .join_or_start(self, &account_id, kind, move || async move {
                st.refresh_after_rejection_locked(account, rejected.as_deref(), expected_root_gen)
                    .await
            });
        refresh_flight::wait_for(flight).await
    }

    /// [`Self::refresh_after_rejection_with_gens`] 的锁内主体(在共享刷新任务里运行)。
    async fn refresh_after_rejection_locked(
        &self,
        account: Arc<Account>,
        rejected_token: Option<&str>,
        expected_root_gen: Option<u64>,
    ) -> Result<Arc<Account>, gw_core::error::UpstreamError> {
        let lock = self.refresh_lock(&account.account_id);
        let _guard = lock.lock().await;
        self.check_breaker_before_refresh()?;
        let base = match self.scheduler.account_with_cred_gens(&account.account_id) {
            Some((fresh, fresh_root_gen, _)) => {
                if expected_root_gen.is_some_and(|exp| fresh_root_gen != exp)
                    || (expected_root_gen.is_some()
                        && !self
                            .scheduler
                            .is_lease_still_valid(&account.account_id, fresh_root_gen))
                {
                    return Err(UpstreamError::new(
                        UpstreamErrorKind::Other,
                        "凭据或路由在请求在途期间已被变更或停用，中止旧租约重试",
                    )
                    .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
                    .as_collateral_failure());
                }
                let fresh_at = fresh.extra_str("access_token");
                if fresh_at.map(str::trim).is_some_and(|s| !s.is_empty())
                    && fresh_at != rejected_token
                {
                    return Ok(fresh);
                }
                fresh
            }
            None => {
                return Err(UpstreamError::new(
                    UpstreamErrorKind::Other,
                    format!("账号 {} 已在刷新期间被移除或解绑", account.account_id),
                )
                .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
                .as_collateral_failure());
            }
        };
        let rejection_refresh_cooldown = self.provider.rejection_refresh_cooldown();
        // 仅当账号当前 token 尚未进入过期/提前刷新窗且距上次被拒刷新仍在冷却期内，才跳过上游刷新；
        // 若 JWT exp 已过期（如 Kilo 600s AT 到期），绝不因冷却阻断正常续期而误杀健康号。
        if base
            .extra_str("access_token")
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
            && has_fresh_token(self.provider.as_ref(), &base)
        {
            let cooldown = self.rejection_refresh_at.lock();
            if let Some(t) = cooldown.get(&base.account_id) {
                if t.elapsed() < rejection_refresh_cooldown {
                    tracing::warn!(
                        account = %base.account_id,
                        cooldown_secs = rejection_refresh_cooldown.as_secs(),
                        "被拒刷新冷却中,跳过打上游、用最新 token 重试"
                    );
                    return Ok(base);
                }
            }
        }
        let account_id = base.account_id.clone();
        let out = self.do_refresh_and_persist(base, expected_root_gen, false).await;
        if out.is_ok() {
            self.rejection_refresh_at
                .lock()
                .insert(account_id, std::time::Instant::now());
        }
        out
    }

    /// 单飞锁内刷新:锁内二次检查(他人可能刚刷好)→ 仍需则 refresh_auth → 回写 scheduler（M2 + P2-H4/H5）。
    async fn refresh_locked_for_flight(
        &self,
        account: Arc<Account>,
        expected_root_gen: Option<u64>,
    ) -> Result<Arc<Account>, gw_core::error::UpstreamError> {
        let lock = self.refresh_lock(&account.account_id);
        let _guard = lock.lock().await;
        self.check_breaker_before_refresh()?;
        let base = match self.scheduler.account_with_cred_gens(&account.account_id) {
            Some((fresh, fresh_root_gen, _)) => {
                if expected_root_gen.is_some_and(|exp| exp != 0 && fresh_root_gen != exp)
                    || (expected_root_gen.is_some_and(|exp| exp != 0)
                        && !self
                            .scheduler
                            .is_lease_still_valid(&account.account_id, fresh_root_gen))
                {
                    return Err(UpstreamError::new(
                        UpstreamErrorKind::Other,
                        "账号已在等待刷新期间被解绑、停用或变更凭据/路由",
                    )
                    .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
                    .as_collateral_failure());
                }
                if has_fresh_token(self.provider.as_ref(), &fresh) {
                    return Ok(fresh);
                }
                fresh
            }
            None => {
                return Err(UpstreamError::new(
                    UpstreamErrorKind::Other,
                    format!("账号 {} 已在刷新期间被移除或解绑", account.account_id),
                )
                .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
                .as_collateral_failure());
            }
        };
        self.do_refresh_and_persist(base, expected_root_gen, false).await
    }

    /// 刷新 + 回写 + 持久化的共享尾段(`refresh_locked_for_flight` / `force_refresh` / `refresh_after_rejection` 复用)。
    ///
    /// 调用方必须**已持有**该账号的 per-account 刷新锁,并已选定 `base`(scheduler 最新副本)。
    async fn do_refresh_and_persist(
        &self,
        base: Arc<Account>,
        expected_root_gen: Option<u64>,
        forced: bool,
    ) -> Result<Arc<Account>, gw_core::error::UpstreamError> {
        if matches!(self.provider.family(), "codex" | "kilo")
            && (base.disabled
                || self
                    .scheduler
                    .is_codex_invalid_refresh_token_latched(&base.account_id))
        {
            // Round 4 P0-1 / P1-2：归类为未提交的连带故障（而非 BadRequest），
            // 确保并发同号用户请求安全切号而不是向客户端返回 HTTP 400 黑洞。
            return Err(UpstreamError::new(
                UpstreamErrorKind::Other,
                format!(
                    "{} 账号 `{}` 当前已禁用、代理隔离或 refresh_token 处于永久失效锁存态，禁止发起上游 token 刷新",
                    self.provider.family(),
                    base.account_id
                ),
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
            .as_collateral_failure());
        }
        let cred_gen = self.scheduler.credential_gen(&base.account_id);
        let at_gen = self.scheduler.at_gen(&base.account_id);
        let generation = self
            .breaker
            .as_ref()
            .map(|breaker| breaker.refusal_generation())
            .transpose()?;
        let refreshed = match if forced {
            self.provider.refresh_auth_forced(&base).await
        } else {
            self.provider.refresh_auth(&base).await
        } {
            Ok(a) => Arc::new(a),
            Err(e) => {
                self.note_account_issue_with_gens(&base.account_id, &e, generation, cred_gen, at_gen);
                flush_provider_guard_block_notifications(self);
                // P0-1 修复：Codex / Kilo 的 `400 invalid_grant` 会带 `account_issue = CredentialInvalid`，
                // 必须在 `e.account_issue.is_some()` 早退之前先持久化 `rt_dead_fp` 锁存，
                // 否则重启或翻开 disabled 后死 RT 会失锁重撞 UTS。
                if matches!(self.provider.family(), "codex" | "kilo")
                    && e.kind == gw_core::error::UpstreamErrorKind::TokenInvalid
                {
                    if let Some(rt) = base
                        .extra_str("refresh_token")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.persist_codex_dead_rt_fp_locked(
                            &base.account_id,
                            rt,
                            cred_gen,
                            at_gen,
                            "RT 永久失效锁存",
                        );
                    }
                    return Err(e);
                }
                if e.account_issue.is_some() {
                    return Err(e);
                }
                // 孪生号自愈(2026-09-07):复制号( extra.twin_of → 源号 )与源号共享
                // 上游账号、各自持一条 token 链。源号先轮换后,复制号手里的旧 RT 过
                // 宽限期失效(cursor 实测:旧 RT 只在短时 leeway 内可用)。此时别直接
                // 判死 —— 若源号当前 RT 与本地不同(源号已轮换),借源号的链头重刷
                // 一次;源号也救不回才按原错误上抛(真封禁不受此机制影响)。
                if e.kind != gw_core::error::UpstreamErrorKind::TokenInvalid {
                    return Err(e);
                }
                match self.twin_resync(&base) {
                    Some((src, tw)) => match self.provider.refresh_auth(&tw).await {
                        Ok(a) => {
                            tracing::warn!(
                                account = %base.account_id,
                                twin_of = %src,
                                "孪生号本地 RT 已失效,借源号链头刷新成功(自愈)"
                            );
                            Arc::new(a)
                        }
                        Err(e2) => {
                            tracing::warn!(account = %base.account_id,
                                "孪生自愈失败(源号链头也刷不动): {e2}");
                            return Err(e); // 维持原判:永久失效
                        }
                    },
                    None => return Err(e),
                }
            }
        };

        let id = &base.account_id;
        let mut delta = refreshed_extra_delta(&base, &refreshed)?;
        // Codex 刷新只增量回写 5 个 token/刷新时间字段，绝不用旧快照覆盖 codex_client_version / codex_* 身份字段。
        if self.provider.family() == "codex" {
            const CODEX_TOKEN_KEYS: [&str; 5] = [
                "access_token",
                "refresh_token",
                "id_token",
                "expires_at",
                "last_refresh",
            ];
            delta.retain(|k, _| CODEX_TOKEN_KEYS.contains(&k.as_str()));
        }
        tracing::info!(
            account = %id,
            rt_changed = delta.contains_key(REFRESH_TOKEN_KEY),
            "凭证刷新成功"
        );
        let (local_conflict, root_drifted_before_write) = self
            .scheduler
            .queue_extra_for_credentials_checked(&base, delta, expected_root_gen);
        let db_outcome = if local_conflict {
            scheduler::AckExtraOutcome::default()
        } else {
            persist_pending_extra_with_prefix_outcome(
                &self.scheduler,
                self.store.as_deref(),
                id,
                "认证刷新",
                self.extra_write_prefix,
            )
        };
        if db_outcome.root_cred_changed {
            self.provider.clear_account_protocol_guard(id);
        }
        if local_conflict || db_outcome.conflict_or_rotated {
            self.quota_cache.lock().remove(id);
            self.rejection_refresh_at.lock().remove(id);
            // Round2 P0-1：通过统一串行锁从 scheduler 权威快照回推 CodexProvider/KiloProvider，防止并发乱序回滚或误退役健康号。
            self.sync_codex_provider_from_scheduler();
            self.sync_kilo_provider_from_scheduler();
            return Err(UpstreamError::new(
                UpstreamErrorKind::Other,
                "凭据在刷新期间已变更，中止旧租约重试",
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
            .as_collateral_failure());
        }
        // Round2 P0-1：刷新成功提交 scheduler 后立即串行同步 CodexProvider/KiloProvider，替代原 refresh_auth_with_mode 的抢跑修改。
        self.sync_codex_provider_from_scheduler();
        self.sync_kilo_provider_from_scheduler();
        // P2-H4：即使主凭据未冲突（新 RT/AT 已安全落盘），若刷新在途期间管理员改了出口代理/启停状态
        // 导致 `root_cred_gen` 在写入前就已偏离旧租约，仍必须中止旧租约，防止旧租约沿用新路由发请求。
        if root_drifted_before_write {
            return Err(UpstreamError::new(
                UpstreamErrorKind::Other,
                "账号路由或状态在刷新期间已变更，中止旧租约重试",
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
            .as_collateral_failure());
        }
        self.scheduler.account(id).ok_or_else(|| {
            UpstreamError::new(
                UpstreamErrorKind::Other,
                format!("账号 {id} 已在刷新期间被移除或解绑"),
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
            .as_collateral_failure()
        })
    }

    /// 孪生自愈的取链动作:`extra.twin_of` 指向的源号当前 refresh_token 与本号不同
    /// (源号已轮换)时,返回(源号 ID, 换了源号 token 链的本号候选副本)。
    /// 源号不存在/无 RT/与本号同一代 → None(没有可借的新链)。
    fn twin_resync(&self, base: &Arc<Account>) -> Option<(String, Arc<Account>)> {
        let src_id = base.extra_str("twin_of")?.to_string();
        if src_id == base.account_id {
            return None; // 防自指
        }
        let store = self.store.as_ref()?;
        let src = match store.get_account(&src_id) {
            Ok(Some(r)) => r,
            _ => return None,
        };
        let src_extra: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&src.extra).unwrap_or_default();
        let rt_of = |e: &serde_json::Map<String, serde_json::Value>| {
            e.get("refresh_token")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let src_rt = rt_of(&src_extra)?;
        let my_rt = base.extra_str("refresh_token").unwrap_or("");
        if src_rt == my_rt {
            return None; // 同一代链,借了也白借
        }
        let mut cand = (**base).clone();
        for k in ["refresh_token", "access_token", "expires_at"] {
            if let Some(v) = src_extra.get(k) {
                cand.extra.insert(k.to_string(), v.clone());
            }
        }
        Some((src_id, Arc::new(cand)))
    }

    /// `/health` 用:只读账号配额缓存(可能旧 / None),**不触发上游调用**。
    ///
    /// 上游配额(Kiro getUsageLimits 等)只由后台 sweep 按活跃度查(见 `sweep_stale_quotas`)。
    /// 以前这里缓存超 60 秒就后台查一次,而 router 高频轮询 /health → 全部号(含停用号)全天候被查
    /// 额度、每小时刷新一次令牌(2026-12-12 排查「没人用的号也掉模型」时发现)。
    /// 例外:配额是本地廉价读的 provider(`quota_is_local`,如 dario 从流量捕获的内存快照、
    /// google-plan 本地 7 天授权倒计时)照旧每次后台刷新,让刚捕获的快照尽快上面板;本地刷新不打上游。
    fn quota_cached_or_refresh(self: &Arc<Self>, account_id: &str) -> Option<AccountQuota> {
        if self.provider.quota_is_local() {
            self.spawn_quota_refresh(account_id.to_string());
        }
        let cached = self
            .quota_cache
            .lock()
            .get(account_id)
            .cloned()
            .and_then(|(q, _)| q);
        let live = self.provider.cached_account_quota(account_id);
        merge_cached_and_live_quota(cached, live)
    }

    /// 后台刷新某账号配额(去重:同账号同时只一个在途)。无 tokio 上下文则跳过。
    fn spawn_quota_refresh(self: &Arc<Self>, account_id: String) {
        if !self.quota_inflight.lock().insert(account_id.clone()) {
            return; // 已有刷新在途。
        }
        if tokio::runtime::Handle::try_current().is_err() {
            self.quota_inflight.lock().remove(&account_id);
            return;
        }
        let st = self.clone();
        tokio::spawn(async move {
            st.refresh_quota_once(&account_id).await;
            st.quota_inflight.lock().remove(&account_id);
        });
    }

    /// 实际查一次配额并写缓存:抢并发 permit → 确保 token 有效(可能刷新,安全)→
    /// provider.account_quota。**无论成功失败都写"尝试时刻"**(失败写 None),让 TTL 同样
    /// 节流失败重试。只读 getUsageLimits + 刷新,绝不发 chat(见 no-chat-test-on-real-accounts)。
    async fn refresh_quota_once(self: &Arc<Self>, account_id: &str) {
        let _permit = match self.quota_sem.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => return, // 信号量被关闭(停机),放弃。
        };
        if self.provider.quota_is_passive() {
            self.refresh_quota_passive(account_id).await;
            return;
        }
        let started = std::time::Instant::now();
        // 开始时记下 worker 配额缓存代际:期间该号用过重置卡,这份结果就不写缓存(见 account_ops)。
        let epoch = account_ops::quota_epoch(account_id);
        let result = self.try_fetch_quota(account_id).await;
        if let Ok(Some(q)) = &result {
            if !matches!(self.provider.family(), "google-plan" | "kilo") && quota_has_headroom(q) {
                self.scheduler.lift_quota_window(account_id, started);
            }
        }
        if let Ok(Some(q)) = &result {
            self.note_quota_title(account_id, q).await;
        }
        let value = match result {
            Ok(q) => {
                if q.is_some() {
                    quota_warm_backoff_clear(account_id);
                }
                q
            }
            Err(e) => {
                quota_warm_backoff_note_err(account_id);
                tracing::debug!(account = %account_id, "配额查询失败(节流后重试): {e}");
                None
            }
        };
        // 写时刻(成功 Some / 失败或无 None),fresh 判定据此节流。代际变了(期间用过卡)不写。
        account_ops::store_worker_quota_if_current(self, account_id, epoch, value);
    }

    /// 被动额度读取(provider 声明 [`Provider::quota_is_passive`],如 agy):只读 provider 手里
    /// 已有的快照,不刷新凭据、不拉起进程、不打上游。
    ///
    /// 解除额度冷却用快照的**上游查询时刻**作 `observed_at`:快照早于冷却开始就不解除
    /// (旧快照里的「还有余量」不能把刚用满的号放出来)。
    async fn refresh_quota_passive(self: &Arc<Self>, account_id: &str) {
        let epoch = account_ops::quota_epoch(account_id);
        let Some(account) = self.scheduler.account(account_id) else {
            account_ops::store_worker_quota_if_current(self, account_id, epoch, None);
            return;
        };
        if self.provider.family() == "agy" && is_agy_channel_disabled_for_3p(&account) {
            return;
        }
        let snap = self.provider.passive_account_quota(&account).await;
        self.apply_quota_snapshot(account_id, epoch, snap).await;
    }

    /// 被动读取与定时刷新共用:快照有余量且**上游查询时刻**晚于额度冷却开始才解除冷却,
    /// 回填档位,写 worker 额度缓存(代际变了不写)。
    async fn apply_quota_snapshot(
        &self,
        account_id: &str,
        epoch: u64,
        snap: Option<gw_core::provider::QuotaSnapshot>,
    ) {
        if let Some(s) = &snap {
            if !matches!(self.provider.family(), "google-plan" | "kilo") && quota_has_headroom(&s.quota) {
                if let Some(observed) = instant_from_system_time(s.observed_at) {
                    self.scheduler.lift_quota_window(account_id, observed);
                }
            }
            self.note_quota_title(account_id, &s.quota).await;
        }
        account_ops::store_worker_quota_if_current(self, account_id, epoch, snap.map(|s| s.quota));
    }

    /// 额度结果里带的档位:回填 `subscription_title`,并在付费档掉成 FREE 时记号池熔断事件。
    ///
    /// 顺手回填订阅档位:getUsageLimits 的 subscriptionTitle 是模型能力过滤
    /// (FREE 不给 opus)的数据源——只导了 rt 的账号缺 subscription_title,
    /// 首次配额查询后在此收敛。
    async fn note_quota_title(&self, account_id: &str, q: &AccountQuota) {
        // **优先 `plan_tier`,`currency` 只是兜底**。历史实现只看 currency,而那是个
        // 展示标签:kiro 恰好把档位名放在那里,cursor 写死 `"USD"` —— 于是每个 cursor
        // 号的 `subscription_title` 都被填成 `"USD"`,档位永远看不出来,而且因为
        // `warm_subscription_titles` 只补「缺这个字段」的号,填错一次就再也不复查
        // (详见 `AccountQuota::plan_tier` 的文档)。kiro 侧 plan_tier 为 None,
        // 走 currency 分支,行为逐字节不变。
        let Some(title) = q.plan_tier.as_ref().or(q.currency.as_ref()) else {
            return;
        };
        // 号池熔断:付费档掉成 FREE 也算一次「出事」(用户口径:掉 FREE 也算封号)。
        // 只在跑 Kiro 号池的 worker 上生效(`pool_breaker::enabled`)。
        let previous = self
            .scheduler
            .account(account_id)
            .and_then(|a| a.extra_str("subscription_title").map(str::to_string));
        if previous.as_deref().is_some_and(pool_breaker::is_paid_title)
            && pool_breaker::is_free_title(title)
            && self.scheduler.is_in_service(account_id)
        {
            tracing::warn!(account = %account_id, from = ?previous, to = %title, "账号档位掉成 FREE");
            pool_breaker::note(account_id, pool_breaker::EventKind::Downgraded);
        }
        self.backfill_subscription_title(account_id, title).await;
    }

    /// 配额发现字段与认证刷新共用账号锁和待写增量入口。
    ///
    /// **只写档位,不碰组内优先级**(2026-10-28)。此前这里会按档位自动归位成员边
    /// (POWER → 0,其余 → 100),把个人 POWER 号抬进高层后 40 分钟封了 2 个,运维手改
    /// 回 100 又被下一轮配额轮询改回 0。优先级是业务决定,一律由运维(人工或管理接口)设定。
    async fn backfill_subscription_title(&self, account_id: &str, title: &str) {
        self.persist_extra_field(
            account_id,
            "subscription_title",
            serde_json::Value::String(title.to_string()),
            "订阅档位(模型过滤数据源)",
        )
        .await;
    }

    /// 单字段发现结果进入待写增量；成功只确认本次写出的版本。
    /// 串行将 `scheduler` 当前权威账号快照推送给 `CodexProvider::sync_accounts`（过滤 `!disabled`）。
    /// 解决 Round2 P0-1：全局序列化所有 `provider.sync_accounts` 调用，彻底消除并发刷新冲突回推与
    /// `sync_accounts_from_db` 乱序执行导致新启用健康号被误写退役墓碑 30s 或正常 RT 轮换被回滚的竞态。
    fn sync_codex_provider_from_scheduler(&self) {
        if self.provider.family() != "codex" {
            return;
        }
        self.scheduler.with_provider_sync_lock(|| {
            let enabled: Vec<Arc<Account>> = self
                .scheduler
                .accounts_snapshot()
                .into_iter()
                .filter(|a| !a.disabled)
                .collect();
            self.provider.sync_accounts(&enabled);
        });
    }

    /// 串行将 `scheduler` 当前权威账号快照推送给 `KiloProvider::sync_accounts`。
    /// 复用 `with_provider_sync_lock` 全局序列化所有回推路径，杜绝并发刷新冲突回推与
    /// `sync_accounts_from_db` 乱序执行导致新入池健康 Kilo 账号被误写退役墓碑或代理回滚 30s。
    fn sync_kilo_provider_from_scheduler(&self) {
        if self.provider.family() != "kilo" {
            return;
        }
        self.scheduler.with_provider_sync_lock(|| {
            let snap = self.scheduler.accounts_snapshot();
            self.provider.sync_accounts(&snap);
        });
    }

    /// 统一异步触发不可刷新 402/403（`deactivated_workspace` / `account_deactivated`）Codex 账号的 `rt_dead_fp`
    /// 持久化：自动登记 `pending_writes` 供优雅停机排空，并携带失败时的 `(expected_root_gen, expected_at_gen)`
    /// 防止迟到任务反写覆盖 `POST /accounts/{id}/reset?force=true` 或并发凭据轮换。
    pub(super) fn spawn_persist_codex_dead_rt_fp(
        st: &Arc<Self>,
        account: &Account,
        error: &UpstreamError,
        expected_root_gen: Option<u64>,
        expected_at_gen: Option<u64>,
    ) {
        if !matches!(st.provider.family(), "codex" | "kilo")
            || error.kind != UpstreamErrorKind::TokenInvalid
            || !error.non_refreshable
        {
            return;
        }
        let Some(rt) = account
            .extra_str("refresh_token")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
        else {
            return;
        };
        let pw_guard = st.pending_writes.enter();
        let st_persist = Arc::clone(st);
        let id_persist = account.account_id.clone();
        tokio::spawn(async move {
            let _pw_guard = pw_guard;
            st_persist
                .persist_codex_dead_rt_fp_if_current(
                    &id_persist,
                    &rt,
                    expected_root_gen,
                    expected_at_gen,
                )
                .await;
        });
    }

    /// 若当前账号的凭据世代未漂移且 `refresh_token` 仍与触发永久失效时的 `dead_rt` 一致，
    /// 则在 per-account 刷新锁内经凭据链 CAS（`requires_credentials=true`）落盘 `rt_dead_fp`。
    pub(super) async fn persist_codex_dead_rt_fp_if_current(
        &self,
        account_id: &str,
        dead_rt: &str,
        expected_root_gen: Option<u64>,
        expected_at_gen: Option<u64>,
    ) {
        let lock = self.refresh_lock(account_id);
        let _guard = lock.lock().await;
        self.persist_codex_dead_rt_fp_locked(
            account_id,
            dead_rt,
            expected_root_gen,
            expected_at_gen,
            "Codex 账号永久停用锁存",
        );
    }

    /// 调用方**已持有** per-account `refresh_lock` 时，按世代 + RT 一致性 + 凭据链 CAS 落盘 `rt_dead_fp`：
    /// - `expected_root_gen` / `expected_at_gen` 任一漂移（含 `reset?force=true` 或凭据换绑）即立即放弃；
    /// - 通过 `queue_extra_for_credentials_checked_outcome`（`requires_credentials = true`）保证 SQLite
    ///   事务级 CAS 绝不把旧 RT 指纹污染写入已并发换绑的新账号。
    fn persist_codex_dead_rt_fp_locked(
        &self,
        account_id: &str,
        dead_rt: &str,
        expected_root_gen: Option<u64>,
        expected_at_gen: Option<u64>,
        what: &str,
    ) {
        let dead_fp = rt_fingerprint(dead_rt);
        if !self.scheduler.queue_codex_dead_rt_fp_checked(
            account_id,
            dead_rt,
            &dead_fp,
            expected_root_gen,
            expected_at_gen,
        ) {
            return;
        }
        let outcome = persist_pending_extra_with_prefix_outcome(
            &self.scheduler,
            self.store.as_deref(),
            account_id,
            what,
            self.extra_write_prefix,
        );
        if outcome.root_cred_changed {
            self.provider.clear_account_protocol_guard(account_id);
        }
        if outcome.conflict_or_rotated {
            self.quota_cache.lock().remove(account_id);
            self.rejection_refresh_at.lock().remove(account_id);
            self.sync_codex_provider_from_scheduler();
            self.sync_kilo_provider_from_scheduler();
        }
    }

    async fn persist_extra_field(
        &self,
        account_id: &str,
        key: &str,
        value: serde_json::Value,
        what: &str,
    ) {
        let lock = self.refresh_lock(account_id);
        let _guard = lock.lock().await;
        self.persist_extra_field_locked(account_id, key, value, what);
    }

    /// Round 5 P1-1：`reset_account?force=true` 在持有 per-account `refresh_lock` 下按凭据 CAS 清理 `rt_dead_fp`
    /// 并显式区分成功/并发换绑冲突/账号不存在/DB 落库失败（失败时回滚内存清除并保持死 RT 锁存）。
    pub(super) fn clear_codex_dead_rt_fp_locked(&self, account_id: &str) -> ClearDeadRtOutcome {
        let Some(base) = self.scheduler.account(account_id) else {
            return ClearDeadRtOutcome::NotFound;
        };
        let Some(prev_dead_val) = base.extra.get(RT_DEAD_FP_KEY).cloned() else {
            return ClearDeadRtOutcome::Cleared;
        };
        if self.scheduler.queue_extra_for_credentials(
            &base,
            [(RT_DEAD_FP_KEY.to_owned(), serde_json::Value::Null)].into(),
        ) {
            return ClearDeadRtOutcome::CredentialConflict;
        }
        let changes = self.scheduler.pending_extra(account_id);
        if changes.is_empty() {
            return if self
                .scheduler
                .account(account_id)
                .is_some_and(|a| a.extra.contains_key(RT_DEAD_FP_KEY))
            {
                ClearDeadRtOutcome::CredentialConflict
            } else {
                ClearDeadRtOutcome::Cleared
            };
        }
        let Some(store) = self.store.as_deref() else {
            if let Some(account) = self.scheduler.account(account_id) {
                let conflict = self
                    .scheduler
                    .acknowledge_extra(account_id, &changes, &account.extra);
                if conflict
                    || self
                        .scheduler
                        .account(account_id)
                        .is_some_and(|a| a.extra.contains_key(RT_DEAD_FP_KEY))
                {
                    return ClearDeadRtOutcome::CredentialConflict;
                }
            }
            self.sync_codex_provider_from_scheduler();
            self.sync_kilo_provider_from_scheduler();
            return ClearDeadRtOutcome::Cleared;
        };
        let db_changes = match self.extra_write_prefix {
            Some(pfx) => prefix_extra_changes(&changes, pfx),
            None => filter_unmodified_google_plan_keys(&changes),
        };
        if db_changes.is_empty() {
            if let Some(account) = self.scheduler.account(account_id) {
                let conflict = self
                    .scheduler
                    .acknowledge_extra(account_id, &changes, &account.extra);
                if conflict {
                    return ClearDeadRtOutcome::CredentialConflict;
                }
            }
            self.sync_codex_provider_from_scheduler();
            self.sync_kilo_provider_from_scheduler();
            return ClearDeadRtOutcome::Cleared;
        }
        match store.apply_account_extra_changes(account_id, &db_changes) {
            Ok(Some(actual)) => {
                let ack = match self.extra_write_prefix {
                    Some(pfx) => {
                        let ack_actual = unprefix_extra_map(&actual, pfx);
                        self.scheduler
                            .acknowledge_extra_outcome(account_id, &changes, &ack_actual)
                    }
                    None => self
                        .scheduler
                        .acknowledge_extra_outcome(account_id, &db_changes, &actual),
                };
                if ack.root_cred_changed {
                    self.provider.clear_account_protocol_guard(account_id);
                }
                if ack.conflict_or_rotated
                    || self
                        .scheduler
                        .account(account_id)
                        .is_some_and(|a| a.extra.contains_key(RT_DEAD_FP_KEY))
                {
                    self.quota_cache.lock().remove(account_id);
                    self.rejection_refresh_at.lock().remove(account_id);
                    self.sync_codex_provider_from_scheduler();
                    self.sync_kilo_provider_from_scheduler();
                    ClearDeadRtOutcome::CredentialConflict
                } else {
                    self.sync_codex_provider_from_scheduler();
                    self.sync_kilo_provider_from_scheduler();
                    ClearDeadRtOutcome::Cleared
                }
            }
            Ok(None) => {
                self.scheduler
                    .rollback_codex_dead_rt_clear(account_id, &prev_dead_val, &changes);
                ClearDeadRtOutcome::NotFound
            }
            Err(e) => {
                tracing::warn!(
                    account = %account_id,
                    "强制重置清理 dead RT 锁存落库失败，已回滚内存清除: {e}"
                );
                self.scheduler
                    .rollback_codex_dead_rt_clear(account_id, &prev_dead_val, &changes);
                ClearDeadRtOutcome::PersistFailed(e.to_string())
            }
        }
    }

    /// 调用方**已持有** per-account `refresh_lock` 时写入并持久化单个 extra 字段（避免 Tokio `Mutex` 同任务重入死锁）。
    pub(super) fn persist_extra_field_locked(
        &self,
        account_id: &str,
        key: &str,
        value: serde_json::Value,
        what: &str,
    ) {
        let Some(base) = self.scheduler.account(account_id) else { return };
        self.scheduler.queue_extra(&base, [(key.to_string(), value)].into());
        let outcome = persist_pending_extra_with_prefix_outcome(
            &self.scheduler,
            self.store.as_deref(),
            account_id,
            what,
            self.extra_write_prefix,
        );
        if outcome.root_cred_changed {
            self.provider.clear_account_protocol_guard(account_id);
        }
        if outcome.conflict_or_rotated {
            self.quota_cache.lock().remove(account_id);
            self.rejection_refresh_at.lock().remove(account_id);
            self.sync_codex_provider_from_scheduler();
            self.sync_kilo_provider_from_scheduler();
        }
    }

    /// 确保企业/IdC 账号带 profileArn:缺失则 `ListAvailableProfiles` 发现并持久化,
    /// 返回带 profileArn 的更新副本(chat / 配额本次即用)。发现失败不阻断——让后续
    /// 上游 400「profileArn is required」自然报错(BadRequest,不惩罚账号)。
    /// social/builderid(固定兜底)与已有显式值的账号直接短路返回,无网络调用。
    async fn ensure_profile_arn(&self, account: Arc<Account>) -> Arc<Account> {
        // API Key 凭据不需要 profileArn:由 provider 自己的 discover_profile_arn 短路
        // (KiroProvider 对 ksk_ 直接回 Ok(None),不发 ListAvailableProfiles)。
        if account
            .extra_str("profile_arn")
            .is_some_and(|s| !s.trim().is_empty())
        {
            return account; // 已有显式值(含上次发现后持久化的)。
        }
        match self.provider.discover_profile_arn(&account).await {
            Ok(Some(arn)) => {
                self.persist_discovered_profile(&account, &arn, "profileArn 发现").await;
                // 取回带新 profile_arn 的副本供本次请求使用。
                self.scheduler.account(&account.account_id).unwrap_or(account)
            }
            Ok(None) => account, // 固定兜底或无可用 profile,按原样(headers 兜底处理)。
            Err(e) => {
                tracing::debug!(account = %account.account_id,
                    "ListAvailableProfiles 发现失败(不阻断): {e}");
                account
            }
        }
    }

    /// 预热订阅档位:对缺 `subscription_title` 的账号后台拉一次配额(getUsageLimits
    /// 只读,安全;**quick 例外**:它的 account_quota 是记忆复查,会关记忆开关/清空条目)。它是模型能力过滤的数据源——不预热的话,只导了 rt 的 FREE 号在
    /// 冷启动期间会被「未知放行」接 opus 然后 403(审查②R Architect#3)。
    /// 受 quota_sem(并发 3)+ TTL 节流,账号多也不会打爆;完整导入(KiroManager)
    /// 的账号自带该字段,不产生任何调用。
    fn warm_subscription_titles(self: &Arc<Self>) {
        // 被动额度 provider（如 agy / codex）不在启动或同步瞬间批扫上游配额，
        // 避免冷启动群控风暴与 402/死号循环刷 RT。
        if self.provider.quota_is_passive() {
            return;
        }
        let now = std::time::Instant::now();
        for snap in self.scheduler.status_snapshot() {
            // 跳过禁用与冷却中的账号，避免对死号/异常号连刷（启用后首轮 sweep 会补）。
            if snap.disabled || quota_warm_in_backoff(&snap.account_id, now) {
                continue;
            }
            let Some(acc) = self.scheduler.account(&snap.account_id) else { continue };
            // AGY 已关闭或纯 3P 账号绝不跑 AGY 预热探测。
            if self.provider.family() == "agy" && is_agy_channel_disabled_for_3p(&acc) {
                continue;
            }
            if acc.extra_str("subscription_title").is_none() {
                self.spawn_quota_refresh(snap.account_id);
            }
        }
    }

    /// Phase 3.3：判定双轨（已绑定 3P）AGY 账号近期（6 小时内）是否有真实流量或守护进程活跃记录。
    /// 仅当 `agy_lazy_quota_probe == true` 且该账号显式绑定了 3P（`has_google_plan_binding`）时生效；
    /// 纯 AGY 账号永远不受此开关影响，照常走上游既有被动/定时配额调度。
    fn agy_account_recently_active(&self, account: &Account, now_u: i64) -> bool {
        const AGY_LAZY_ACTIVITY_WINDOW_SECS: i64 = 6 * 3600;
        if self.provider.daemon_last_activity_at(account).is_some_and(|ts| {
            ts > 0 && now_u.saturating_sub(ts) <= AGY_LAZY_ACTIVITY_WINDOW_SECS
        }) {
            return true;
        }
        self.scheduler.last_selected_within(
            &account.account_id,
            std::time::Duration::from_secs(AGY_LAZY_ACTIVITY_WINDOW_SECS as u64),
        )
    }

    /// 判定 AGY 账号是否应跳过后台配额轮询（供 `sweep_stale_quotas` 与 `quota_refresh` 复用）：
    /// - 显式关闭 AGY 通道（如纯 3P 账号 `is_agy_channel_disabled`）一律跳过；
    /// - 开启 `agy_lazy_quota_probe`（默认 `false`）时，仅对已绑定 3P（`has_google_plan_binding`）且
    ///   近 6 小时无真实流量/守护进程活跃的双轨号跳过后台轮询；纯 AGY 账号永远不受影响。
    pub(super) fn should_skip_agy_background_quota(&self, account: &Account, now_u: i64) -> bool {
        if self.provider.family() != "agy" {
            return false;
        }
        if is_agy_channel_disabled_for_3p(account) {
            return true;
        }
        gw_core::account::has_google_plan_binding(account)
            && self.scheduler.google_plan_config().agy_lazy_quota_probe
            && !self.agy_account_recently_active(account, now_u)
    }
    /// 后台配额轮询的单轮(在轮询任务内**顺序内联**执行,不再 per-account spawn——避免上万
    /// 账号周期性创建上万个仅挂在 semaphore 上的 task,对抗审查 Architect#1)。
    ///
    /// 这是上游配额的**唯一**周期性来源(`/health` 只读缓存,见 `quota_cached_or_refresh`),按活跃度分档
    /// (只读 getUsageLimits;**例外 quick**:它的 account_quota 是记忆复查,可能关记忆开关、清空记忆条目):
    /// - 未停用的号:近 [`QUOTA_ACTIVE_WINDOW_SECS`] 起跑过 → 每 [`QUOTA_POLL_MIN_SECS`] 查一次;
    ///   闲置号 → 每 [`QUOTA_IDLE_POLL_SECS`] 查一次;从没查过 → 查一次。
    /// - 额度窗口冷却中的号(`quota_window`):按活跃号查,查到有余量就提前解除冷却。
    /// - 其余停用号(人工隔离 / invalid_refresh_token / 配置禁用…):**不查额度**,只在距上次换票超过
    ///   [`RT_KEEPALIVE_SECS`] 时刷新一次令牌保活 RT,每轮最多 [`RT_KEEPALIVE_PER_SWEEP`] 个。
    /// - 被动额度的 provider(agy,`quota_is_passive`):只读本地快照不打上游,未停用号与额度冷却中的号
    ///   每 [`QUOTA_POLL_MIN_SECS`] 读一次,其余停用号跳过,不做 RT 保活。
    /// - 与手动查询经 `quota_inflight` 去重(同账号同时只一个在途);顺序处理,`quota_sem` 护并发。
    async fn sweep_stale_quotas(self: &Arc<Self>) {
        let now = std::time::Instant::now();
        let now_unix = now_unix();
        // 被动读额度(agy 等,`quota_is_passive`)不打上游、不刷凭据:未停用号按活跃号间隔照读
        // (读的是本地快照,无需按闲置分档),停用号除额度冷却外直接跳过,不做 RT 保活。
        let passive = self.provider.quota_is_passive();
        let mut due: Vec<String> = Vec::new();
        let mut keepalive: Vec<Arc<Account>> = Vec::new();
        for s in self.scheduler.status_snapshot() {
            if self
                .scheduler
                .account(&s.account_id)
                .is_some_and(|acc| self.should_skip_agy_background_quota(&acc, now_unix))
            {
                continue;
            }
            let age = self
                .quota_cache
                .lock()
                .get(&s.account_id)
                .map(|(_, at)| now.duration_since(*at));
            if s.disabled {
                // 额度窗口冷却中的号要靠查额度提前解除(刚在用的活跃号),按活跃号查。
                if s.reason == "quota_window" {
                    if age.is_none_or(|a| a.as_secs() >= QUOTA_POLL_MIN_SECS) {
                        due.push(s.account_id);
                    }
                    continue;
                }
                // 其余停用号:不查额度,只做低频 RT 保活(被动额度 provider 及禁用/隔离态 Kilo 号不保活，避免已停用/402 账号静默撞 UTS)。
                if !passive
                    && self.provider.family() != "kilo"
                    && keepalive.len() < RT_KEEPALIVE_PER_SWEEP
                    && rt_keepalive_backoff_over(RT_KEEPALIVE_TRIED.lock().get(&s.account_id).copied(), now)
                {
                    if let Some(acc) = self.scheduler.account(&s.account_id) {
                        let exp = acc.extra.get("expires_at").and_then(parse_expires_at_unix);
                        let dead = rt_marked_dead(acc.extra_str(RT_DEAD_FP_KEY), acc.extra_str("refresh_token"));
                        if !self.provider.refresh_exempt(&acc) && !dead && rt_keepalive_due(exp, now_unix) {
                            RT_KEEPALIVE_TRIED.lock().insert(s.account_id.clone(), now);
                            keepalive.push(acc);
                        }
                    }
                }
                continue;
            }
            let poll = if passive {
                age.is_none_or(|a| a.as_secs() >= QUOTA_POLL_MIN_SECS)
            } else {
                quota_poll_due(s.idle_secs, age)
            };
            if poll {
                due.push(s.account_id);
            }
        }
        for id in due {
            // 与 /health 触发去重:已在途则跳过,否则同账号并发两次 getUsageLimits。
            if !self.quota_inflight.lock().insert(id.clone()) {
                continue;
            }
            self.refresh_quota_once(&id).await;
            self.quota_inflight.lock().remove(&id);
        }
        for acc in keepalive {
            let id = acc.account_id.clone();
            let rt = acc.extra_str("refresh_token").unwrap_or("").to_string();
            match self.force_refresh(acc).await {
                Ok(_) => tracing::info!(account = %id, "停用号 RT 保活刷新成功"),
                Err(e) if e.kind == UpstreamErrorKind::TokenInvalid && !rt.is_empty() => {
                    // RT 已死:记下指纹,这条 RT 以后不再刷新(换了新 RT 自动恢复)。
                    tracing::warn!(account = %id, "停用号 RT 已失效,不再保活: {e}");
                    self.persist_extra_field(&id, RT_DEAD_FP_KEY, serde_json::json!(rt_fingerprint(&rt)), "停用号 RT 失效标记")
                        .await;
                }
                Err(e) => tracing::warn!(account = %id, "停用号 RT 保活刷新失败(临时,{} 天后再试): {e}", RT_KEEPALIVE_SECS / 86400),
            }
        }
    }

    /// 拉一次配额(可能触发 token 刷新)。Ok(None) = 账号已不在/上游无配额。
    /// 错误保留 [`UpstreamError`](而非 anyhow 包装):按需验活端点要透出可分类的
    /// 状态码/kind(invalid_grant vs 网络抖动),后台轮询调用方只 log 不受影响。
    async fn try_fetch_quota(
        self: &Arc<Self>,
        account_id: &str,
    ) -> Result<Option<AccountQuota>, UpstreamError> {
        let mut cred_gen = self.scheduler.credential_gen(account_id);
        let mut at_gen = self.scheduler.at_gen(account_id);
        self.try_fetch_quota_with_gens(account_id, &mut cred_gen, &mut at_gen)
            .await
    }

    #[allow(dead_code)]
    async fn try_fetch_quota_with_cred_gen(
        self: &Arc<Self>,
        account_id: &str,
        cred_gen: &mut Option<u64>,
    ) -> Result<Option<AccountQuota>, UpstreamError> {
        let mut at_gen = self.scheduler.at_gen(account_id);
        self.try_fetch_quota_with_gens(account_id, cred_gen, &mut at_gen)
            .await
    }

    async fn try_fetch_quota_with_gens(
        self: &Arc<Self>,
        account_id: &str,
        cred_gen: &mut Option<u64>,
        at_gen: &mut Option<u64>,
    ) -> Result<Option<AccountQuota>, UpstreamError> {
        let Some((account, initial_root_gen, initial_at_gen)) =
            self.scheduler.account_with_cred_gens(account_id)
        else {
            return Ok(None);
        };
        if self.provider.family() == "codex" && account.disabled {
            return Err(UpstreamError::new(
                UpstreamErrorKind::BadRequest,
                format!(
                    "Codex 账号 `{}` 当前已禁用或因代理冲突隔离，禁止发起上游配额查询",
                    account.account_id
                ),
            ));
        }
        if cred_gen.is_some_and(|caller_root| caller_root != initial_root_gen) {
            return Err(UpstreamError::new(
                UpstreamErrorKind::Other,
                format!("账号 `{account_id}` 根凭据在配额查询开始前已换代，中止旧代际查询"),
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
            .as_collateral_failure());
        }
        // Round 5 P2-1：无条件把 (cred_gen, at_gen) 与本次实际采用的原子快照对齐，
        // 避免期间发生同根滚动 AT 刷新（G1,A1 -> G1,A2）时新账号配旧 at_gen 导致后续 402/403 故障上报被静默丢弃。
        *cred_gen = Some(initial_root_gen);
        *at_gen = Some(initial_at_gen);
        if let Some(breaker) = &self.breaker {
            if breaker.blocking_message().is_some() {
                return Err(pool_breaker::paused_error());
            }
        }
        let generation = self
            .breaker
            .as_ref()
            .map(|breaker| breaker.refusal_generation())
            .transpose()?;
        // 本地廉价配额读（如 dario 内存快照、google-plan 7 天授权倒计时）不发上游请求，
        // 绝不能因 /health 轮询而对闲置账号触发 OAuth token 刷新或 profileArn 发现。
        let account = if self.provider.quota_is_local() {
            account
        } else {
            let (account, updated_root_gen, updated_at_gen) = self
                .ensure_credentialed_with_gens(
                    account,
                    cred_gen.unwrap_or(initial_root_gen),
                    at_gen.unwrap_or(initial_at_gen),
                )
                .await?;
            *cred_gen = Some(updated_root_gen);
            *at_gen = Some(updated_at_gen);
            // 企业/IdC 号 getUsageLimits 同样要求 profileArn:缺则先发现+持久化。
            self.ensure_profile_arn(account).await
        };
        let result = match &self.breaker {
            Some(breaker) => breaker.run(self.provider.account_quota(&account)).await?,
            None => self.provider.account_quota(&account).await,
        };
        if let Err(error) = &result {
            self.note_account_issue_with_gens(account_id, error, generation, *cred_gen, *at_gen);
        }
        match result {
            // TokenInvalid(401/403 bearer invalid)兜底一次,治两类常见误判:
            //  (1) at 已过期——导入号无 expires_at,has_fresh_token 误当新鲜、没预刷;
            //  (2) profileArn 套错——付费 builderid 号被免费层固定共享 ARN 短路,拿不到自己的 profile。
            // 故:强制刷新 at + (若仍无自带 profile_arn)强制重发现真实 profileArn 并持久化,
            // 再重试一次;仍失败才透出(真死号/真被封)。对齐 chat 路径 refresh_after_rejection 精神。
            // API Key 号排除:ksk_ 无可刷新(force_refresh 空操作)、也不需要 profileArn,
            // 兜底刷新+重试同 key 纯属放大配额轮询流量,直接透出错误(审查 r2 Skeptic#1)。
            Err(e)
                if e.is_refreshable_token_error()
                    && e.account_issue.is_none()
                    && !self.provider.refresh_exempt(&account) =>
            {
                let (account, refreshed_root_gen, refreshed_at_gen) =
                    self.force_refresh_with_gens(account).await?;
                *cred_gen = Some(refreshed_root_gen);
                *at_gen = Some(refreshed_at_gen);
                // 付费号 profileArn 套错自愈:强制发现真实 ARN 并持久化(免费号/已有值不动)。
                // 与 chat 路径 403 兜底共用 discover_paid_profile_arn,逻辑单一来源不分叉。
                let account = self
                    .discover_paid_profile_arn(&account, "profileArn(配额 403 兜底强制发现)")
                    .await
                    .unwrap_or(account);
                let retry = match &self.breaker {
                    Some(breaker) => breaker.run(self.provider.account_quota(&account)).await?,
                    None => self.provider.account_quota(&account).await,
                };
                if let Err(error) = &retry {
                    self.note_account_issue_with_gens(
                        account_id, error, generation, *cred_gen, *at_gen,
                    );
                }
                retry
            }
            other => other,
        }
    }

    /// 付费号 profileArn 套错**自愈**:强制发现真实 profileArn 并持久化,返回更新后账号。
    ///
    /// 仅当 [`needs_profile_discovery`] 成立(账号无自带 profile_arn 且订阅为付费非 FREE)
    /// 才发现——免费号维持免费层固定共享 ARN,绝不被后台/chat 的例行 403 带进 force_discover
    /// 污染其真实 chat(resolve_profile_arn 被 chat 复用)。返回:
    /// - `Some(账号)`:发现到真实 arn 且已持久化(调用方改用它重试);
    /// - `None`:非付费 / 已有 arn / 发现失败(调用方维持原账号)。
    ///
    /// 配额路径(`try_fetch_quota`)与 chat 路径 403 兜底共用本方法,避免逻辑分叉。
    async fn discover_paid_profile_arn(
        self: &Arc<Self>,
        account: &Arc<Account>,
        trigger: &str,
    ) -> Option<Arc<Account>> {
        if !needs_profile_discovery(account) {
            return None;
        }
        match self.provider.force_discover_profile_arn(account).await {
            Ok(Some(arn)) => {
                self.persist_discovered_profile(account, &arn, trigger).await;
                Some(
                    self.scheduler
                        .account(&account.account_id)
                        .unwrap_or_else(|| account.clone()),
                )
            }
            // 免费号发现不到(空/错)/ 发现调用失败 → None,维持固定兜底靠刷新后的新 at 过。
            _ => None,
        }
    }

    /// ARN 与派生服务区共享查询时的认证基准。管理员换号后，旧身份的发现结果整批拒绝。
    async fn persist_discovered_profile(&self, base: &Account, arn: &str, context: &str) {
        let lock = self.refresh_lock(&base.account_id);
        let _guard = lock.lock().await;
        let mut delta = std::collections::BTreeMap::from([("profile_arn".into(), serde_json::json!(arn))]);
        if let Some(region) = region_correction_from_arn(self.provider.as_ref(), arn, base.extra_str("region")) {
            delta.insert("region".into(), serde_json::json!(region));
            delta.insert("api_region".into(), serde_json::json!(region));
        }
        if self.scheduler.queue_extra_for_credentials(base, delta) {
            self.quota_cache.lock().remove(&base.account_id);
            self.rejection_refresh_at.lock().remove(&base.account_id);
            return;
        }
        let outcome = persist_pending_extra_with_prefix_outcome(
            &self.scheduler,
            self.store.as_deref(),
            &base.account_id,
            context,
            self.extra_write_prefix,
        );
        if outcome.root_cred_changed {
            self.provider.clear_account_protocol_guard(&base.account_id);
        }
        if outcome.conflict_or_rotated {
            self.quota_cache.lock().remove(&base.account_id);
            self.rejection_refresh_at.lock().remove(&base.account_id);
            self.sync_kilo_provider_from_scheduler();
        }
    }

    /// 从 DB 重读组内账号集并同步进 scheduler —— 30s 周期循环与 `/sync` 立即同步
    /// **共用本实现**(勿另写一份,语义漂移=同步行为分叉)。先冲刷上轮回写失败的
    /// 脏 extra,再差量同步账号集。返回 (added, removed);无库/读库失败 → None。
    /// 全程持 `sync_lock`:保证"读快照→应用"原子,后读的快照必然后应用。
    async fn sync_accounts_from_db(self: &Arc<Self>) -> Option<(usize, usize)> {
        let store = self.store.clone()?;
        let _serialized = self.sync_lock.lock().await;
        // 先冲刷 suspend 生命周期落库队列(最新状态覆盖旧的;退役条目同事务置
        // disabled=1)。**条件写**:Ok(false) = epoch 竞态落败(人工恢复更新),
        // 不回队——紧随其后的对账会采用库内真相;Err 才回队下轮重试。
        for (id, (lc, set_disabled)) in self.scheduler.take_pending_lifecycles() {
            match store.persist_suspend_lifecycle(&id, &lc, set_disabled) {
                Ok(true) => {
                    if set_disabled {
                        tracing::warn!(account = %id, "suspend 自动退役已落库(disabled=1)");
                    }
                }
                Ok(false) => {
                    tracing::debug!(account = %id, "suspend 生命周期落库 epoch 落败,由对账收敛");
                }
                Err(e) => {
                    tracing::error!(account = %id, "suspend 生命周期落库失败,下轮 sync 重试: {e}");
                    self.scheduler.requeue_lifecycle(&id, (lc, set_disabled));
                }
            }
        }
        // 对账:库内 epoch 更新(=人工恢复)的号,采用库内真相重水合运行态——
        // 运行态冷却的号 DB disabled 恒 0,配置翻转路径感知不到人工恢复,靠这里送达。
        match store.load_suspend_lifecycles() {
            Ok(rows) => self.scheduler.adopt_db_lifecycles(&rows),
            Err(e) => tracing::warn!("suspend 生命周期对账读库失败,本轮跳过: {e}"),
        }
        // 先重试上轮回写失败的 extra(脏账号),失败下轮再试。
        let main_flush = flush_dirty_extras_with_prefix_outcome(
            &self.scheduler,
            &store,
            &self.refresh_locks,
            "sync 重试",
            self.extra_write_prefix,
        )
        .await;
        for id in &main_flush.root_rotated {
            self.provider.clear_account_protocol_guard(id);
        }
        if !main_flush.conflicted.is_empty() {
            let mut cache = self.quota_cache.lock();
            for id in &main_flush.conflicted {
                cache.remove(id);
            }
            drop(cache);
            let mut cooldown = self.rejection_refresh_at.lock();
            for id in main_flush.conflicted {
                cooldown.remove(&id);
            }
            drop(cooldown);
            // Round3 P1-3：DB 凭据冲突已通过 acknowledge_extra 立即吸收进 scheduler，
            // 须立刻回推 CodexProvider/KiloProvider，避免后续读库瞬态失败或慢速刷新锁阻塞导致脱节 5-30s。
            self.sync_codex_provider_from_scheduler();
            self.sync_kilo_provider_from_scheduler();
        }
        if let Some(tp) = self.third_party_state() {
            let tp_flush = flush_dirty_extras_with_prefix_outcome(
                &tp.scheduler,
                &store,
                &tp.refresh_locks,
                "sync 重试(3P)",
                tp.extra_write_prefix,
            )
            .await;
            for id in &tp_flush.root_rotated {
                tp.provider.clear_account_protocol_guard(id);
            }
            if !tp_flush.conflicted.is_empty() {
                let mut cache = tp.quota_cache.lock();
                for id in &tp_flush.conflicted {
                    cache.remove(id);
                }
                drop(cache);
                let mut cooldown = tp.rejection_refresh_at.lock();
                for id in tp_flush.conflicted {
                    cooldown.remove(&id);
                }
            }
        }
        // provider 侧捕获的外部 token 轮换(cursor CLI 自刷新)CAS 落库 —— 不做的话
        // 号库里是已作废的旧 rt,下次 OAuth 刷新 invalid_grant,号被误判死。
        let adopted = adopt_provider_token_updates_outcome(
            &self.provider,
            &self.scheduler,
            &store,
            &self.refresh_locks,
        )
        .await;
        for id in &adopted.root_rotated {
            self.provider.clear_account_protocol_guard(id);
        }
        if !adopted.conflicted.is_empty() {
            let mut cache = self.quota_cache.lock();
            for id in &adopted.conflicted {
                cache.remove(id);
            }
            drop(cache);
            let mut cooldown = self.rejection_refresh_at.lock();
            for id in adopted.conflicted {
                cooldown.remove(&id);
            }
            drop(cooldown);
            // Round3 P1-3：同 main_flush，冲突吸收后立刻同步 CodexProvider/KiloProvider。
            self.sync_codex_provider_from_scheduler();
            self.sync_kilo_provider_from_scheduler();
        }
        // 成员边与账号集**先都读出来,两个都成功才发布**(对抗审查 Skeptic#3)。
        // 分别读、分别发布会留下无限期的撕裂态:membership 成功而账号读失败 → 新视图
        // 立即生效但账号快照停在上一轮;反过来 membership 读失败而账号成功 → **已被撤销
        // 的成员边继续授权**,这是提权方向,尤其危险。任一失败就整轮跳过。
        let revisions = self.scheduler.extra_revisions();
        let tp_revisions = self
            .third_party_state()
            .map(|tp| tp.scheduler.extra_revisions());
        let (memberships, accounts) = match (
            store.load_group_memberships(&self.group),
            store.load_owned_accounts(&self.group),
        ) {
            (Ok(m), Ok(a)) => (m, a),
            (m, a) => {
                let err = m.err().map(|e| e.to_string()).or_else(|| a.err().map(|e| e.to_string()));
                tracing::warn!("sync 读库失败,整轮跳过(不发布半份快照): {err:?}");
                return None;
            }
        };
        // 发布顺序:**先视图后账号**。这样被撤销的成员边立刻失效(安全方向),而新进账号
        // 至多短暂不可选(仅是暂时不可用,不是提权)。反过来发布会让撤销晚一步生效。
        // `self.group_views` 与 `third_party.group_views` 共享同一 `Arc<RwLock<_>>`，此处原子同步两边。
        *self.group_views.write() = memberships
            .into_iter()
            .map(|(g, rank)| (g.clone(), scheduler::GroupView::new(g, rank)))
            .collect();
        let accounts =
            filter_by_provider(accounts.into_iter().map(Arc::new).collect(), self.provider.family());
        let accounts = if self.provider.validate_on_load() {
            accounts
                .into_iter()
                .filter(|a| match self.provider.validate_account(a.as_ref()) {
                    Ok(()) => true,
                    Err(e) => {
                        tracing::warn!(
                            account = %a.account_id,
                            reason = %e,
                            family = self.provider.family(),
                            "DB 同步账号校验失败,跳过不进调度池"
                        );
                        false
                    }
                })
                .collect()
        } else {
            accounts
        };
        let accounts = if self.provider.family() == "codex" {
            dedup_enabled_codex_proxies(accounts, "DB 同步")
        } else {
            accounts
        };
        let account_rt_fp = |a: &Account| {
            a.extra_str("refresh_token")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(gw_core::error::credential_refresh_token_fp)
        };
        let tp_opt = self
            .third_party_state()
            .or_else(|| self.ensure_embedded_third_party(&accounts, true));
        if let Some(tp) = tp_opt {
            let tp_accounts = project_valid_google_plan_accounts(&accounts, tp.provider.as_ref());
            let tp_active_ids: std::collections::HashSet<String> =
                tp_accounts.iter().map(|a| a.account_id.clone()).collect();
            let tp_prev_rt_fps: std::collections::HashMap<String, Option<u64>> = tp
                .scheduler
                .status_snapshot()
                .into_iter()
                .map(|s| {
                    let fp = tp.scheduler.account(&s.account_id).and_then(|a| account_rt_fp(&a));
                    (s.account_id, fp)
                })
                .collect();
            let tp_out = tp
                .scheduler
                .sync_accounts_since(tp_accounts, &tp_revisions.unwrap_or_default());
            let tp_reconciled = tp.scheduler.accounts_snapshot();
            tp.provider.sync_accounts(&tp_reconciled);
            let tp_next_rt_fps: std::collections::HashMap<String, Option<u64>> = tp_reconciled
                .iter()
                .map(|a| (a.account_id.clone(), account_rt_fp(a)))
                .collect();
            for (id, old_fp) in &tp_prev_rt_fps {
                match tp_next_rt_fps.get(id) {
                    Some(new_fp) if new_fp == old_fp => {}
                    _ => account_ops::invalidate_worker_quota(&tp, id),
                }
            }
            if tp_out.removed > 0 {
                tp.quota_cache
                    .lock()
                    .retain(|id, _| tp_active_ids.contains(id));
            }
            if !tp_out.credentials_changed.is_empty() {
                let mut cache = tp.quota_cache.lock();
                for id in &tp_out.credentials_changed {
                    cache.remove(id);
                }
                drop(cache);
                let mut cooldown = tp.rejection_refresh_at.lock();
                for id in &tp_out.credentials_changed {
                    cooldown.remove(id);
                }
            }
            if tp_out.added + tp_out.removed > 0 {
                tracing::info!(
                    added = tp_out.added,
                    removed = tp_out.removed,
                    "3P 嵌入式账号集已按 DB 同步"
                );
            }
        }
        let active_ids: std::collections::HashSet<String> =
            accounts.iter().map(|a| a.account_id.clone()).collect();
        // 记录同步前各账号的 RT 指纹：若本次 DB 同步发生凭据换代或账号移除，立即作废 worker 侧
        // `quota_cache` 并递增 `quota_epoch`，防止旧身份在途额度查询覆盖新身份。
        let prev_rt_fps: std::collections::HashMap<String, Option<u64>> = self
            .scheduler
            .status_snapshot()
            .into_iter()
            .map(|s| {
                let fp = self
                    .scheduler
                    .account(&s.account_id)
                    .and_then(|a| account_rt_fp(&a));
                (s.account_id, fp)
            })
            .collect();
        // Round1/Round2 P0-1：先由 scheduler 按 extra_revision 完成并发刷新对账，再经统一串行锁
        // 将权威快照推送给 provider.sync_accounts，杜绝乱序回滚与并发错杀退役墓碑。
        let out = self.scheduler.sync_accounts_since(accounts, &revisions);
        let reconciled_accounts = if self.provider.family() == "codex" {
            self.sync_codex_provider_from_scheduler();
            self.scheduler.accounts_snapshot()
        } else if self.provider.family() == "kilo" {
            self.sync_kilo_provider_from_scheduler();
            self.scheduler.accounts_snapshot()
        } else {
            let snap = self.scheduler.accounts_snapshot();
            self.provider.sync_accounts(&snap);
            snap
        };
        let next_rt_fps: std::collections::HashMap<String, Option<u64>> = reconciled_accounts
            .iter()
            .map(|a| (a.account_id.clone(), account_rt_fp(a)))
            .collect();
        for (id, old_fp) in &prev_rt_fps {
            match next_rt_fps.get(id) {
                Some(new_fp) if new_fp == old_fp => {}
                _ => account_ops::invalidate_worker_quota(self, id),
            }
        }
        if out.removed > 0 {
            self.quota_cache.lock().retain(|id, _| active_ids.contains(id));
        }
        if !out.credentials_changed.is_empty() {
            let mut cache = self.quota_cache.lock();
            for id in &out.credentials_changed {
                cache.remove(id);
            }
            drop(cache);
            let mut cooldown = self.rejection_refresh_at.lock();
            for id in &out.credentials_changed {
                cooldown.remove(id);
            }
        }
        // 仅在根身份凭据实际更换（reauth/换 RT/换 DPoP 密钥）时清理 provider 单号协议守卫与目录缓存；
        // 绝不对纯 AT 刷新触发，防止误解 Kilo/Codex 单号隔离或清空伴随态。
        for id in &out.root_credentials_changed {
            self.provider.clear_account_protocol_guard(id);
        }
        if out.added + out.removed > 0 {
            tracing::info!(added = out.added, removed = out.removed, "账号集已按 DB 同步");
            // 新进账号若缺订阅档位,预热配额查询补齐(模型过滤数据源)。
            self.warm_subscription_titles();
        }
        Some((out.added, out.removed))
    }
}

/// 单个额度窗口 → JSON。折算用的三个字段只在 provider 声明了时才输出。
fn window_to_json(w: &gw_core::provider::QuotaWindow) -> serde_json::Value {
    let mut v = serde_json::json!({
        "label": w.label,
        "percent_used": w.percent_used,
        "reset_at": w.reset_at,
    });
    if let Some(obj) = v.as_object_mut() {
        if let Some(at) = w.observed_at {
            obj.insert("observed_at".into(), at.into());
        }
        if let Some(secs) = w.window_secs {
            obj.insert("window_secs".into(), secs.into());
        }
        if !w.model_prefixes.is_empty() {
            obj.insert("model_prefixes".into(), w.model_prefixes.clone().into());
        }
        if !w.exclude_prefixes.is_empty() {
            obj.insert("exclude_prefixes".into(), w.exclude_prefixes.clone().into());
        }
    }
    v
}

/// 配额 → JSON(null = 尚无缓存/查询中或查询失败,前端显示 —)。
#[allow(dead_code)]
fn quota_to_json(q: Option<AccountQuota>) -> serde_json::Value {
    quota_to_json_with_share(q, None)
}

/// 配额 → JSON，附带可选的等效 Pro 额度份数(`quota_share`，仅 AGY 精确档位提供)。
fn quota_to_json_with_share(q: Option<AccountQuota>, quota_share: Option<f64>) -> serde_json::Value {
    match q {
        Some(q) => {
            let mut v = serde_json::json!({
                "used": q.used,
                "limit": q.limit,
                "remaining": q.remaining,
                "percent_used": q.percent_used,
                "label": q.currency,
                // 账号档位("FREE"/"PAID"/provider 档位名;null = 判不出来)。
                // 面板要能一眼看出号是不是被上游降级了 —— FREE 号连额度字段都没有,
                // 光看 used/limit 是一片空白,分不清"降级"和"查询失败"。
                "plan_tier": q.plan_tier,
                // 多窗口利用率(dario 的 5h/7d);Kiro 为空数组,前端据此分流显示。
                // agy 额外声明窗口长度与所管模型前缀,admin 据此按 API 标准价折算窗口用量;
                // 没声明的 provider 不带这几个键(前端按缺省处理)。
                "windows": q.windows.iter().map(window_to_json).collect::<Vec<_>>(),
                // Claude 重置卡只读快照;null = 该 provider 无此概念 / 尚未查询。
                "reset_cards": q.reset_cards,
                // 超额(on-demand)额度:null = 该 provider 无此概念 / 未查到,前端显示 —。
                "on_demand": q.on_demand.as_ref().map(|od| serde_json::json!({
                    "enabled": od.enabled,
                    "limit": od.limit,
                    "used": od.used,
                    "unlimited": od.unlimited,
                })),
                // 可用重置卡张数(Codex);null = 该 provider 无此概念 / 上游没给。
                "reset_credits": q.reset_credits,
            });
            if let (Some(share), Some(obj)) = (quota_share, v.as_object_mut()) {
                obj.insert("quota_share".into(), serde_json::json!(share));
            }
            v
        }
        None => serde_json::Value::Null,
    }
}

/// 是否需要为该账号强制发现真实 profileArn:无自带 profile_arn(空/缺)**且**订阅为付费
/// (subscription_title 存在且不含 FREE)。付费 builderid 号有自己的 profile,被免费层固定
/// 共享 ARN 短路后 getUsageLimits/chat 都 403;免费号(或订阅档未回填)一律不发现,维持
/// 共享 ARN,绝不误污染健康免费号。付费闸门 = 免费/付费结构同构下唯一安全的区分维度。
fn needs_profile_discovery(account: &Account) -> bool {
    account
        .extra_str("profile_arn")
        .map_or(true, |s| s.trim().is_empty())
        && account
            .extra_str("subscription_title")
            .is_some_and(|t| !t.to_uppercase().contains("FREE"))
}

/// 若新发现的 profileArn 揭示了与当前配置**不同**的已知服务区,返回该区域(供调用方
/// 据此修正 region + api_region)。ARN 区域段不在 `Provider::region_from_profile_arn`
/// 认可的已知服务区清单内,或与当前一致 → `None`(不改动)。纯函数,不发网络请求。
///
/// 大小写不敏感比较:`current_region` 是 DB 里的原始字符串,admin `PATCH /accounts/{id}`
/// 的 `extra` 整块替换不做区域大小写归一,可能存进混合大小写值(如 "US-EAST-1")。若直接
/// `!=` 会把等价值误判成"不同"、触发多余的重写(无害但吵)——按 discovered 的归一口径比较。
fn region_correction_from_arn(
    provider: &dyn Provider,
    arn: &str,
    current_region: Option<&str>,
) -> Option<&'static str> {
    let discovered = provider.region_from_profile_arn(arn)?;
    let already_matches = current_region.is_some_and(|r| r.eq_ignore_ascii_case(discovered));
    (!already_matches).then_some(discovered)
}

/// 账号是否持有未过期(且非临近过期)的 access_token。
///
/// 无 access_token → false(需刷新)。有 token 但无 expires_at → 视为有效(无从判断,
/// 沿用旧行为;真过期会被上游 403 触发 force_refresh 兜底)。有 expires_at → 距现在
/// < 60s 视为临近过期需提前刷新(对齐 kiro.rs cred_expiring_soon)。
/// 本 worker 绝不能刷新的号:
/// - Kiro ksk_ API Key:长期有效、无刷新概念;
/// - claude-dario:令牌已交接给该号自己的 dario 进程独占刷新(见 gw_dario::supervisor)。
///   caio 再刷新同一条 refresh token 会被 Anthropic 判为复用、整族作废。
///
/// 两类号遇到 TokenInvalid 都直接按失效处理(不「刷新后重试」)。claude-dario 只有在
/// dario-supervisor 判定需要重新登录时才会返回 TokenInvalid。
fn has_fresh_token(provider: &dyn Provider, account: &Account) -> bool {
    // 不可刷新的号(API Key / dario 托管,见 Provider::refresh_exempt)永远视为"新鲜",
    // 绝不触发 refresh_auth。
    if provider.refresh_exempt(account) {
        return true;
    }
    let Some(tok) = account.extra_str("access_token") else {
        return false;
    };
    let tok = tok.trim();
    if tok.is_empty() {
        return false;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let lead = provider.refresh_lead_secs_for(account) as i64;
    // Codex / Kilo：优先解码当前 `access_token` JWT `exp`（防止 PATCH 换 token 未同步更新旧 `expires_at` 时误判），
    // 无法解码 JWT 再回落 `extra.expires_at`；仅 Codex 保留 8 天 `last_refresh` 兜底（Kilo AT 仅 600s 绝不走 8 天兜底）。
    if matches!(provider.family(), "codex" | "kilo") {
        if let Some(exp) = parse_jwt_exp_unix(tok) {
            return exp - now > lead;
        }
        if let Some(exp) = account.extra.get("expires_at").and_then(parse_expires_at_unix) {
            return exp - now > lead;
        }
        if provider.family() == "codex" {
            if let Some(last_ref) = account
                .extra
                .get("last_refresh")
                .and_then(parse_expires_at_unix)
            {
                return now.saturating_sub(last_ref) < 8 * 86_400;
            }
        }
        return true;
    }
    if let Some(exp) = account.extra.get("expires_at").and_then(parse_expires_at_unix) {
        return exp - now > lead;
    }
    true // 无过期信息 → 当作有效,靠 401/403 兜底
}

fn decode_base64url_bytes(input: &str) -> Option<Vec<u8>> {
    let raw = input.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(raw.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for &b in raw {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

fn parse_jwt_exp_unix(jwt: &str) -> Option<i64> {
    let payload_b64 = jwt.trim().split('.').nth(1)?;
    let decoded = decode_base64url_bytes(payload_b64)?;
    let val: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    val.get("exp").and_then(serde_json::Value::as_i64)
}

/// 解析 JSON 值形式的 `expires_at`（支持 RFC3339 字符串、Unix 秒整数或纯数字字符串）为 Unix 秒。
pub(crate) fn parse_expires_at_unix(val: &serde_json::Value) -> Option<i64> {
    if let Some(ts) = val.as_i64() {
        return Some(ts);
    }
    let s = val.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(ts) = s.parse::<i64>() {
        return Some(ts);
    }
    parse_rfc3339_unix(s)
}

/// 解析 RFC3339 时间戳（支持 `Z`/`z`、`+HH:MM`、`-HH:MM` 及可选小数秒，兼容无时区按 UTC）为 Unix 秒。失败返回 None。
pub(crate) fn parse_rfc3339_unix(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, time_and_tz) = s.split_once('T').or_else(|| s.split_once('t'))?;
    let (time, tz_offset_secs) = if let Some(t) = time_and_tz
        .strip_suffix('Z')
        .or_else(|| time_and_tz.strip_suffix('z'))
    {
        (t, 0i64)
    } else if let Some(pos) = time_and_tz.rfind(['+', '-']) {
        let (t, tz) = time_and_tz.split_at(pos);
        let sign = if tz.starts_with('+') { 1i64 } else { -1i64 };
        let (off_hh, off_mm) = tz[1..].split_once(':')?;
        if off_hh.len() != 2 || off_mm.len() != 2 {
            return None;
        }
        let oh: i64 = off_hh.parse().ok()?;
        let om: i64 = off_mm.parse().ok()?;
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return None;
        }
        (t, sign * (oh * 3600 + om * 60))
    } else {
        (time_and_tz, 0i64)
    };
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut t = time.split(':');
    let hh: i64 = t.next()?.parse().ok()?;
    let mm: i64 = t.next()?.parse().ok()?;
    let ss_raw = t.next().unwrap_or("0");
    if t.next().is_some() {
        return None;
    }
    let (ss_part, frac_part) = match ss_raw.split_once('.') {
        Some((s_int, frac)) => (s_int, Some(frac)),
        None => (ss_raw, None),
    };
    if let Some(frac) = frac_part {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let ss: i64 = ss_part.parse().ok()?;
    if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || !(0..=60).contains(&ss) {
        return None;
    }
    // civil → days since epoch(Howard Hinnant 算法,与 token.rs format_unix_utc 互逆)。
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days.checked_mul(86_400)?
        .checked_add(hh * 3600 + mm * 60 + ss)?
        .checked_sub(tz_offset_secs)
}

/// 在途异步落库登记:SSE 收尾的 usage 落库是 Drop 里 detach 的 spawn 任务,
/// graceful shutdown 只等响应体、不等这些任务——停机时经 wait_idle 等到清零
/// (或超时),否则最后一批 usage/quota 增量会随 runtime 关闭静默丢失(审查 Skeptic#2)。
struct PendingWrites {
    count: std::sync::atomic::AtomicUsize,
    notify: tokio::sync::Notify,
}

/// RAII 登记凭据:创建即计数 +1,Drop -1 并唤醒等待者。
struct PendingWriteGuard(Arc<PendingWrites>);

impl PendingWrites {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            count: std::sync::atomic::AtomicUsize::new(0),
            notify: tokio::sync::Notify::new(),
        })
    }

    fn enter(self: &Arc<Self>) -> PendingWriteGuard {
        self.count.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        PendingWriteGuard(self.clone())
    }

    /// 等到无在途落库或超时;返回最终是否清零。
    async fn wait_idle(&self, timeout: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.count.load(std::sync::atomic::Ordering::Acquire) == 0 {
                return true;
            }
            let notified = self.notify.notified();
            // 注册 waker 后复查,封住「最后一个 guard 在两步之间 drop」的丢唤醒窗口。
            if self.count.load(std::sync::atomic::Ordering::Acquire) == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.count.load(std::sync::atomic::Ordering::Acquire) == 0;
            }
        }
    }
}

impl Drop for PendingWriteGuard {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            self.0.notify.notify_waiters();
        }
    }
}

/// per-account 刷新锁表的取锁(WorkerState::refresh_lock 与 flush 共用同一张表,
/// 保证 flush 与 token 刷新/配额回填互斥)。
type RefreshLocks = parking_lot::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>;

fn lock_for(locks: &RefreshLocks, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = locks.lock();
    map.entry(account_id.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

#[derive(Default)]
struct FlushDirtyOutcome {
    conflicted: Vec<String>,
    root_rotated: Vec<String>,
}

/// 持账号锁重读并重试待写字段；不使用入口时的完整账号快照。
/// 周期同步和停机共用，失败保留待写项供下次重试。
async fn flush_dirty_extras(
    scheduler: &AccountScheduler,
    store: &SqliteStore,
    refresh_locks: &RefreshLocks,
    context: &str,
) {
    flush_dirty_extras_with_prefix(scheduler, store, refresh_locks, context, None).await;
}

#[cfg_attr(not(test), allow(dead_code))]
async fn flush_dirty_extras_with_prefix(
    scheduler: &AccountScheduler,
    store: &SqliteStore,
    refresh_locks: &RefreshLocks,
    context: &str,
    prefix: Option<&str>,
) -> Vec<String> {
    flush_dirty_extras_with_prefix_outcome(scheduler, store, refresh_locks, context, prefix)
        .await
        .conflicted
}

async fn flush_dirty_extras_with_prefix_outcome(
    scheduler: &AccountScheduler,
    store: &SqliteStore,
    refresh_locks: &RefreshLocks,
    context: &str,
    prefix: Option<&str>,
) -> FlushDirtyOutcome {
    let dirty_ids: Vec<String> = scheduler
        .dirty_accounts()
        .iter()
        .map(|a| a.account_id.clone())
        .collect();
    let mut out = FlushDirtyOutcome::default();
    for id in dirty_ids {
        let lock = lock_for(refresh_locks, &id);
        let _guard = lock.lock().await;
        // 锁内重读:并发刷新可能已替换副本/自行落库清脏。
        if !scheduler.is_extra_dirty(&id) {
            continue;
        }
        let ack = persist_pending_extra_with_prefix_outcome(
            scheduler,
            Some(store),
            &id,
            context,
            prefix,
        );
        if ack.root_cred_changed {
            out.root_rotated.push(id.clone());
        }
        if ack.conflict_or_rotated {
            out.conflicted.push(id);
        }
    }
    out
}

/// 将嵌入式 3P 通道的待写增量映射到 SQLite 的 `google_plan_*` 命名空间，
/// 跳过 `CREDENTIAL_EXTRA_KEYS` 中本就带前缀的占位键及非 3P 空键，避免互相污染或误触发 CAS 冲突。
fn prefix_extra_changes(
    changes: &gw_core::account::ExtraChanges,
    prefix: &str,
) -> gw_core::account::ExtraChanges {
    let mut out = gw_core::account::ExtraChanges::new();
    for (key, change) in changes {
        if key.starts_with(prefix) {
            continue;
        }
        if matches!(
            key.as_str(),
            "client_id" | "client_secret" | "auth_region" | "auth_method"
        ) && change.previous.is_none()
            && change.value.is_none()
        {
            continue;
        }
        out.insert(format!("{prefix}{key}"), change.clone());
    }
    out
}

/// 宿主 AGY 通道写回自身凭据时，剔除未改动的 `google_plan_*` 快照键，
/// 避免并发 3P 刷新推进 `google_plan_access_token` 后触发宿主 AGY 刷新的误报 `credential_conflict`。
fn filter_unmodified_google_plan_keys(
    changes: &gw_core::account::ExtraChanges,
) -> gw_core::account::ExtraChanges {
    changes
        .iter()
        .filter(|(key, change)| {
            !(key.starts_with(gw_core::account::GOOGLE_PLAN_EXTRA_PREFIX)
                && change.previous == change.value)
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// 将 SQLite 返回的完整 `accounts.extra` 反投影回嵌入式 3P 调度器的无前缀命名空间，供 `acknowledge_extra` 对账。
/// M1：与 `project_google_plan_account` 口径严格一致，跳过 `Value::Null`，避免 `None` 与 `Some(Null)` 语义分叉。
fn unprefix_extra_map(
    actual: &std::collections::BTreeMap<String, serde_json::Value>,
    prefix: &str,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    actual
        .iter()
        .filter_map(|(k, v)| {
            if v.is_null() {
                return None;
            }
            k.strip_prefix(prefix)
                .map(|stripped| (stripped.to_string(), v.clone()))
        })
        .collect()
}

/// 将宿主 `agy` 账号集投影为嵌入式 `google-plan` 账号集，并复用 `GooglePlanProvider::validate_account` 过滤非法配置。
pub(super) fn project_valid_google_plan_accounts(
    parents: &[Arc<Account>],
    tp_provider: &dyn Provider,
) -> Vec<Arc<Account>> {
    parents
        .iter()
        .filter_map(|a| gw_core::account::project_google_plan_account(a.as_ref()))
        .filter(|a| match tp_provider.validate_account(a) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(
                    account = %a.account_id,
                    reason = %e,
                    "嵌入式 3P 投影账号校验失败,跳过不进 3P 调度池"
                );
                false
            }
        })
        .map(Arc::new)
        .collect()
}

/// 反投影后的 3P `extra` 是否仍具备有效绑定（`refresh_token` 与 `dpop_key` 均非空）。
fn has_valid_unprefixed_3p_binding(
    extra: &std::collections::BTreeMap<String, serde_json::Value>,
) -> bool {
    let nonempty = |k: &str| {
        extra
            .get(k)
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    };
    nonempty("refresh_token") && nonempty("dpop_key")
}

/// 调用者持账号刷新锁。确认整批实际结果，失败保留待写项；删除不是写入成功。
/// 返回 `true` 表示 DB 凭据与在途刷新发生冲突（或 3P 凭据已并发解绑并移除）。
#[cfg_attr(not(test), allow(dead_code))]
fn persist_pending_extra(
    scheduler: &AccountScheduler,
    store: Option<&SqliteStore>,
    id: &str,
    context: &str,
) -> bool {
    persist_pending_extra_with_prefix(scheduler, store, id, context, None)
}

#[cfg_attr(not(test), allow(dead_code))]
fn persist_pending_extra_with_prefix(
    scheduler: &AccountScheduler,
    store: Option<&SqliteStore>,
    id: &str,
    context: &str,
    prefix: Option<&str>,
) -> bool {
    persist_pending_extra_with_prefix_outcome(scheduler, store, id, context, prefix)
        .conflict_or_rotated
}

fn persist_pending_extra_with_prefix_outcome(
    scheduler: &AccountScheduler,
    store: Option<&SqliteStore>,
    id: &str,
    context: &str,
    prefix: Option<&str>,
) -> scheduler::AckExtraOutcome {
    let changes = scheduler.pending_extra(id);
    if changes.is_empty() {
        return scheduler::AckExtraOutcome::default();
    }
    let Some(store) = store else {
        if let Some(account) = scheduler.account(id) {
            return scheduler.acknowledge_extra_outcome(id, &changes, &account.extra);
        }
        return scheduler::AckExtraOutcome::default();
    };
    let db_changes = match prefix {
        Some(pfx) => prefix_extra_changes(&changes, pfx),
        None => filter_unmodified_google_plan_keys(&changes),
    };
    if db_changes.is_empty() {
        if let Some(account) = scheduler.account(id) {
            return scheduler.acknowledge_extra_outcome(id, &changes, &account.extra);
        }
        return scheduler::AckExtraOutcome::default();
    }
    match store.apply_account_extra_changes(id, &db_changes) {
        Ok(Some(actual)) => match prefix {
            Some(pfx) => {
                let ack_actual = unprefix_extra_map(&actual, pfx);
                let mut outcome = scheduler.acknowledge_extra_outcome(id, &changes, &ack_actual);
                if pfx == gw_core::account::GOOGLE_PLAN_EXTRA_PREFIX
                    && !has_valid_unprefixed_3p_binding(&ack_actual)
                {
                    tracing::info!(
                        account = %id,
                        "{context}: 检测到 3P 凭据在 DB 中已并发解绑，立即从 3P 调度池移除"
                    );
                    scheduler.remove_account(id);
                    outcome.conflict_or_rotated = true;
                }
                outcome
            }
            None => scheduler.acknowledge_extra_outcome(id, &db_changes, &actual),
        },
        Ok(None) => {
            if prefix == Some(gw_core::account::GOOGLE_PLAN_EXTRA_PREFIX) {
                tracing::warn!(account = %id, "{context}: 账号已在 DB 中删除，立即从 3P 调度池移除");
                scheduler.remove_account(id);
                scheduler::AckExtraOutcome {
                    conflict_or_rotated: true,
                    root_cred_changed: false,
                }
            } else {
                tracing::warn!(account = %id, "{context}: 账号在 DB 中不存在，保留待写项待下轮 sync 清理");
                scheduler::AckExtraOutcome::default()
            }
        }
        Err(e) => {
            tracing::warn!(account = %id, "{context}: 增量落库失败，保留待写项: {e}");
            scheduler::AckExtraOutcome::default()
        }
    }
}

/// 判定 AGY 账号是否因 3P 语义停用了 AGY 主通道（显式 `agy_disabled=true`，或已绑定 3P 且无 AGY `refresh_token` 的纯 3P 号）。
/// 无 3P 绑定且未显式停用 AGY 的普通 AGY 账号返回 `false`，保持既有 AGY 行为零副作用。
fn is_agy_channel_disabled_for_3p(account: &Account) -> bool {
    account
        .extra
        .get("agy_disabled")
        .and_then(|v| v.as_bool())
        == Some(true)
        || (gw_core::account::has_google_plan_binding(account)
            && gw_core::account::is_agy_channel_disabled(account))
}

/// 解析 `major.minor.patch` 语义版本号（供无 `codex` feature 时的兜底 `codex_client_version` 单调比较用）。
#[cfg(not(feature = "codex"))]
fn parse_semver_tuple(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches('v');
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

/// 在账号刷新锁内对 `provider` 推上来的 Codex 身份增量做对账，防止旧快照覆写新快照：
/// 启用 `codex` feature 时直接复用 `gw_codex::reconcile_codex_identity_delta`（单一事实源，零双端分叉）。
fn reconcile_codex_identity_delta(
    base: &Account,
    delta: &mut std::collections::BTreeMap<String, serde_json::Value>,
) {
    #[cfg(feature = "codex")]
    {
        *delta = gw_codex::provider::reconcile_codex_identity_delta(&base.extra, delta);
    }
    #[cfg(not(feature = "codex"))]
    {
        if let Some(val) = delta.get("codex_client_version") {
            let inc_ver = val.as_str().map(str::trim).unwrap_or_default();
            if inc_ver.is_empty() {
                delta.remove("codex_client_version");
            } else if let Some(cur_ver) = base
                .extra_str("codex_client_version")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let should_advance = match (parse_semver_tuple(inc_ver), parse_semver_tuple(cur_ver)) {
                    (Some(inc), Some(cur)) => inc > cur,
                    _ => false,
                };
                if !should_advance {
                    delta.remove("codex_client_version");
                }
            }
        }
        const CODEX_FROZEN_IDENTITY_KEYS: [&str; 9] = [
            "codex_installation_id",
            "codex_os_type",
            "codex_os_version",
            "codex_arch",
            "codex_terminal",
            "codex_home_dir",
            "codex_timezone",
            "codex_project_slug",
            "codex_originator",
        ];
        let is_valid_tz = |s: &str| {
            !s.is_empty()
                && s.len() <= 64
                && s.contains('/')
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
        };
        let explicit_geo_tz = [
            base.extra_str("timezone"),
            base.extra
                .get("egress_geo")
                .and_then(|g| g.get("iana_timezone"))
                .and_then(|v| v.as_str()),
            base.extra
                .get("geo")
                .and_then(|g| g.get("timezone"))
                .and_then(|v| v.as_str()),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| is_valid_tz(s));
        let is_watermark_home = |s: &str| {
            let norm = s.replace('\\', "/");
            let t = norm.trim_end_matches('/');
            t.eq_ignore_ascii_case("/home/codex")
                || t.eq_ignore_ascii_case("/users/codex")
                || t.eq_ignore_ascii_case("c:/users/codex")
        };
        for key in CODEX_FROZEN_IDENTITY_KEYS {
            if let Some(inc_val) = delta.get(key) {
                let incoming = inc_val.as_str().map(str::trim).unwrap_or_default();
                if key == "codex_home_dir" && (incoming.is_empty() || is_watermark_home(incoming)) {
                    delta.remove(key);
                    continue;
                }
                if let Some(cur) = base
                    .extra_str(key)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let allow_canonical_migration = match key {
                        "codex_home_dir" => is_watermark_home(cur),
                        "codex_terminal" => {
                            cur.eq_ignore_ascii_case("windows_terminal") && incoming == "WindowsTerminal"
                        }
                        "codex_arch" => {
                            cur.eq_ignore_ascii_case("aarch64")
                                && incoming == "arm64"
                                && base.extra_str("codex_os_type").is_some_and(|os| {
                                    let lower = os.to_ascii_lowercase();
                                    lower.contains("mac") || lower.contains("darwin")
                                })
                        }
                        "codex_originator" => {
                            cur.eq_ignore_ascii_case("codex_desktop") && incoming == "Codex Desktop"
                        }
                        "codex_timezone" => {
                            !incoming.is_empty() && explicit_geo_tz == Some(incoming) && cur != incoming
                        }
                        _ => false,
                    };
                    if !allow_canonical_migration {
                        delta.remove(key);
                    }
                }
            }
        }
    }
}

/// 接收 provider 的凭据与普通字段增量。凭据先按 access_token / expires_at 筛旧，
/// Codex 身份字段在刷新锁内按最新快照单调对账，再经同一待写入口进行 SQLite 条件合并。
#[cfg_attr(not(test), allow(dead_code))]
async fn adopt_provider_token_updates(
    provider: &Arc<dyn Provider>,
    scheduler: &AccountScheduler,
    store: &SqliteStore,
    refresh_locks: &RefreshLocks,
) -> Vec<String> {
    adopt_provider_token_updates_outcome(provider, scheduler, store, refresh_locks)
        .await
        .conflicted
}

async fn adopt_provider_token_updates_outcome(
    provider: &Arc<dyn Provider>,
    scheduler: &AccountScheduler,
    store: &SqliteStore,
    refresh_locks: &RefreshLocks,
) -> FlushDirtyOutcome {
    let mut out = FlushDirtyOutcome::default();
    for (account_id, mut delta) in provider.poll_token_updates() {
        let lock = lock_for(refresh_locks, &account_id);
        let _guard = lock.lock().await;
        let Some(base) = scheduler.account(&account_id) else { continue };
        let stale_credentials = delta.get("access_token").and_then(|v| v.as_str()).is_some_and(|at| {
            base.extra_str("access_token") == Some(at) || match (
                delta.get("expires_at").and_then(|v| v.as_str()), base.extra_str("expires_at"),
            ) { (Some(inc), Some(cur)) => inc <= cur, _ => false }
        });
        if stale_credentials {
            // 凭据回声与普通字段分开：不能连带丢掉刚发现的 agent id。
            delta.retain(|key, _| !gw_core::account::PRIMARY_CREDENTIAL_EXTRA_KEYS.contains(&key.as_str()));
        }
        reconcile_codex_identity_delta(&base, &mut delta);
        if delta.is_empty() {
            continue;
        }
        scheduler.queue_extra(&base, delta);
        let ack = persist_pending_extra_with_prefix_outcome(
            scheduler,
            Some(store),
            &account_id,
            "provider 增量",
            None,
        );
        if ack.root_cred_changed {
            out.root_rotated.push(account_id.clone());
        }
        if ack.conflict_or_rotated {
            out.conflicted.push(account_id);
        }
    }
    out
}

static QUOTA_WARM_BACKOFF: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, (u32, std::time::Instant)>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

fn quota_warm_in_backoff(account_id: &str, now: std::time::Instant) -> bool {
    let mut map = QUOTA_WARM_BACKOFF.lock();
    if let Some((_, until)) = map.get(account_id) {
        if now < *until {
            return true;
        }
        map.remove(account_id);
    }
    false
}

fn quota_warm_backoff_note_err(account_id: &str) {
    let mut map = QUOTA_WARM_BACKOFF.lock();
    let streak = map
        .get(account_id)
        .map(|(n, _)| n.saturating_add(1))
        .unwrap_or(1);
    let secs = (30u64 << streak.saturating_sub(1).min(7)).min(3600);
    map.insert(
        account_id.to_string(),
        (streak, std::time::Instant::now() + std::time::Duration::from_secs(secs)),
    );
}

fn quota_warm_backoff_clear(account_id: &str) {
    QUOTA_WARM_BACKOFF.lock().remove(account_id);
}

/// Codex 启用中账号出口代理去重（启动/YAML 加载与 30s DB 同步共用同一规范化口径 `gw_store::normalize_codex_proxy_key`）。
/// 按 `account_id ASC` 确定性保留首个占主（与 store 迁移顺序一致），跳过撞车的后续账号并告警。
pub(super) fn dedup_enabled_codex_proxies(
    mut accounts: Vec<Arc<Account>>,
    context: &str,
) -> Vec<Arc<Account>> {
    accounts.sort_by(|a, b| a.account_id.cmp(&b.account_id));
    let mut seen_proxies: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    accounts
        .into_iter()
        .filter(|a| {
            if a.disabled {
                return true;
            }
            let Some(key) = a
                .extra_str("proxy")
                .and_then(gw_store::normalize_codex_proxy_key)
            else {
                return true;
            };
            if let Some(owner) = seen_proxies.get(&key) {
                tracing::error!(
                    account = %a.account_id,
                    owner = %owner,
                    proxy_host = %key,
                    context,
                    "Codex 账号代理撞车，跳过后加载账号不进调度池"
                );
                false
            } else {
                seen_proxies.insert(key, a.account_id.clone());
                true
            }
        })
        .collect()
}

/// 过滤掉与本 worker provider 家族不符的账号(单 provider 组模型;
/// provider 为空 = 跟随组家族,放行)。
fn filter_by_provider(accounts: Vec<Arc<Account>>, family: &str) -> Vec<Arc<Account>> {
    accounts
        .into_iter()
        .filter(|a| {
            let ok = a.provider.is_empty() || a.provider == family;
            if !ok {
                tracing::warn!(account = %a.account_id, provider = %a.provider, family,
                    "账号 provider 与本 worker 家族不符,跳过(不会被服务)");
            }
            ok
        })
        .collect()
}

/// listen 地址是否绑 loopback(127.0.0.1 / ::1 / localhost)。
fn is_loopback_listen(listen: &str) -> bool {
    if let Ok(addr) = listen.parse::<std::net::SocketAddr>() {
        return addr.ip().is_loopback();
    }
    match listen.rsplit_once(':') {
        Some((host, _)) => {
            let host = host.trim_start_matches('[').trim_end_matches(']');
            host == "localhost"
                || host
                    .parse::<std::net::IpAddr>()
                    .map(|ip| ip.is_loopback())
                    .unwrap_or(false)
        }
        None => false,
    }
}

/// 纯函数判定：是否允许挂载无鉴权 worker 内网控制面路由。
/// 监听 loopback 时默认允许；非 loopback（如 Docker bridge `0.0.0.0:9005`）需显式设置
/// `GW_TRUST_INTERNAL_CONTROL` 为 `1`/`true`/`yes`（大小写不敏感）。
fn control_routes_allowed_with_env(listen: &str, trust_env: Option<&str>) -> bool {
    if is_loopback_listen(listen) {
        return true;
    }
    trust_env.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// 是否允许挂载无鉴权 worker 内网控制面路由（读取 `GW_TRUST_INTERNAL_CONTROL`）。
pub(super) fn control_routes_allowed(listen: &str) -> bool {
    control_routes_allowed_with_env(
        listen,
        std::env::var("GW_TRUST_INTERNAL_CONTROL").ok().as_deref(),
    )
}

/// 上游错误 → 对外 HTTP 状态码。**唯一映射点**:响应与请求日志都走它,杜绝两处漂移
/// (日志里记 502 而客户端实收 529 会让排查彻底跑偏)。
///
/// - `BadRequest` / `ModelNotAvailable` → 400(客户端可解:改请求 / 换模型 / 升级订阅)
/// - `Overloaded` → **529**(Anthropic 官方过载语义:Claude Code 与各家 SDK 据此自动重试,
///   且不会把渠道判死。语义上这也确实不是"坏网关",是上游没容量)
/// - 其余 → 502
#[cfg(test)]
mod error_shape_tests;
#[cfg(test)]
mod refresh_detach_tests;

#[cfg(test)]
mod kilo_integration_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod quota_lift_tests {
    use super::*;

    fn quota(pcts: &[f64]) -> AccountQuota {
        let mut q = AccountQuota::from_used_limit(0.0, 100.0);
        q.windows = pcts
            .iter()
            .map(|p| gw_core::provider::QuotaWindow {
                label: "w".into(),
                percent_used: *p,
                reset_at: None,
                window_secs: None,
                model_prefixes: vec![],
                exclude_prefixes: vec![],
                observed_at: None,
            })
            .collect();
        q
    }

    #[test]
    fn 每个窗口都低于门槛才算额度恢复() {
        assert!(quota_has_headroom(&quota(&[0.0, 64.5])));
        assert!(!quota_has_headroom(&quota(&[0.0, 100.0])), "周额度仍满");
        assert!(!quota_has_headroom(&quota(&[97.0])), "贴线不算,防来回");
        assert!(!quota_has_headroom(&quota(&[f64::NAN])));
        assert!(!quota_has_headroom(&quota(&[])), "没有分窗口数据不算");
    }

    #[test]
    fn reconcile_codex_identity_delta_preserves_newer_version_and_existing_fields() {
        let base = Account {
            account_id: "cx-1".into(),
            provider: "codex".into(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: [
                ("codex_client_version".into(), serde_json::json!("0.180.0")),
                ("codex_installation_id".into(), serde_json::json!("existing-inst-id")),
            ]
            .into(),
        };
        let mut stale = std::collections::BTreeMap::from([
            ("codex_client_version".into(), serde_json::json!("0.177.3")),
            ("codex_installation_id".into(), serde_json::json!("stale-inst-id")),
            ("codex_os_type".into(), serde_json::json!("Ubuntu")),
        ]);
        reconcile_codex_identity_delta(&base, &mut stale);
        assert!(
            !stale.contains_key("codex_client_version"),
            "旧版本不得覆写 0.180.0"
        );
        assert!(
            !stale.contains_key("codex_installation_id"),
            "已有 installation_id 不得被旧快照覆写"
        );
        assert_eq!(stale.get("codex_os_type"), Some(&serde_json::json!("Ubuntu")));

        let mut upgrade = std::collections::BTreeMap::from([(
            "codex_client_version".into(),
            serde_json::json!("0.181.0"),
        )]);
        reconcile_codex_identity_delta(&base, &mut upgrade);
        assert_eq!(
            upgrade.get("codex_client_version"),
            Some(&serde_json::json!("0.181.0"))
        );
    }

    /// 2026-12-12:后台额度轮询按活跃度分档。活跃号照旧 ~4 分钟一查;闲置号 6 小时一查;没查过的查一次。
    #[test]
    fn quota_poll_due_by_activity() {
        let secs = std::time::Duration::from_secs;
        assert!(quota_poll_due(None, None), "从没查过:查一次");
        assert!(quota_poll_due(Some(60), Some(secs(QUOTA_POLL_MIN_SECS))), "活跃号到点就查");
        assert!(!quota_poll_due(Some(60), Some(secs(QUOTA_POLL_MIN_SECS - 1))), "活跃号未到点不查");
        assert!(!quota_poll_due(Some(QUOTA_ACTIVE_WINDOW_SECS + 1), Some(secs(3600))), "闲置号 1 小时内不再查");
        assert!(!quota_poll_due(None, Some(secs(3600))), "本进程没用过的号也算闲置");
        assert!(quota_poll_due(Some(QUOTA_ACTIVE_WINDOW_SECS + 1), Some(secs(QUOTA_IDLE_POLL_SECS))), "闲置号到 6 小时查");
    }

    /// 停用号只在距上次换票超过保活间隔时才刷新一次令牌(以前每小时一次)。
    #[test]
    fn rt_keepalive_only_near_interval() {
        let now = 1_800_000_000;
        assert!(!rt_keepalive_due(Some(now + 3000), now), "刚换过票(令牌还没过期)不刷");
        assert!(!rt_keepalive_due(Some(now - 86400), now), "一天前换的票不刷");
        assert!(!rt_keepalive_due(Some(now - (RT_KEEPALIVE_SECS - 3600) + 1), now));
        assert!(rt_keepalive_due(Some(now - (RT_KEEPALIVE_SECS - 3600)), now), "到保活间隔就刷");
        assert!(rt_keepalive_due(None, now), "没有过期信息的刷一次");
    }

    /// RT 已确认失效的号不再保活;换了新 RT(指纹不同)恢复;没有 RT 的号不保活。
    #[test]
    fn rt_dead_mark_matches_current_rt_only() {
        let fp = rt_fingerprint("old-rt");
        assert!(rt_marked_dead(Some(&fp), Some("old-rt")), "同一条 RT 已死:不再刷新");
        assert!(!rt_marked_dead(Some(&fp), Some("new-rt")), "换了新 RT:恢复保活");
        assert!(!rt_marked_dead(None, Some("old-rt")), "没有标记:正常保活");
        assert!(rt_marked_dead(None, None), "没有 RT:不保活");
        assert!(rt_marked_dead(None, Some("")), "空 RT:不保活");
        assert_eq!(rt_fingerprint("x").len(), 16);
    }

    /// 保活失败(RT 已死)的号不会每轮重试:同一号两次尝试至少隔 RT_KEEPALIVE_SECS。
    #[test]
    fn rt_keepalive_backoff_after_attempt() {
        let now = std::time::Instant::now();
        let gap = std::time::Duration::from_secs(RT_KEEPALIVE_SECS as u64);
        assert!(rt_keepalive_backoff_over(None, now), "没试过可以试");
        assert!(!rt_keepalive_backoff_over(Some(now), now + std::time::Duration::from_secs(300)), "5 分钟后不重试");
        assert!(rt_keepalive_backoff_over(Some(now), now + gap), "过了保活间隔可以再试");
    }
}
