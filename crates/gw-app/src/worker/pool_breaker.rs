//! 号池熔断:短时间内多个号「出事」(首次被封 / 掉 FREE)→ 整个 Kiro 号池暂停接单,只能手动恢复。
//!
//! ## 为什么要有
//!
//! 封号是成片来的:11-08 20:30 一分钟内封了 7 个,10-29 一天 27 个。元凶往往是某个新出现的
//! 批量负载(见记忆 kiro-batch-workload-ban-risk),它在号池里换着号打,每换一个号就多死一个。
//! 等人看到时已经死了一片。熔断的意思是:**第 3 个号出事时,先把所有请求停下来,让人看一眼**。
//!
//! ## 什么算「出事」(每个号在窗口内只计一次)
//!
//! - [`EventKind::Suspended`]:调度器收到上游 `TEMPORARILY_SUSPENDED`,且该号封禁连击 0→1。
//!   冷却期满复活后又被封(连击 ≥2)是同一个死号的余波,不计。
//! - [`EventKind::Downgraded`]:额度轮询发现档位从付费档掉成 FREE。用户口径「掉 FREE 也算封号」。
//!   **北京时间每月 1、2 日不计**:月初订阅到期会批量掉档,那不是惩罚(用户 11-09 定)。
//! - [`EventKind::ModelRestricted`]:上游明说该号被限制使用某模型(「Your access to this model is
//!   restricted」正文,或拒答说明里的暂时限制)。2026-12 起 Kiro 不再直接封号,而是收回模型:
//!   12-06 凌晨 8 个老号被收走整个 Claude 系列,客户无感、号池也没有任何反应(用户 12-06 定:
//!   掉模型也算出事)。这类事件要等下一条请求派到该号才发现,首次发现的时间比封号分散得多
//!   (12-06 那 8 个号散在 5 小时里),所以它在窗口里留 [`RESTRICTED_WINDOW_SECS`](不短于配置的窗口)。
//! - 令牌失效、额度用完、限流都不计:它们平时就成批出现(空闲一夜后的死号就是一批)。
//!
//! ## 状态与落库
//!
//! 熔断先在**内存**里生效(下一条请求就被挡),再由热设置同步循环([`Breaker::reconcile`])写进
//! `settings` 表。库是跨重启、跨进程的真值,分两个键:
//! - [`STATE_KEY`] 只由 worker 写:熔断时间 + 出事的号。worker 重启后从这里接过熔断 ——
//!   重启不能变成「自动恢复」。
//! - [`RESET_KEY`] 只由 router(管理员点「恢复接单」)写:`reset_at`。worker 下一轮同步看到
//!   `reset_at` 不早于熔断时间就解除,**并清空窗口**(否则旧事件会让它一恢复就再熔断)。
//!   分成两个键是为了让 worker 的读-改-写永远碰不到管理员刚写的恢复(审查 11-09)。
//! - 落库失败时内存保持熔断,宁可多停,下一轮再写。
//!
//! 已知限制:计数窗口在每个 worker 进程内存里。现在只有 worker0 一个 Kiro worker;以后拆成
//! 多个 Kiro worker 时,「全池 30 分钟内 3 个号」会变成「每个进程各自 3 个」,要把窗口挪进库。

use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex, RwLock};

use gw_core::config::pool_breaker::{validate, PoolBreakerConfig, PoolBreakerMode};
pub use gw_store::PoolBreakerScope as Scope;
use serde::{Deserialize, Serialize};

/// 熔断状态(只由 worker 写)。
pub const STATE_KEY: &str = "pool_breaker_state";
/// 手动恢复时间(只由 router 写),值为 `{"reset_at": 毫秒}`。
pub const RESET_KEY: &str = "pool_breaker_reset";
/// 对外客户端返回的统一中性 503 文案（S3）：绝不向 API 调用方泄漏内部通道名（Google AI Ultra 3P / AGY）、
/// 熔断原因或数据库错误细节；详细原因仅保留于内部日志与管理后台 API。
pub const CLIENT_BREAKER_MESSAGE: &str = "服务暂时不可用,请稍后重试";

/// 掉模型事件在计数窗口里至少留这么久(配置的窗口更长时用配置的)。见模块说明。
pub const RESTRICTED_WINDOW_SECS: u64 = 6 * 3600;

/// 某类事件在窗口里留多久(秒)。
pub fn window_secs_for(cfg: &PoolBreakerConfig, kind: EventKind) -> u64 {
    match kind {
        EventKind::ModelRestricted => cfg.window_secs.max(RESTRICTED_WINDOW_SECS),
        EventKind::Suspended
        | EventKind::Downgraded
        | EventKind::GooglePlanClientDisabled => cfg.window_secs,
    }
}

/// 这次熔断按多长的窗口说(含掉模型事件时用它更长的那个窗口)。
pub fn trip_window_secs(trip: &Trip, cfg: &PoolBreakerConfig) -> u64 {
    trip.events.iter().map(|e| window_secs_for(cfg, e.kind)).max().unwrap_or(cfg.window_secs)
}

/// 熔断原因里「出了什么事」的说法:没有掉模型事件时保持原文案。
pub fn trip_what(trip: &Trip) -> &'static str {
    if trip.events.iter().any(|e| e.kind == EventKind::ModelRestricted) {
        "被封、掉 FREE 或掉模型"
    } else {
        "被封或掉 FREE"
    }
}

const BEIJING_OFFSET_MS: i64 = 8 * 3600 * 1000;
const DAY_MS: i64 = 86_400 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// 上游临时封禁(首次)。
    Suspended,
    /// 付费档掉成 FREE。
    Downgraded,
    /// 上游限制该号使用某模型(掉模型)。
    ModelRestricted,
    /// Google AI Ultra 3P 合作方 OAuth 客户端被服务端停用。
    GooglePlanClientDisabled,
}

impl EventKind {
    pub fn label(self) -> &'static str {
        match self {
            EventKind::Suspended => "被封",
            EventKind::Downgraded => "掉 FREE",
            EventKind::ModelRestricted => "掉模型",
            EventKind::GooglePlanClientDisabled => "Google AI Ultra 客户端被服务端停用",
        }
    }
}

/// 一次出事。**落库 / `/health` 的 JSON 形态见 [`EventWire`]**:老版本 router 只认
/// `suspended` / `downgraded` 两种 `kind`,所以掉模型不以新的 `kind` 值写出去。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "EventWire", into = "EventWire")]
pub struct Event {
    pub account: String,
    pub kind: EventKind,
    /// unix 毫秒。
    pub at: i64,
}

/// [`Event`] 的 JSON 形态。掉模型写成 `kind: "suspended"` 加 `model_restricted: true`:
/// 老 router(12-06 之前的二进制)遇到不认识的 `kind` 会让整份 [`StoredState`] 解析失败、
/// 把熔断读成「没熔断」(后台显示错、补货闸门放行);多出来的字段它会忽略,只是把这类事件
/// 显示成「被封」。新版本按标记还原成 [`EventKind::ModelRestricted`]。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct EventWire {
    account: String,
    kind: WireKind,
    at: i64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    model_restricted: bool,
}

/// 老版本就有的两种 `kind` 值;不能再加(见 [`EventWire`])。
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireKind {
    Suspended,
    Downgraded,
    GooglePlanClientDisabled,
}

impl From<Event> for EventWire {
    fn from(e: Event) -> Self {
        let (kind, model_restricted) = match e.kind {
            EventKind::Suspended => (WireKind::Suspended, false),
            EventKind::Downgraded => (WireKind::Downgraded, false),
            EventKind::ModelRestricted => (WireKind::Suspended, true),
            EventKind::GooglePlanClientDisabled => (WireKind::GooglePlanClientDisabled, false),
        };
        EventWire { account: e.account, kind, at: e.at, model_restricted }
    }
}

impl From<EventWire> for Event {
    fn from(w: EventWire) -> Self {
        let kind = match (w.model_restricted, w.kind) {
            (true, _) => EventKind::ModelRestricted,
            (false, WireKind::Suspended) => EventKind::Suspended,
            (false, WireKind::Downgraded) => EventKind::Downgraded,
            (false, WireKind::GooglePlanClientDisabled) => EventKind::GooglePlanClientDisabled,
        };
        Event { account: w.account, kind, at: w.at }
    }
}

/// 库里两个键合起来的视图(见 [`load_stored`])。`tripped_at` 有值且晚于 `reset_at`
/// (或没有 `reset_at`)= 熔断中。恢复只写 [`RESET_KEY`],上次熔断的时间和事件留着供后台展示。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredState {
    #[serde(default)]
    pub tripped_at: Option<i64>,
    #[serde(default)]
    pub events: Vec<Event>,
    #[serde(default)]
    pub reset_at: Option<i64>,
}

impl StoredState {
    pub fn is_tripped(&self) -> bool {
        match (self.tripped_at, self.reset_at) {
            (Some(t), Some(r)) => r < t,
            (Some(_), None) => true,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trip {
    pub at: i64,
    pub events: Vec<Event>,
}

/// [`Breaker::note`] 的结果(调用方据此打日志)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Noted {
    /// 模式 off / 月初掉 FREE / 窗口内已计过这个号。
    Ignored,
    /// 计入窗口,还没到阈值;带窗口内账号数。
    Counted(usize),
    /// 这一个让号池熔断了(enforce)。
    Tripped(Trip),
    /// 已在熔断中,补记一个出事的号。
    AddedToTrip(usize),
    /// observe:本应熔断,只记录。
    WouldTrip(usize),
}

/// [`Breaker::reconcile`] 要调用方做的 IO。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconcile {
    Nothing,
    /// 把这份文档写进库;`notify` = 这次熔断还没发过通知。
    Persist { doc: StoredState, notify: bool },
    /// 从库里接过了熔断(重启 / 别的进程触发)。
    Adopted(Trip),
    /// 管理员恢复了:已解除并清空窗口。
    Reset,
}

/// 纯状态机(无全局、无 IO,测试直接用);进程级实例见下方全局函数。
#[derive(Debug, Default)]
pub struct Breaker {
    window: VecDeque<Event>,
    tripped: Option<Trip>,
    /// 当前这次熔断已原样落库。
    persisted: bool,
    /// 当前这次熔断已发过通知。
    notified: bool,
    pub trips_total: u64,
    pub would_trip_total: u64,
    /// 熔断期间挡掉的请求数(不写请求日志,见 `gates::pool_breaker_gate`)。
    pub blocked_total: u64,
}

impl Breaker {
    pub fn note(&mut self, cfg: &PoolBreakerConfig, account: &str, kind: EventKind, now: i64) -> Noted {
        let strict_issue = kind == EventKind::GooglePlanClientDisabled;
        if cfg.mode == PoolBreakerMode::Off && !strict_issue {
            return Noted::Ignored;
        }
        if kind == EventKind::Downgraded && is_month_start_beijing(now) {
            return Noted::Ignored;
        }
        // 各类事件各自的窗口(掉模型留得更久),所以不能只从队首弹
        self.window.retain(|e| e.at > now - window_secs_for(cfg, e.kind) as i64 * 1000);
        if let Some(existing) = self.window.iter_mut().find(|e| e.account == account) {
            // 同一个号只计一次。但已按封号 / 掉 FREE 记过的号又掉模型时,把它升级成掉模型事件并从现在
            // 起算:否则它按短窗口过期,之后再有两个号掉模型就凑不满 3 个(该熔断不熔断)。
            if kind == EventKind::ModelRestricted && existing.kind != EventKind::ModelRestricted {
                existing.kind = kind;
                existing.at = now;
                if let Some(in_trip) = self.tripped.as_mut().and_then(|t| t.events.iter_mut().find(|e| e.account == account)) {
                    in_trip.kind = kind;
                    self.persisted = false;
                }
            }
            return Noted::Ignored;
        }
        let event = Event { account: account.to_string(), kind, at: now };
        self.window.push_back(event.clone());
        let count = self.window.len();
        if let Some(trip) = self.tripped.as_mut() {
            // 熔断拖得比短窗口久时,这个号可能已经出了窗口、但还在这次熔断的名单里:
            // 不重复列(否则「3 个号」会显示成 4 个),只在种类更具体时升级。
            if let Some(listed) = trip.events.iter_mut().find(|e| e.account == account) {
                if kind == EventKind::ModelRestricted && listed.kind != EventKind::ModelRestricted {
                    listed.kind = kind;
                    self.persisted = false;
                }
                return Noted::Ignored;
            }
            trip.events.push(event);
            self.persisted = false;
            return Noted::AddedToTrip(trip.events.len());
        }
        let threshold = if strict_issue { 1 } else { cfg.threshold as usize };
        if count < threshold {
            return Noted::Counted(count);
        }
        if cfg.mode == PoolBreakerMode::Observe && !strict_issue {
            self.would_trip_total += 1;
            return Noted::WouldTrip(count);
        }
        let trip = Trip { at: now, events: self.window.iter().cloned().collect() };
        self.tripped = Some(trip.clone());
        self.persisted = false;
        self.notified = false;
        self.trips_total += 1;
        Noted::Tripped(trip)
    }

    /// 入口闸门用:enforce 且熔断中才挡(Kiro 模式切到 off/observe 等于临时放行应急口;
    /// Google AI Ultra 3P 客户端停用熔断始终生效,不受 Kiro 开关影响)。
    pub fn blocking(&self, cfg: &PoolBreakerConfig) -> Option<&Trip> {
        let trip = self.tripped.as_ref()?;
        let always_enforce = trip
            .events
            .iter()
            .any(|e| e.kind == EventKind::GooglePlanClientDisabled);
        if always_enforce || cfg.mode == PoolBreakerMode::Enforce {
            Some(trip)
        } else {
            None
        }
    }

    /// 与库内状态对账(每轮热设置同步调用一次)。`db` 为库里读到的文档(没有 = 默认值)。
    pub fn reconcile(&mut self, db: &StoredState) -> Reconcile {
        let Some(trip) = self.tripped.clone() else {
            if db.is_tripped() {
                let trip = Trip { at: db.tripped_at.unwrap_or_default(), events: db.events.clone() };
                self.tripped = Some(trip.clone());
                self.persisted = true;
                // 库里有熔断说明触发方已经处理过通知,这里不重发。
                self.notified = true;
                return Reconcile::Adopted(trip);
            }
            return Reconcile::Nothing;
        };
        if db.is_tripped() && db.tripped_at.is_some_and(|at| at > trip.at) {
            // 管理员曾恢复且库内已发生更新的一代熔断:直接接过新熔断,不拿旧熔断覆盖。
            let newer = Trip { at: db.tripped_at.unwrap_or_default(), events: db.events.clone() };
            self.tripped = Some(newer.clone());
            self.window.clear();
            self.persisted = true;
            self.notified = true;
            return Reconcile::Adopted(newer);
        }
        if db.reset_at.is_some_and(|r| r >= trip.at) {
            self.tripped = None;
            self.window.clear();
            self.persisted = false;
            self.notified = false;
            return Reconcile::Reset;
        }
        let mut trip = trip;
        if db.tripped_at == Some(trip.at) {
            // 同一次熔断(另一个 Kiro worker 接过去后又补记了号):取并集,不互相覆盖。
            // 同一个号两边种类不同时,掉模型优先(它是后发生、更具体的那个;见 `note` 里的升级)。
            let outranks = |a: EventKind, b: EventKind| a == EventKind::ModelRestricted && b != EventKind::ModelRestricted;
            let mut merged = false;
            for e in &db.events {
                match trip.events.iter_mut().find(|x| x.account == e.account) {
                    None => {
                        trip.events.push(e.clone());
                        merged = true;
                    }
                    Some(mine) if outranks(e.kind, mine.kind) => {
                        mine.kind = e.kind;
                        merged = true;
                    }
                    Some(_) => {}
                }
            }
            if merged {
                trip.events.sort_by_key(|e| e.at);
                self.tripped = Some(trip.clone());
            }
            // 库里要有每个号,且不能比内存里的种类弱(内存已升级成掉模型而库里还是封号 → 要重写)。
            let db_has_all = trip
                .events
                .iter()
                .all(|e| db.events.iter().any(|x| x.account == e.account && !outranks(e.kind, x.kind)));
            if db_has_all {
                self.persisted = true;
                // 库里已有这次熔断 = 触发方(本进程或别的 worker)已经处理过通知;
                // 之后本进程因种类升级再重写时不能重发。
                self.notified = true;
                return Reconcile::Nothing;
            }
        }
        // 只写 STATE_KEY 的内容;reset_at 属于 RESET_KEY,不经这里回写。
        let doc = StoredState { tripped_at: Some(trip.at), events: trip.events, reset_at: None };
        Reconcile::Persist { doc, notify: !self.notified }
    }

    /// 调用方写库成功后调用。
    pub fn mark_persisted(&mut self, notified: bool) {
        self.persisted = true;
        if notified {
            self.notified = true;
        }
    }

    pub fn snapshot(&self, cfg: &PoolBreakerConfig) -> serde_json::Value {
        serde_json::json!({
            "mode": gw_core::config::batch_guard::mode_str(cfg.mode),
            "window_secs": cfg.window_secs,
            "threshold": cfg.threshold,
            "restricted_window_secs": window_secs_for(cfg, EventKind::ModelRestricted),
            "tripped": self.tripped.as_ref().map(|t| serde_json::json!({"at": t.at, "events": t.events})),
            "persisted": self.persisted,
            "window": self.window.iter().collect::<Vec<_>>(),
            "trips_total": self.trips_total,
            "would_trip_total": self.would_trip_total,
            "blocked_total": self.blocked_total,
        })
    }
}

/// 北京时间是否为当月 1 日或 2 日(月初订阅到期批量掉档,掉 FREE 不计)。
pub fn is_month_start_beijing(now_ms: i64) -> bool {
    let days = (now_ms + BEIJING_OFFSET_MS).div_euclid(DAY_MS);
    let (_, _, day) = civil_from_days(days);
    day <= 2
}

/// 1970-01-01 起的天数 → (年, 月, 日)。Howard Hinnant 的 civil_from_days。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// unix 毫秒 → 北京时间 `YYYY-MM-DD HH:MM:SS`(告警邮件用)。
pub fn beijing_datetime(ms: i64) -> String {
    let local = ms + BEIJING_OFFSET_MS;
    let (y, m, d) = civil_from_days(local.div_euclid(DAY_MS));
    let secs = local.rem_euclid(DAY_MS) / 1000;
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60)
}

/// 档位是否算付费档(非空且不含 FREE)。
pub fn is_paid_title(title: &str) -> bool {
    let t = title.trim();
    !t.is_empty() && !t.to_ascii_uppercase().contains("FREE")
}

/// 档位是否为 FREE。
pub fn is_free_title(title: &str) -> bool {
    title.to_ascii_uppercase().contains("FREE")
}

/// 熔断时回给客户的说明。
pub fn reject_message(trip: &Trip, cfg: &PoolBreakerConfig) -> String {
    if trip.events.iter().any(|e| e.kind == EventKind::GooglePlanClientDisabled) {
        return "Google AI Ultra 3P 号池熔断:上游 OAuth 客户端被服务端停用，已暂停转发，等待管理员恢复。Google AI Ultra 3P pool circuit breaker is open.".to_string();
    }
    let at = trip.at.div_euclid(1000) + 8 * 3600;
    let (hh, mm) = ((at.rem_euclid(86_400)) / 3600, (at.rem_euclid(3600)) / 60);
    format!(
        "号池熔断:北京时间 {hh:02}:{mm:02} 起 {} 分钟内有 {} 个号{},已暂停接单,等待管理员恢复。Kiro pool circuit breaker is open; requests are paused until an operator resets it.",
        trip_window_secs(trip, cfg) / 60,
        trip.events.len(),
        trip_what(trip)
    )
}

/// webhook 通知正文。Kiro 熔断同 main 原样列出账号 ID(运维据此定位是哪些号触发,审查 S7);
/// 3P(Google Ultra)号以邮箱为标识,对外通知渠道掩码脱敏。
pub fn notify_text(trip: &Trip) -> String {
    if !is_google_plan_trip(trip) {
        return format!("caio 号池熔断,已暂停接单,请到后台查看并手动恢复。{}", describe(trip));
    }
    let pool = pool_label(trip);
    let when = beijing_datetime(trip.at);
    let detail = describe_for_notify(trip);
    format!(
        "caio {pool} 号池熔断,已暂停接单,请到后台查看并手动恢复。时间:{when}(北京时间); {detail}"
    )
}

/// 本次熔断是否 3P(Google Ultra 客户端停用)熔断。
pub fn is_google_plan_trip(trip: &Trip) -> bool {
    trip.events.iter().any(|e| e.kind == EventKind::GooglePlanClientDisabled)
}

fn pool_label(trip: &Trip) -> &'static str {
    if is_google_plan_trip(trip) {
        "Google Ultra 3P"
    } else {
        "Kiro"
    }
}

/// 外部通知用摘要(对账号 ID 脱敏)。
fn describe_for_notify(trip: &Trip) -> String {
    let list: Vec<String> = trip
        .events
        .iter()
        .map(|e| format!("{}({})", super::alert_email::mask_account_id(&e.account), e.kind.label()))
        .collect();
    format!("{} 个号出事:{}", trip.events.len(), list.join("、"))
}

/// 给人看的一句话(日志 / 通知)。
pub fn describe(trip: &Trip) -> String {
    let list: Vec<String> = trip.events.iter().map(|e| format!("{}({})", e.account, e.kind.label())).collect();
    format!("{} 个号出事:{}", trip.events.len(), list.join("、"))
}

// ───────── 进程级实例 ─────────

/// 只有跑 Kiro 号池、且有控制面库的 worker 才打开(启动时 [`enable`])。
///
/// 默认关:cursor / dario worker 用同一个二进制、同一张 settings 表,不打开的话它们也会从库里
/// 接过熔断、把自己的流量一起停掉。测试直接构造 WorkerState 不走启动流程,也就不会让调度器
/// 测试里的封禁事件跨用例累计成一次全局熔断。
static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn enable() {
    ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

static CONFIG: LazyLock<RwLock<PoolBreakerConfig>> = LazyLock::new(|| RwLock::new(PoolBreakerConfig::default()));
static STATE: LazyLock<std::sync::Arc<Mutex<Breaker>>> =
    LazyLock::new(|| std::sync::Arc::new(Mutex::new(Breaker::default())));

#[derive(Debug)]
struct PendingFault {
    account: String,
    generation: Option<i64>,
}

/// 作用域隔离的号池熔断运行时（用于 `Scope::GooglePlan`，不与进程级 Kiro `Default` 实例混用）。
/// 数据库是跨进程真值；watch 世代使熔断前排队的工作即使恰逢管理员恢复，也不会重新发出。
/// 取消只丢弃本地 future/HTTP 流，不声称撤回上游推理。
pub struct Runtime {
    store: std::sync::Arc<gw_store::SqliteStore>,
    scope: Scope,
    state: std::sync::Arc<Mutex<Breaker>>,
    trips: tokio::sync::watch::Sender<u64>,
    /// 连保护性熔断也无法落库时，保持本机暂停，并在原世代重试共享暂停。
    pending_fault: Mutex<Option<PendingFault>>,
}

impl Runtime {
    pub(super) fn new_scoped(
        store: std::sync::Arc<gw_store::SqliteStore>,
        state: std::sync::Arc<Mutex<Breaker>>,
        scope: Scope,
    ) -> anyhow::Result<Self> {
        let doc = load_stored_for(&store, scope)?;
        state.lock().unwrap_or_else(|p| p.into_inner()).reconcile(&doc);
        let (trips, _) = tokio::sync::watch::channel(0);
        Ok(Self { store, scope, state, trips, pending_fault: Mutex::new(None) })
    }

    pub fn sync(&self) {
        self.retry_pending_fault();
        let before = self.state.lock().unwrap_or_else(|p| p.into_inner()).tripped.as_ref().map(|t| t.at);
        if let Some(trip) = sync_breaker_with_store_for(&self.state, &self.store, self.scope) {
            self.dispatch_notify(trip);
        }
        let after = self.state.lock().unwrap_or_else(|p| p.into_inner()).tripped.as_ref().map(|t| t.at);
        if after.is_some() && after != before {
            self.trips.send_modify(|n| *n += 1);
        }
    }

    fn retry_pending_fault(&self) {
        let mut pending = self.pending_fault.lock().unwrap_or_else(|p| p.into_inner());
        let Some(fault) = pending.as_ref() else { return };
        match self.persist_fault(fault) {
            Ok(raw) => {
                let fault = pending.take().unwrap();
                // apply_stored_trip 会再次同步；先移除待提交项并释放锁。
                drop(pending);
                if let Some(raw) = raw {
                    self.apply_stored_trip(&fault.account, fault.generation, &raw);
                }
                // None：原世代已恢复，或共享库已经暂停；外层 sync 采用库中状态。
            }
            Err(error) => {
                tracing::warn!(
                    account = %fault.account,
                    %error,
                    "保护性熔断补交失败，继续本机暂停并等待下一轮同步"
                );
            }
        }
    }

    fn persist_fault(&self, fault: &PendingFault) -> anyhow::Result<Option<String>> {
        match self.scope {
            Scope::GooglePlan => self.store.pause_google_plan_pool_breaker(
                &fault.account,
                fault.generation,
                now_ms(),
            ),
            Scope::Default => Ok(None),
        }
    }

    fn pause_on_persistence_failure(&self, fault: PendingFault) {
        match self.persist_fault(&fault) {
            Ok(Some(raw)) => self.apply_stored_trip(&fault.account, fault.generation, &raw),
            Ok(None) => self.sync(),
            Err(error) => {
                tracing::error!(
                    account = %fault.account,
                    %error,
                    "保护性熔断也无法落库，本机保持暂停直到人工恢复"
                );
                {
                    let mut pending = self.pending_fault.lock().unwrap_or_else(|p| p.into_inner());
                    // 迟到旧调用不能覆盖恢复后新调用留下的待提交暂停。
                    if pending.as_ref().is_none_or(|previous| fault.generation >= previous.generation) {
                        *pending = Some(fault);
                    }
                }
                self.trips.send_modify(|n| *n += 1);
                self.sync();
            }
        }
    }

    fn dispatch_notify(&self, trip: Trip) {
        super::alert_email::spawn_trip_alert(&trip, &current());
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let store = self.store.clone();
            let text = notify_text(&trip);
            handle.spawn(async move { send_notify(&store, text).await });
        }
    }

    /// 只读检查本号池熔断器是否处于阻断态并返回拒绝文案（不递增 `blocked_total`）。
    pub fn blocking_message_peek(&self) -> Option<String> {
        self.sync();
        if self.pending_fault.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
            return Some("账号异常累计与熔断状态写入失败，已暂停转发，等待管理员恢复".into());
        }
        if load_stored_for(&self.store, self.scope).is_err() {
            return Some("熔断状态暂不可读，已暂停转发，等待管理员检查".into());
        }
        let cfg = current();
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.blocking(&cfg).map(|trip| reject_message(trip, &cfg))
    }

    /// 实际因本号池熔断返回 503 拒绝时记账一次 `blocked_total`。
    pub fn note_blocked(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.blocked_total += 1;
    }

    pub fn blocking_message(&self) -> Option<String> {
        self.sync();
        if self.pending_fault.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
            return Some("账号异常累计与熔断状态写入失败，已暂停转发，等待管理员恢复".into());
        }
        if load_stored_for(&self.store, self.scope).is_err() {
            return Some("熔断状态暂不可读，已暂停转发，等待管理员检查".into());
        }
        let cfg = current();
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let message = state.blocking(&cfg).map(|trip| reject_message(trip, &cfg))?;
        state.blocked_total += 1;
        Some(message)
    }

    pub fn refusal_generation(&self) -> Result<Option<i64>, gw_core::error::UpstreamError> {
        self.store.pool_breaker_generation(self.scope).map_err(|e| {
            tracing::error!(error = %e, "账号保护的恢复世代不可读，暂停本次转发");
            paused_error()
        })
    }

    pub fn note_issue(&self, account: &str, issue: gw_core::error::AccountIssue, generation: Option<i64>) {
        if self.scope != Scope::GooglePlan || issue != gw_core::error::AccountIssue::Suspended {
            return;
        }
        match self
            .store
            .pause_google_plan_pool_breaker(account, generation, now_ms())
        {
            Ok(Some(raw)) => {
                self.apply_stored_trip(account, generation, &raw);
            }
            Ok(None) => {
                // 管理员恢复之前发起的旧调用，或共享库中已处于本世代熔断态。
                self.sync();
            }
            Err(error) => {
                tracing::error!(
                    account,
                    %error,
                    "GooglePlan 号池熔断落库失败，按 fail-closed 保护性熔断"
                );
                self.pause_on_persistence_failure(PendingFault {
                    account: account.to_string(),
                    generation,
                });
            }
        }
    }

    fn apply_stored_trip(&self, account: &str, generation: Option<i64>, raw: &str) {
        // 写事务已原子锁定共享闸门；沿用本机状态、取消和通知。
        if self.store.pool_breaker_generation(self.scope).ok() != Some(generation) {
            self.sync();
            return;
        }
        let doc: StoredState = serde_json::from_str(raw).expect("store constructs breaker state");
        let trip = Trip { at: doc.tripped_at.unwrap(), events: doc.events.clone() };
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.reconcile(&doc);
            state.mark_persisted(true);
        }
        self.trips.send_modify(|n| *n += 1);
        tracing::error!(account, "号池熔断：账号保护已落库，立即停止转发");
        self.dispatch_notify(trip);
        self.sync();
    }

    pub async fn run<T>(&self, future: impl std::future::Future<Output = T>) -> Result<T, gw_core::error::UpstreamError> {
        let mut trips = self.trips.subscribe();
        if self.blocking_message().is_some() {
            return Err(paused_error());
        }
        tokio::select! {
            biased;
            _ = trips.changed() => Err(paused_error()),
            result = future => Ok(result),
        }
    }

    /// 与 [`Self::run`] 相同的在途取消语义，但入口预检只读不递增 `blocked_total`
    /// （供双通道回落等由外层在最终 503 统一记账的路径使用）。
    pub async fn run_peek<T>(&self, future: impl std::future::Future<Output = T>) -> Result<T, gw_core::error::UpstreamError> {
        let mut trips = self.trips.subscribe();
        if self.blocking_message_peek().is_some() {
            return Err(paused_error());
        }
        tokio::select! {
            biased;
            _ = trips.changed() => Err(paused_error()),
            result = future => Ok(result),
        }
    }

    /// 流中等待只订阅取消通知；每个 SSE 分片不重复查询 SQLite。
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.trips.subscribe()
    }

    pub async fn wait<T>(
        &self,
        trips: &mut tokio::sync::watch::Receiver<u64>,
        future: impl std::future::Future<Output = T>,
    ) -> Result<T, gw_core::error::UpstreamError> {
        if trips.has_changed().unwrap_or(false)
            || self.pending_fault.lock().unwrap_or_else(|p| p.into_inner()).is_some()
            || self.state.lock().unwrap_or_else(|p| p.into_inner()).tripped.is_some()
        {
            return Err(paused_error());
        }
        tokio::select! {
            biased;
            _ = trips.changed() => Err(paused_error()),
            result = future => Ok(result),
        }
    }

    /// 只读检查本号池熔断器是否处于阻断态（与 `blocking_message` 同口径，不递增 `blocked_total`）。
    pub fn is_blocking(&self) -> bool {
        self.sync();
        if self.pending_fault.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
            return true;
        }
        if load_stored_for(&self.store, self.scope).is_err() {
            return true;
        }
        let cfg = current();
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.blocking(&cfg).is_some()
    }

    /// 返回本 `Runtime` 自身的独立熔断快照（供嵌入式 3P 等多实例场景独立暴露，不依赖进程级全局 `STATE`）。
    pub fn snapshot(&self) -> serde_json::Value {
        let cfg = current();
        let mut v = self.state.lock().unwrap_or_else(|p| p.into_inner()).snapshot(&cfg);
        v["enabled"] = serde_json::json!(true);
        v["scope"] = serde_json::json!(match self.scope {
            Scope::GooglePlan => "google_plan",
            Scope::Default => "default",
        });
        v
    }
}

pub fn paused_error() -> gw_core::error::UpstreamError {
    gw_core::error::UpstreamError::new(
        gw_core::error::UpstreamErrorKind::Overloaded,
        "号池已熔断，等待管理员恢复",
    )
    .with_status(503)
    .with_delivery(gw_core::error::RequestDelivery::Unknown)
    .as_collateral_failure()
}

pub fn set_config(cfg: &PoolBreakerConfig) -> Result<(), String> {
    validate(cfg)?;
    *CONFIG.write().unwrap_or_else(|p| p.into_inner()) = cfg.clone();
    Ok(())
}

pub fn current() -> PoolBreakerConfig {
    CONFIG.read().unwrap_or_else(|p| p.into_inner()).clone()
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
thread_local! {
    /// 测试里本线程调用过的 [`note`](进程级熔断器默认关着,测试不去开它,免得跨用例累计)。
    static NOTED_FOR_TEST: std::cell::RefCell<Vec<(String, EventKind)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// 取走并清空本线程记下的 [`note`] 调用。
#[cfg(test)]
pub fn take_noted_for_test() -> Vec<(String, EventKind)> {
    NOTED_FOR_TEST.with(|n| std::mem::take(&mut *n.borrow_mut()))
}

/// 记一次出事(调度器 / 额度轮询调用;只更新内存,不做 IO)。
pub fn note(account: &str, kind: EventKind) {
    #[cfg(test)]
    NOTED_FOR_TEST.with(|n| n.borrow_mut().push((account.to_string(), kind)));
    if !enabled() {
        return;
    }
    let cfg = current();
    let result = STATE.lock().unwrap_or_else(|p| p.into_inner()).note(&cfg, account, kind, now_ms());
    match result {
        Noted::Ignored => {}
        Noted::Counted(n) => tracing::warn!(account, kind = kind.label(), n, threshold = cfg.threshold,
            "号池熔断计数:{} 分钟内第 {n} 个号出事", window_secs_for(&cfg, kind) / 60),
        Noted::AddedToTrip(n) => tracing::error!(account, kind = kind.label(), n, "号池熔断中:又一个号出事"),
        Noted::WouldTrip(n) => tracing::warn!(account, kind = kind.label(), n,
            "号池熔断(observe):本应熔断,只记录不暂停"),
        Noted::Tripped(trip) => tracing::error!("号池熔断:已暂停接单,等待人工恢复。{}", describe(&trip)),
    }
}

/// 入口闸门:熔断中(且 enforce)返回回给客户的说明。
pub fn blocking_message() -> Option<String> {
    if !enabled() {
        return None;
    }
    let cfg = current();
    let mut st = STATE.lock().unwrap_or_else(|p| p.into_inner());
    let message = st.blocking(&cfg).map(|trip| reject_message(trip, &cfg))?;
    st.blocked_total += 1;
    // 每条都打日志会刷屏;第一条和之后每 200 条打一次。
    if st.blocked_total % 200 == 1 {
        tracing::warn!(blocked_total = st.blocked_total, "号池熔断中:已拒绝请求(503)");
    }
    Some(message)
}

pub fn snapshot() -> serde_json::Value {
    let cfg = current();
    let mut v = STATE.lock().unwrap_or_else(|p| p.into_inner()).snapshot(&cfg);
    v["enabled"] = serde_json::json!(enabled());
    v["scope"] = serde_json::json!("default");
    v
}

/// 与库对账并执行 IO(热设置同步循环里调用)。返回要通知的熔断(这次熔断第一次落库时才有,
/// 每次熔断恰好一次;调用方异步发 webhook 与告警邮件)。
pub fn sync_with_store(store: &gw_store::SqliteStore) -> Option<Trip> {
    sync_breaker_with_store(&STATE, store)
}

/// 读库里两个键并合成一份视图(worker 对账、router 管理接口共用)。
/// 默认作用域(Kiro)文档坏了按空处理并记日志:worker 侧会用内存状态把坏文档覆盖掉。
pub fn load_stored(store: &gw_store::SqliteStore) -> anyhow::Result<StoredState> {
    load_stored_for(store, Scope::Default)
}

/// 按作用域读库内状态与恢复时间戳。
/// `Scope::GooglePlan` 采用 fail-closed 严格解析，避免状态或恢复键损坏时误放行。
pub fn load_stored_for(store: &gw_store::SqliteStore, scope: Scope) -> anyhow::Result<StoredState> {
    let mut doc = match store.get_kv(scope.state_key())? {
        Some(raw) => match serde_json::from_str::<StoredState>(&raw) {
            Ok(doc) => doc,
            Err(e) if scope == Scope::Default => {
                tracing::error!("号池熔断:库内状态解析失败(按空处理): {e}");
                StoredState::default()
            }
            Err(e) => return Err(anyhow::anyhow!("号池熔断状态解析失败: {e}")),
        },
        None => StoredState::default(),
    };
    doc.reset_at = match store.get_kv(scope.reset_key())? {
        Some(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(v) => v.get("reset_at").and_then(serde_json::Value::as_i64),
            Err(_) if scope == Scope::Default => None,
            Err(e) => return Err(anyhow::anyhow!("号池熔断恢复键解析失败: {e}")),
        },
        None => None,
    };
    Ok(doc)
}

/// 管理员恢复:写默认作用域恢复键(worker 从不写它,恢复不会被覆盖)。
pub fn write_reset(store: &gw_store::SqliteStore, at: i64) -> anyhow::Result<()> {
    write_reset_for(store, Scope::Default, at)
}

/// 管理员按作用域恢复号池熔断。
pub fn write_reset_for(store: &gw_store::SqliteStore, scope: Scope, at: i64) -> anyhow::Result<()> {
    store.reset_pool_breaker(scope, at)
}

/// 管理员条件 CAS 恢复号池熔断（世代不匹配时返回 `Conflict` 拒绝抹除新熔断）。
#[allow(dead_code)]
pub fn reset_if_version(
    store: &gw_store::SqliteStore,
    scope: Scope,
    expected: &gw_store::PoolBreakerVersion,
    at: i64,
) -> anyhow::Result<gw_store::ResetPoolBreakerOutcome> {
    store.reset_pool_breaker_if_version(scope, expected, at)
}

fn sync_breaker_with_store(state: &Mutex<Breaker>, store: &gw_store::SqliteStore) -> Option<Trip> {
    sync_breaker_with_store_for(state, store, Scope::Default)
}

fn sync_breaker_with_store_for(
    state: &Mutex<Breaker>,
    store: &gw_store::SqliteStore,
    scope: Scope,
) -> Option<Trip> {
    let db = match load_stored_for(store, scope) {
        Ok(doc) => doc,
        Err(e) => {
            // 读不到库就什么都不改:内存熔断照常挡,也不会因此误恢复。
            tracing::warn!(?scope, "号池熔断:读库失败,本轮跳过对账: {e}");
            return None;
        }
    };
    let action = state.lock().unwrap_or_else(|p| p.into_inner()).reconcile(&db);
    match action {
        Reconcile::Nothing => None,
        Reconcile::Adopted(trip) => {
            tracing::error!(?scope, "号池熔断:从库里恢复熔断状态,继续暂停接单。{}", describe(&trip));
            None
        }
        Reconcile::Reset => {
            tracing::warn!(?scope, "号池熔断:管理员已恢复,重新接单(窗口已清空)");
            None
        }
        Reconcile::Persist { doc, notify } => {
            let raw = match serde_json::to_string(&doc) {
                Ok(raw) => raw,
                Err(e) => {
                    tracing::error!(?scope, "号池熔断:状态序列化失败: {e}");
                    return None;
                }
            };
            let persisted = match store.persist_pool_breaker_state(scope, &raw) {
                Ok(true) => true,
                Ok(false) => {
                    // 库内已有更新一代熔断或已被管理员恢复:不覆盖,等下轮对账采纳库中真值。
                    return None;
                }
                Err(e) => {
                    // 默认(Kiro)作用域允许用内存活熔断覆盖库内损坏的 JSON 文档。
                    let corrupt_default = scope == Scope::Default
                        && store
                            .get_kv(scope.state_key())
                            .ok()
                            .flatten()
                            .is_some_and(|existing| {
                                serde_json::from_str::<StoredState>(&existing).is_err()
                            });
                    if corrupt_default {
                        match store.upsert_kv(scope.state_key(), &raw) {
                            Ok(()) => true,
                            Err(e2) => {
                                tracing::error!(?scope, "号池熔断:覆盖损坏文档失败(内存仍熔断,下一轮重试): {e2}");
                                false
                            }
                        }
                    } else {
                        tracing::error!(?scope, "号池熔断:写库失败(内存仍熔断,下一轮重试): {e}");
                        false
                    }
                }
            };
            if !persisted {
                return None;
            }
            state.lock().unwrap_or_else(|p| p.into_inner()).mark_persisted(notify);
            notify.then(|| Trip { at: doc.tripped_at.unwrap_or_default(), events: doc.events })
        }
    }
}

/// 熔断通知地址(webhook)在 `settings` 表里的键,值就是地址本身。没有后台入口,需要时直接写库。
pub const NOTIFY_URL_KEY: &str = "pool_breaker_notify_url";
/// 2026-12 之前通知地址寄存在自动补货的参数里(`restock_params.notify_url`);补货已下线,
/// 新键没填时仍读它,免得已经配好的地址悄悄失效。
const LEGACY_NOTIFY_PARAMS_KEY: &str = "restock_params";

fn notify_url(store: &gw_store::SqliteStore) -> String {
    let direct = store.get_kv(NOTIFY_URL_KEY).ok().flatten().map(|s| s.trim().trim_matches('"').to_string()).unwrap_or_default();
    if !direct.is_empty() {
        return direct;
    }
    store
        .get_kv(LEGACY_NOTIFY_PARAMS_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.get("notify_url").and_then(|u| u.as_str()).map(|u| u.trim().to_string()))
        .unwrap_or_default()
}

/// 熔断通知(webhook)。没填地址就只有日志、`/health`、后台横幅和告警邮件/Qmsg。
/// 发送失败只记日志,绝不影响熔断本身。
///
/// 兼容旧版配置：
/// - 若 `pool_breaker_notify_url` 与独立 Qmsg 通道指向同一端点，跳过重复投递；
/// - 若旧通知地址仍指向 Qmsg 官方端点，自动经 `notify::send_qmsg` 发送表单消息。
pub async fn send_notify(store: &gw_store::SqliteStore, text: String) {
    let url = notify_url(store);
    if url.is_empty() {
        tracing::info!("号池熔断:未配置通知地址(settings 表 pool_breaker_notify_url),只记日志");
        return;
    }
    let client_res = if crate::notify::is_qmsg_url(&url) {
        crate::notify::build_qmsg_http_client()
    } else {
        reqwest::Client::builder().timeout(std::time::Duration::from_secs(8)).build()
    };
    let http = match client_res {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("号池熔断:通知客户端构造失败: {e}");
            return;
        }
    };
    let dedicated_qmsg = super::alert_qmsg::configured_url();
    match send_notify_url(&http, &url, &text, dedicated_qmsg.as_deref()).await {
        Ok(true) => tracing::info!("号池熔断:已发通知"),
        Ok(false) => tracing::info!("号池熔断:旧通知地址与独立 Qmsg 通道同端点,已跳过重复投递"),
        // 地址里带着机器人 key,`notify::send` / `send_qmsg` 已经把它从错误里剥掉了。
        Err(e) => tracing::warn!("号池熔断:通知发送失败: {e}"),
    }
}

async fn send_notify_url(
    http: &reqwest::Client,
    url: &str,
    text: &str,
    dedicated_qmsg_url: Option<&str>,
) -> Result<bool, String> {
    if dedicated_qmsg_url.is_some_and(|q| crate::notify::same_notify_endpoint(q, url)) {
        return Ok(false);
    }
    if crate::notify::is_qmsg_url(url) {
        crate::notify::send_qmsg(http, url, text, None).await?;
        return Ok(true);
    }
    let payload = serde_json::json!({"event": "pool_breaker", "ts": now_ms() / 1000});
    crate::notify::send(http, url, text, payload).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;
    /// 2026-11-09 10:00 北京时间。
    const T0: i64 = 1_794_189_600_000;

    fn cfg(mode: PoolBreakerMode) -> PoolBreakerConfig {
        PoolBreakerConfig { mode, ..PoolBreakerConfig::default() }
    }

    #[test]
    fn beijing_datetime_formats_wall_clock() {
        assert_eq!(beijing_datetime(T0), "2026-11-09 10:00:00");
        assert_eq!(beijing_datetime(T0 + 14 * 3_600_000 + 61_000), "2026-11-10 00:01:01", "跨北京日界");
        assert_eq!(beijing_datetime(0), "1970-01-01 08:00:00");
    }

    #[test]
    fn third_distinct_account_in_window_trips() {
        let c = cfg(PoolBreakerMode::Enforce);
        let mut b = Breaker::default();
        assert_eq!(b.note(&c, "a", EventKind::Suspended, T0), Noted::Counted(1));
        assert_eq!(b.note(&c, "a", EventKind::Downgraded, T0 + MIN), Noted::Ignored, "同一个号窗口内只计一次");
        assert_eq!(b.note(&c, "b", EventKind::Downgraded, T0 + 2 * MIN), Noted::Counted(2));
        assert!(b.blocking(&c).is_none());
        let Noted::Tripped(trip) = b.note(&c, "c", EventKind::Suspended, T0 + 29 * MIN) else { panic!() };
        assert_eq!(trip.events.len(), 3);
        assert_eq!(b.blocking(&c).unwrap().at, T0 + 29 * MIN);
        assert_eq!(b.note(&c, "d", EventKind::Suspended, T0 + 30 * MIN), Noted::AddedToTrip(4));
    }

    const HOUR: i64 = 60 * MIN;

    #[test]
    fn model_restrictions_spread_over_hours_still_trip() {
        // 12-06 实况:掉模型要等下一条请求派到该号才发现,前 3 个号散在 53 分钟里(06:07/06:34/07:00),
        // 按 30 分钟窗口一次都不会熔断。掉模型事件留 6 小时。
        let c = cfg(PoolBreakerMode::Enforce);
        let mut b = Breaker::default();
        assert_eq!(b.note(&c, "a", EventKind::ModelRestricted, T0), Noted::Counted(1));
        assert_eq!(b.note(&c, "a", EventKind::ModelRestricted, T0 + 5 * MIN), Noted::Ignored, "同一个号换个模型再撞不重复计");
        assert_eq!(b.note(&c, "b", EventKind::ModelRestricted, T0 + 27 * MIN), Noted::Counted(2));
        let Noted::Tripped(trip) = b.note(&c, "c", EventKind::ModelRestricted, T0 + 53 * MIN) else { panic!("第 3 个号应熔断") };
        assert_eq!(trip.events.len(), 3);
        assert_eq!(trip_window_secs(&trip, &c), RESTRICTED_WINDOW_SECS);
        assert_eq!(trip_what(&trip), "被封、掉 FREE 或掉模型");
        let msg = reject_message(&trip, &c);
        assert!(msg.contains("360 分钟内有 3 个号被封、掉 FREE 或掉模型"), "{msg}");
    }

    #[test]
    fn suspended_account_upgrades_when_it_later_loses_a_model() {
        // 二轮审查的场景:A 先被封(30 分钟窗口),5 分钟后又掉模型;40、50 分钟时 B、C 掉模型。
        // A 必须按掉模型的 6 小时窗口留着,C 是第 3 个 → 熔断。
        let c = cfg(PoolBreakerMode::Enforce);
        let mut b = Breaker::default();
        assert_eq!(b.note(&c, "a", EventKind::Suspended, T0), Noted::Counted(1));
        assert_eq!(b.note(&c, "a", EventKind::ModelRestricted, T0 + 5 * MIN), Noted::Ignored, "同一个号不重复计数");
        assert_eq!(b.note(&c, "b", EventKind::ModelRestricted, T0 + 40 * MIN), Noted::Counted(2), "A 升级后没有按 30 分钟过期");
        let Noted::Tripped(trip) = b.note(&c, "c", EventKind::ModelRestricted, T0 + 50 * MIN) else { panic!("第 3 个号应熔断") };
        assert!(trip.events.iter().all(|e| e.kind == EventKind::ModelRestricted), "{trip:?}");
        // 反过来不降级:掉模型的号之后又被封,仍按掉模型留 6 小时
        let mut b = Breaker::default();
        b.note(&c, "a", EventKind::ModelRestricted, T0);
        assert_eq!(b.note(&c, "a", EventKind::Suspended, T0 + 5 * MIN), Noted::Ignored);
        assert_eq!(b.note(&c, "b", EventKind::ModelRestricted, T0 + 2 * HOUR), Noted::Counted(2));
    }

    #[test]
    fn upgrade_during_trip_is_persisted_and_reconcile_keeps_the_stronger_kind() {
        let c = cfg(PoolBreakerMode::Enforce);
        let mut b = Breaker::default();
        b.note(&c, "a", EventKind::Suspended, T0);
        b.note(&c, "b", EventKind::Suspended, T0 + MIN);
        let Noted::Tripped(trip) = b.note(&c, "c", EventKind::Suspended, T0 + 2 * MIN) else { panic!("应熔断") };
        let stored = StoredState { tripped_at: Some(trip.at), events: trip.events.clone(), reset_at: None };
        assert_eq!(b.reconcile(&stored), Reconcile::Nothing, "库与内存一致");
        // 熔断中 a 又掉模型:内存升级,库里还是「被封」→ 必须重写,而不是因为「号已在库里」就当作已落库
        assert_eq!(b.note(&c, "a", EventKind::ModelRestricted, T0 + 3 * MIN), Noted::Ignored);
        let Reconcile::Persist { doc, notify } = b.reconcile(&stored) else { panic!("种类升级后要重新落库") };
        assert!(!notify, "同一次熔断已经在库里(通知发过了),升级重写不能再发一次");
        assert_eq!(doc.events.iter().find(|e| e.account == "a").map(|e| e.kind), Some(EventKind::ModelRestricted));
        assert_eq!(doc.events.len(), 3);
        // 另一个 worker 接手:库里 a 是掉模型、内存里是被封 → 采用库里更强的种类,不把它写回成被封
        let mut other = Breaker::default();
        other.note(&c, "a", EventKind::Suspended, T0);
        other.note(&c, "b", EventKind::Suspended, T0 + MIN);
        let Noted::Tripped(t2) = other.note(&c, "c", EventKind::Suspended, T0 + 2 * MIN) else { panic!("应熔断") };
        assert_eq!(t2.at, trip.at);
        assert_eq!(other.reconcile(&doc), Reconcile::Nothing);
        assert_eq!(other.blocking(&c).unwrap().events.iter().find(|e| e.account == "a").map(|e| e.kind), Some(EventKind::ModelRestricted));
    }

    #[test]
    fn account_already_in_trip_is_not_listed_twice() {
        // 熔断 40 分钟后(a 已出 30 分钟窗口)a 又掉模型:名单里还是 3 个号,a 升级为掉模型
        let c = cfg(PoolBreakerMode::Enforce);
        let mut b = Breaker::default();
        b.note(&c, "a", EventKind::Suspended, T0);
        b.note(&c, "b", EventKind::Suspended, T0 + MIN);
        assert!(matches!(b.note(&c, "c", EventKind::Suspended, T0 + 2 * MIN), Noted::Tripped(_)));
        assert_eq!(b.note(&c, "a", EventKind::ModelRestricted, T0 + 40 * MIN), Noted::Ignored);
        assert_eq!(b.note(&c, "b", EventKind::Suspended, T0 + 41 * MIN), Noted::Ignored);
        let trip = b.blocking(&c).unwrap();
        assert_eq!(trip.events.len(), 3, "{trip:?}");
        assert_eq!(trip.events.iter().find(|e| e.account == "a").map(|e| e.kind), Some(EventKind::ModelRestricted));
        assert_eq!(trip.events.iter().find(|e| e.account == "b").map(|e| e.kind), Some(EventKind::Suspended));
        // 新号照常补记
        assert_eq!(b.note(&c, "d", EventKind::ModelRestricted, T0 + 42 * MIN), Noted::AddedToTrip(4));
    }

    #[test]
    fn model_restriction_expires_after_its_own_window() {
        let c = cfg(PoolBreakerMode::Enforce);
        let mut b = Breaker::default();
        b.note(&c, "a", EventKind::ModelRestricted, T0);
        b.note(&c, "b", EventKind::ModelRestricted, T0 + 3 * HOUR);
        // a 已过 6 小时:只剩 b、c 两个
        assert_eq!(b.note(&c, "c", EventKind::ModelRestricted, T0 + 6 * HOUR), Noted::Counted(2));
        assert!(b.blocking(&c).is_none());
    }

    #[test]
    fn suspended_keeps_short_window_alongside_restrictions() {
        let c = cfg(PoolBreakerMode::Enforce);
        // 封号仍按配置的 30 分钟:隔 40 分钟的 3 次封号不熔断(原行为不变)
        let mut b = Breaker::default();
        b.note(&c, "a", EventKind::Suspended, T0);
        b.note(&c, "b", EventKind::Suspended, T0 + 40 * MIN);
        assert_eq!(b.note(&c, "c", EventKind::Suspended, T0 + 80 * MIN), Noted::Counted(1));
        // 混合:2 小时前的掉模型还在窗口里,加上 30 分钟内的 2 个封号 = 3 个
        let mut b = Breaker::default();
        b.note(&c, "r", EventKind::ModelRestricted, T0);
        assert_eq!(b.note(&c, "s1", EventKind::Suspended, T0 + 2 * HOUR), Noted::Counted(2));
        assert!(matches!(b.note(&c, "s2", EventKind::Suspended, T0 + 2 * HOUR + 10 * MIN), Noted::Tripped(_)));
    }

    #[test]
    fn restricted_window_never_shorter_than_configured() {
        let mut c = cfg(PoolBreakerMode::Enforce);
        assert_eq!(window_secs_for(&c, EventKind::ModelRestricted), RESTRICTED_WINDOW_SECS);
        assert_eq!(window_secs_for(&c, EventKind::Suspended), c.window_secs);
        c.window_secs = 12 * 3600;
        assert_eq!(window_secs_for(&c, EventKind::ModelRestricted), 12 * 3600, "配置的窗口更长时用配置的");
        // 没有掉模型事件的熔断,文案与窗口保持原样
        let trip = Trip { at: T0, events: vec![Event { account: "a".into(), kind: EventKind::Suspended, at: T0 }] };
        assert_eq!(trip_what(&trip), "被封或掉 FREE");
        assert_eq!(trip_window_secs(&trip, &cfg(PoolBreakerMode::Enforce)), DEFAULT_TEST_WINDOW);
    }

    const DEFAULT_TEST_WINDOW: u64 = gw_core::config::pool_breaker::DEFAULT_WINDOW_SECS;

    #[test]
    fn model_restricted_kind_round_trips_in_stored_state() {
        let doc = StoredState {
            tripped_at: Some(T0),
            events: vec![
                Event { account: "a".into(), kind: EventKind::ModelRestricted, at: T0 },
                Event { account: "b".into(), kind: EventKind::Suspended, at: T0 + 1 },
                Event { account: "c".into(), kind: EventKind::Downgraded, at: T0 + 2 },
            ],
            reset_at: None,
        };
        let raw = serde_json::to_string(&doc).unwrap();
        assert_eq!(serde_json::from_str::<StoredState>(&raw).unwrap(), doc);
        // 没有掉模型的事件,写出去的字节与改动前完全一样(不多字段)
        let plain = serde_json::to_string(&Event { account: "b".into(), kind: EventKind::Suspended, at: 5 }).unwrap();
        assert_eq!(plain, r#"{"account":"b","kind":"suspended","at":5}"#);
        // 改动前写下的文档照常读
        let old: StoredState = serde_json::from_str(
            r#"{"tripped_at":7,"events":[{"account":"x","kind":"downgraded","at":7}],"reset_at":null}"#,
        )
        .unwrap();
        assert_eq!(old.events, vec![Event { account: "x".into(), kind: EventKind::Downgraded, at: 7 }]);
    }

    /// 12-06 之前的 router 二进制里的类型(原样照抄:两种 kind、无未知字段处理)。
    /// 新 worker 写出的熔断状态与 `/health` 快照必须能被它读出来,否则老 router 会把熔断读成没熔断。
    mod legacy_reader {
        use serde::Deserialize;

        #[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum EventKind {
            Suspended,
            Downgraded,
        }

        #[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
        pub struct Event {
            pub account: String,
            pub kind: EventKind,
            pub at: i64,
        }

        #[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
        pub struct StoredState {
            #[serde(default)]
            pub tripped_at: Option<i64>,
            #[serde(default)]
            pub events: Vec<Event>,
            #[serde(default)]
            pub reset_at: Option<i64>,
        }
    }

    #[test]
    fn legacy_router_can_read_state_with_model_restrictions() {
        let c = cfg(PoolBreakerMode::Enforce);
        let mut b = Breaker::default();
        b.note(&c, "a", EventKind::ModelRestricted, T0);
        b.note(&c, "b", EventKind::Suspended, T0 + MIN);
        let Noted::Tripped(trip) = b.note(&c, "c", EventKind::ModelRestricted, T0 + 2 * MIN) else { panic!("应熔断") };
        // ① 落库文档(老 router 的补货闸门 / 后台状态读它)
        let raw = serde_json::to_string(&StoredState { tripped_at: Some(trip.at), events: trip.events.clone(), reset_at: None }).unwrap();
        assert!(!raw.contains("kind\":\"model_restricted"), "{raw}");
        let old: legacy_reader::StoredState = serde_json::from_str(&raw).expect("老 router 必须能解析");
        assert_eq!(old.tripped_at, Some(trip.at));
        assert_eq!(old.events.len(), 3);
        assert_eq!(old.events[0], legacy_reader::Event { account: "a".into(), kind: legacy_reader::EventKind::Suspended, at: T0 });
        // ② /health 快照里的 tripped.events 与 window(老 router 的 live_trip_of 整个数组一次解析)
        let snap = b.snapshot(&c);
        let live: Vec<legacy_reader::Event> = serde_json::from_value(snap["tripped"]["events"].clone()).expect("老 router 必须能解析");
        assert_eq!(live.len(), 3);
        let _: Vec<legacy_reader::Event> = serde_json::from_value(snap["window"].clone()).expect("窗口也要能解析");
        // ③ 新版本读回去能还原出掉模型
        let back: StoredState = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.events, trip.events);
        assert_eq!(back.events[0].kind, EventKind::ModelRestricted);
    }

    #[test]
    fn events_older_than_window_expire() {
        let c = cfg(PoolBreakerMode::Enforce);
        let mut b = Breaker::default();
        b.note(&c, "a", EventKind::Suspended, T0);
        b.note(&c, "b", EventKind::Suspended, T0 + MIN);
        // a 已过 30 分钟窗口:b、c 两个,不熔断。
        assert_eq!(b.note(&c, "c", EventKind::Suspended, T0 + 30 * MIN), Noted::Counted(2));
        assert!(b.blocking(&c).is_none());
    }

    #[test]
    fn observe_and_off_never_block() {
        let mut b = Breaker::default();
        let o = cfg(PoolBreakerMode::Observe);
        b.note(&o, "a", EventKind::Suspended, T0);
        b.note(&o, "b", EventKind::Suspended, T0);
        assert_eq!(b.note(&o, "c", EventKind::Suspended, T0), Noted::WouldTrip(3));
        assert!(b.blocking(&o).is_none());
        let off = cfg(PoolBreakerMode::Off);
        assert_eq!(b.note(&off, "d", EventKind::Suspended, T0), Noted::Ignored);
    }

    #[test]
    fn switching_mode_off_releases_the_gate_without_forgetting() {
        let e = cfg(PoolBreakerMode::Enforce);
        let mut b = Breaker::default();
        for a in ["a", "b", "c"] {
            b.note(&e, a, EventKind::Suspended, T0);
        }
        assert!(b.blocking(&e).is_some());
        assert!(b.blocking(&cfg(PoolBreakerMode::Off)).is_none(), "应急口:切 off 立即放行");
        assert!(b.blocking(&e).is_some(), "切回 enforce 仍在熔断,只能手动恢复");
    }

    #[test]
    fn month_start_downgrades_do_not_count_but_suspends_do() {
        // 2026-12-01 00:30 北京 = 2026-11-30 16:30 UTC。
        let dec1 = 1_796_056_200_000;
        assert!(is_month_start_beijing(dec1));
        assert!(is_month_start_beijing(dec1 + 47 * 60 * MIN), "12-02 23:30 仍算月初");
        assert!(!is_month_start_beijing(dec1 + 48 * 60 * MIN), "12-03 00:30 不算");
        assert!(!is_month_start_beijing(dec1 - 60 * MIN), "11-30 23:30 不算");
        let c = cfg(PoolBreakerMode::Enforce);
        let mut b = Breaker::default();
        assert_eq!(b.note(&c, "a", EventKind::Downgraded, dec1), Noted::Ignored);
        assert_eq!(b.note(&c, "b", EventKind::Suspended, dec1), Noted::Counted(1));
    }

    #[test]
    fn trip_persists_then_reset_clears_window() {
        let c = cfg(PoolBreakerMode::Enforce);
        let mut b = Breaker::default();
        for a in ["a", "b", "c"] {
            b.note(&c, a, EventKind::Suspended, T0);
        }
        // 第一轮:库里没有 → 要求写库并通知。
        let Reconcile::Persist { doc, notify } = b.reconcile(&StoredState::default()) else { panic!() };
        assert!(notify && doc.is_tripped() && doc.events.len() == 3);
        b.mark_persisted(true);
        assert_eq!(b.reconcile(&doc), Reconcile::Nothing, "已同步");
        // 熔断中又一个号出事:要求重写库,但不重复通知。
        b.note(&c, "d", EventKind::Suspended, T0 + MIN);
        let Reconcile::Persist { doc, notify } = b.reconcile(&doc) else { panic!() };
        assert!(!notify && doc.events.len() == 4);
        b.mark_persisted(false);
        // 管理员恢复:写 reset_at。
        let reset = StoredState { reset_at: Some(T0 + 5 * MIN), ..doc };
        assert!(!reset.is_tripped());
        assert_eq!(b.reconcile(&reset), Reconcile::Reset);
        assert!(b.blocking(&c).is_none());
        // 窗口已清空:再出事一个号不会立刻熔断。
        assert_eq!(b.note(&c, "e", EventKind::Suspended, T0 + 6 * MIN), Noted::Counted(1));
        assert_eq!(b.reconcile(&reset), Reconcile::Nothing);
    }

    #[test]
    fn restart_adopts_trip_from_store() {
        let doc = StoredState {
            tripped_at: Some(T0),
            events: vec![Event { account: "a".into(), kind: EventKind::Suspended, at: T0 }],
            reset_at: Some(T0 - MIN),
        };
        let mut b = Breaker::default();
        assert!(matches!(b.reconcile(&doc), Reconcile::Adopted(_)));
        assert!(b.blocking(&cfg(PoolBreakerMode::Enforce)).is_some(), "重启不等于恢复");
        assert_eq!(b.reconcile(&doc), Reconcile::Nothing, "接过来的不重写、不重发通知");
    }

    #[test]
    fn new_trip_after_old_reset_is_persisted() {
        let c = cfg(PoolBreakerMode::Enforce);
        let old = StoredState { tripped_at: Some(T0 - 60 * MIN), events: vec![], reset_at: Some(T0 - 30 * MIN) };
        let mut b = Breaker::default();
        assert_eq!(b.reconcile(&old), Reconcile::Nothing);
        for a in ["a", "b", "c"] {
            b.note(&c, a, EventKind::Suspended, T0);
        }
        let Reconcile::Persist { doc, notify } = b.reconcile(&old) else { panic!() };
        assert!(notify && doc.is_tripped(), "旧的 reset_at 早于新熔断,不能把新熔断当成已恢复");
    }

    /// 审查 S7 回归:Kiro 熔断的 webhook / Qmsg 文案同 main(原样列账号 ID);只有 3P 熔断掩码。
    #[test]
    fn notify_text_lists_raw_kiro_ids_and_masks_only_google_plan() {
        let kiro = Trip {
            at: T0,
            events: vec![
                Event { account: "acc-alpha".into(), kind: EventKind::Suspended, at: T0 },
                Event { account: "acc-beta".into(), kind: EventKind::Downgraded, at: T0 },
            ],
        };
        assert_eq!(
            notify_text(&kiro),
            format!("caio 号池熔断,已暂停接单,请到后台查看并手动恢复。{}", describe(&kiro))
        );
        assert!(notify_text(&kiro).contains("acc-alpha") && notify_text(&kiro).contains("acc-beta"));
        let gp = Trip {
            at: T0,
            events: vec![Event {
                account: "alice.smith@gmail.com".into(),
                kind: EventKind::GooglePlanClientDisabled,
                at: T0,
            }],
        };
        let text = notify_text(&gp);
        assert!(text.contains("Google Ultra 3P"), "{text}");
        assert!(!text.contains("alice.smith"), "3P 邮箱必须掩码: {text}");
    }

    #[test]
    fn store_roundtrip_trip_reset_and_restart() {
        let store = gw_store::SqliteStore::open_in_memory().unwrap();
        let c = cfg(PoolBreakerMode::Enforce);
        let live = Mutex::new(Breaker::default());
        for a in ["a", "b", "c"] {
            live.lock().unwrap().note(&c, a, EventKind::Suspended, T0);
        }
        let trip = sync_breaker_with_store(&live, &store).expect("第一次落库要发通知");
        let text = notify_text(&trip);
        assert!(text.contains("3 个号出事"), "{text}");
        assert!(sync_breaker_with_store(&live, &store).is_none(), "已同步,不重发");
        let doc: StoredState = serde_json::from_str(&store.get_kv(STATE_KEY).unwrap().unwrap()).unwrap();
        assert!(doc.is_tripped());

        // 模拟重启:新实例从库里接过熔断。
        let restarted = Mutex::new(Breaker::default());
        assert!(sync_breaker_with_store(&restarted, &store).is_none());
        assert!(restarted.lock().unwrap().blocking(&c).is_some());

        // 管理员恢复(router 写 RESET_KEY,与 admin 接口同口径)。
        assert!(doc.reset_at.is_none(), "worker 不往 STATE_KEY 里写 reset_at");
        write_reset(&store, T0 + MIN).unwrap();
        // worker 之后再落库(比如又补记了号)也覆盖不掉这次恢复:恢复在另一个键里。
        store.upsert_kv(STATE_KEY, &serde_json::to_string(&doc).unwrap()).unwrap();
        sync_breaker_with_store(&restarted, &store);
        sync_breaker_with_store(&live, &store);
        assert!(restarted.lock().unwrap().blocking(&c).is_none());
        assert!(live.lock().unwrap().blocking(&c).is_none());
    }

    #[test]
    fn two_workers_merge_events_instead_of_ping_pong() {
        let c = cfg(PoolBreakerMode::Enforce);
        let mut w0 = Breaker::default();
        for a in ["a", "b", "c"] {
            w0.note(&c, a, EventKind::Suspended, T0);
        }
        let Reconcile::Persist { doc, .. } = w0.reconcile(&StoredState::default()) else { panic!() };
        w0.mark_persisted(true);
        // w1 接过熔断,又补记 d 并落库。
        let mut w1 = Breaker::default();
        assert!(matches!(w1.reconcile(&doc), Reconcile::Adopted(_)));
        w1.note(&c, "d", EventKind::Suspended, T0 + MIN);
        let Reconcile::Persist { doc: doc1, .. } = w1.reconcile(&doc) else { panic!() };
        w1.mark_persisted(false);
        assert_eq!(doc1.events.len(), 4);
        // w0 看到库里多了 d:并入自己的,不再回写成 3 个。
        assert_eq!(w0.reconcile(&doc1), Reconcile::Nothing);
        assert_eq!(w0.blocking(&c).unwrap().events.len(), 4);
        assert_eq!(w1.reconcile(&doc1), Reconcile::Nothing);
    }

    #[test]
    fn corrupt_store_doc_never_releases_a_live_trip() {
        let store = gw_store::SqliteStore::open_in_memory().unwrap();
        store.upsert_kv(STATE_KEY, "{not json").unwrap();
        let c = cfg(PoolBreakerMode::Enforce);
        let live = Mutex::new(Breaker::default());
        for a in ["a", "b", "c"] {
            live.lock().unwrap().note(&c, a, EventKind::Suspended, T0);
        }
        sync_breaker_with_store(&live, &store);
        assert!(live.lock().unwrap().blocking(&c).is_some());
        let doc: StoredState = serde_json::from_str(&store.get_kv(STATE_KEY).unwrap().unwrap()).unwrap();
        assert!(doc.is_tripped(), "坏文档被覆盖成当前熔断");
    }

    /// 用实现本身回放真实封号序列(手动跑):
    /// `POOL_BREAKER_REPLAY=<文件> cargo test -p gw-app replay_real_trace -- --ignored --nocapture`,
    /// 文件每行 `账号\tunix秒`(每个号首次被封的时间,按时间排序)。
    #[test]
    #[ignore]
    fn replay_real_trace() {
        let path = std::env::var("POOL_BREAKER_REPLAY").expect("POOL_BREAKER_REPLAY");
        let c = cfg(PoolBreakerMode::Enforce);
        let mut b = Breaker::default();
        let mut trips = Vec::new();
        for line in std::fs::read_to_string(path).unwrap().lines() {
            let (account, secs) = line.split_once('\t').unwrap();
            let now = secs.trim().parse::<i64>().unwrap() * 1000;
            if let Noted::Tripped(trip) = b.note(&c, account, EventKind::Suspended, now) {
                trips.push(trip.at);
                // 回放里模拟「人看过后恢复」:触发即恢复,看下一次独立的熔断。
                let doc = StoredState { tripped_at: Some(trip.at), events: trip.events, reset_at: Some(trip.at) };
                assert_eq!(b.reconcile(&doc), Reconcile::Reset);
            }
        }
        let fmt = |ms: i64| {
            let secs = ms / 1000 + 8 * 3600;
            let (_, m, d) = civil_from_days(secs.div_euclid(86_400));
            format!("{m:02}-{d:02} {:02}:{:02}", secs.rem_euclid(86_400) / 3600, secs.rem_euclid(3600) / 60)
        };
        println!("熔断 {} 次: {:?}", trips.len(), trips.iter().map(|t| fmt(*t)).collect::<Vec<_>>());
    }

    #[test]
    fn titles_and_message() {
        assert!(is_paid_title("KIRO PRO+") && is_paid_title("KIRO POWER"));
        assert!(!is_paid_title("KIRO FREE") && !is_paid_title(""));
        assert!(is_free_title("KIRO FREE"));
        let trip = Trip { at: T0, events: vec![Event { account: "a".into(), kind: EventKind::Downgraded, at: T0 }] };
        let msg = reject_message(&trip, &cfg(PoolBreakerMode::Enforce));
        assert!(msg.contains("10:00") && msg.contains("30 分钟") && msg.contains("1 个号"), "{msg}");
        assert!(describe(&trip).contains("a(掉 FREE)"));
    }
    #[test]
    fn pool_breaker_late_worker_cannot_overwrite_new_trip_after_reset() {
        let store = gw_store::SqliteStore::open_in_memory().unwrap();
        let old = StoredState { tripped_at: Some(100), events: vec![], reset_at: None };
        let new = StoredState { tripped_at: Some(300), events: vec![], reset_at: None };
        assert!(store.persist_pool_breaker_state(Scope::Default, &serde_json::to_string(&old).unwrap()).unwrap());
        write_reset(&store, 200).unwrap();
        assert!(store.persist_pool_breaker_state(Scope::Default, &serde_json::to_string(&new).unwrap()).unwrap());
        assert!(!store.persist_pool_breaker_state(Scope::Default, &serde_json::to_string(&old).unwrap()).unwrap());
        let mut worker = Breaker::default();
        worker.reconcile(&old);
        let db = load_stored(&store).unwrap();
        assert!(matches!(worker.reconcile(&db), Reconcile::Adopted(_)));
        assert_eq!(worker.blocking(&PoolBreakerConfig::default()).unwrap().at, 300);
        assert!(db.is_tripped());
    }

    #[test]
    fn google_plan_is_always_enforced_at_one_regardless_of_kiro_mode() {
        for mode in [PoolBreakerMode::Off, PoolBreakerMode::Observe, PoolBreakerMode::Enforce] {
            let mut breaker = Breaker::default();
            let config = PoolBreakerConfig { mode, threshold: 3, ..Default::default() };
            assert!(matches!(
                breaker.note(&config, "gp-a", EventKind::GooglePlanClientDisabled, T0),
                Noted::Tripped(_)
            ));
            assert!(breaker.blocking(&config).is_some());
        }
    }

    #[test]
    fn google_plan_note_issue_is_fail_closed_on_generation_read_error() {
        let store = std::sync::Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        let live = Runtime::new_scoped(store.clone(), Default::default(), Scope::GooglePlan).unwrap();

        // 1) 管理员恢复后的旧世代上报应被忽略。
        store.reset_pool_breaker(Scope::GooglePlan, 100).unwrap();
        let cur_gen = live.refusal_generation().unwrap();
        assert_eq!(cur_gen, Some(100));
        live.note_issue("gp-stale", gw_core::error::AccountIssue::Suspended, None);
        assert!(live.blocking_message().is_none(), "旧世代异常不应误触发熔断");

        // 2) SQLite 读恢复世代失败时必须 fail-closed：内存中立即熔断，库恢复后 sync 补落库。
        let saved_reset = store.get_kv(Scope::GooglePlan.reset_key()).unwrap().unwrap();
        store.upsert_kv(Scope::GooglePlan.reset_key(), "{broken").unwrap();
        store.upsert_kv(Scope::GooglePlan.state_key(), "{broken").unwrap();
        live.note_issue("gp-fail-closed", gw_core::error::AccountIssue::Suspended, cur_gen);
        assert!(live.blocking_message().is_some(), "读世代失败时必须 fail-closed 暂停转发");

        // 修复库但不人工恢复：sync 应将内存熔断持久化到库中。
        store.upsert_kv(Scope::GooglePlan.reset_key(), &saved_reset).unwrap();
        store.delete_kv(Scope::GooglePlan.state_key()).unwrap();
        live.sync();
        let saved = load_stored_for(&store, Scope::GooglePlan).unwrap();
        assert!(saved.is_tripped(), "库恢复后应持久化 GooglePlan 熔断");
        assert_eq!(saved.events[0].account, "gp-fail-closed");
        assert_eq!(saved.events[0].kind, EventKind::GooglePlanClientDisabled);
        assert!(live.blocking_message().is_some());

        // 仅管理员显式恢复后才解除。
        store.reset_pool_breaker(Scope::GooglePlan, saved.tripped_at.unwrap()).unwrap();
        assert!(live.blocking_message().is_none());
    }

    #[test]
    fn google_plan_note_issue_discards_stale_pending_fault_after_admin_reset() {
        let store = std::sync::Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        let live = Runtime::new_scoped(store.clone(), Default::default(), Scope::GooglePlan).unwrap();
        store.reset_pool_breaker(Scope::GooglePlan, 100).unwrap();
        let gen1 = live.refusal_generation().unwrap();
        assert_eq!(gen1, Some(100));

        // Corrupt storage while noting generation 100 issue -> enters fail-closed pending_fault
        store.upsert_kv(Scope::GooglePlan.reset_key(), "{broken").unwrap();
        live.note_issue("gp-old", gw_core::error::AccountIssue::Suspended, gen1);
        assert!(live.is_blocking());
        assert_eq!(live.snapshot()["blocked_total"], 0, "is_blocking 不应递增 blocked_total");

        // Admin resets to generation 200 after storage recovers
        store.delete_kv(Scope::GooglePlan.reset_key()).unwrap();
        store.reset_pool_breaker(Scope::GooglePlan, 200).unwrap();
        live.sync();

        assert!(
            !live.is_blocking(),
            "管理员推进世代后，旧世代补交失败记录必须被原子丢弃，不能重新熔断"
        );
        assert!(!load_stored_for(&store, Scope::GooglePlan).unwrap().is_tripped());
    }

    #[tokio::test]
    async fn run_peek_does_not_increment_blocked_total_while_run_keeps_single_lane_counting() {
        let store = std::sync::Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        let live = Runtime::new_scoped(store, Default::default(), Scope::GooglePlan).unwrap();
        live.note_issue("gp-1", gw_core::error::AccountIssue::Suspended, None);
        assert_eq!(live.snapshot()["blocked_total"], 0);

        let err = live.run_peek(async { 1u32 }).await.unwrap_err();
        assert_eq!(err.status_code, Some(503));
        assert_eq!(
            live.snapshot()["blocked_total"],
            0,
            "run_peek 入口阻断不得递增 blocked_total"
        );

        let err2 = live.run(async { 1u32 }).await.unwrap_err();
        assert_eq!(err2.status_code, Some(503));
        assert_eq!(
            live.snapshot()["blocked_total"],
            1,
            "单通道 run 入口阻断仍保持原计数语义"
        );
    }
}
