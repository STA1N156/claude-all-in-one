//! 号级拒答统计与冷却(2026-12-03)。
//!
//! Kiro 对「反复被内容分类器拒答」的号会收回模型、屡犯删号,但多少次会动手我们不知道。
//! 会话级拦截([`super::conv_refusal`])只看同一个客户的同一段会话;很多不同客户各被拒一两次、
//! 都落在同一个号上时它挡不住。这里按**号**数:`account_window_secs` 内被拒达到
//! `account_threshold` 次,就让这个号冷却 `account_cooldown_secs`(调度器到期自动恢复),
//! 把剩下的流量让给别的号。
//!
//! 只在 Kiro worker 上有意义(拒答记账本来就只在那里发生)。模式 off / observe / enforce
//! 跟随热设置 `refusal_guard_account_mode`;observe 只记日志不冷却。
//!
//! **按来源去重(2026-12-14 用户定)**:阈值数的是窗口内**不同来源**的个数，不是拒答次数。
//! 来源 = 终端用户(带上客户 key 指纹，防不同下游的同名用户撞在一起);没有终端用户时按
//! 客户 key 指纹。起因:12-14 yapi 一个用户的聊天软件每回一句就在后台并发 4 个「推荐回复」
//! 请求，全被谷歌风控拦，单凭他一人就把 6 个 Ultra 号轮流冷却了 2 小时。单一来源反复被拒
//! 交给按用户的暂停([`super::user_guard`])和会话级拦截处理，不再拖累号。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use gw_core::config::batch_guard::mode_str;
use gw_core::config::refusal_guard::{RefusalGuardConfig, RefusalGuardMode};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy)]
struct Config {
    mode: RefusalGuardMode,
    threshold: u32,
    window: Duration,
    cooldown: Duration,
}

impl From<&RefusalGuardConfig> for Config {
    fn from(r: &RefusalGuardConfig) -> Self {
        Self {
            mode: r.account_mode,
            threshold: r.account_threshold.max(1),
            window: Duration::from_secs(r.account_window_secs),
            cooldown: Duration::from_secs(r.account_cooldown_secs),
        }
    }
}

static CONFIG: LazyLock<RwLock<Config>> =
    LazyLock::new(|| RwLock::new(Config::from(&RefusalGuardConfig::default())));
/// 号 → 窗口内每次被拒的(时刻, 来源)。
static STATE: LazyLock<Mutex<HashMap<String, VecDeque<(Instant, String)>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static RECORDED: AtomicU64 = AtomicU64::new(0);
static TRIPS: AtomicU64 = AtomicU64::new(0);
/// 号数上限(防异常输入撑爆内存;正常号池远小于它)。
const MAX_ACCOUNTS: usize = 10_000;
/// 每个号窗口内最多留多少条记录(单一来源狂刷时防无界增长;超了丢最旧的)。
const MAX_EVENTS_PER_ACCOUNT: usize = 256;

/// 拒答来源键：终端用户优先(连同 key 指纹),没有就按 key 指纹;都没有归到 `anon`。
pub fn source_key(key_tag: &str, end_user: &str) -> String {
    match (key_tag.is_empty(), end_user.is_empty()) {
        (_, false) => format!("u:{key_tag}:{end_user}"),
        (false, true) => format!("k:{key_tag}"),
        (true, true) => "anon".to_owned(),
    }
}

fn distinct_sources(q: &VecDeque<(Instant, String)>) -> u32 {
    let mut seen: Vec<&str> = Vec::new();
    for (_, s) in q {
        if !seen.contains(&s.as_str()) {
            seen.push(s.as_str());
        }
    }
    seen.len() as u32
}

/// 热应用(由 `refusal_guard::set_config` 校验通过后推过来)。切到 off 清空计数。
pub(super) fn apply(r: &RefusalGuardConfig) {
    let cfg = Config::from(r);
    if cfg.mode == RefusalGuardMode::Off {
        STATE.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }
    *CONFIG.write().unwrap_or_else(|p| p.into_inner()) = cfg;
}

/// 记一次拒答的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// 已记账,窗口内共 `count` 个不同来源(`events` 次拒答),还没到阈值。
    Counted { count: u32, events: u32 },
    /// 不同来源数到阈值：该冷却 `cooldown`。`enforce=false`(observe)时只记日志。计数随之
    /// 清零，冷却回来后重新数。
    Trip { count: u32, cooldown: Duration, enforce: bool },
}

/// 号被上游拒答一次,`source` 见 [`source_key`]。off 模式返回 None。
pub fn on_refused(account_id: &str, source: &str, now: Instant) -> Option<Outcome> {
    let cfg = *CONFIG.read().unwrap_or_else(|p| p.into_inner());
    if cfg.mode == RefusalGuardMode::Off || account_id.is_empty() {
        return None;
    }
    RECORDED.fetch_add(1, Ordering::Relaxed);
    let mut st = STATE.lock().unwrap_or_else(|p| p.into_inner());
    if st.len() >= MAX_ACCOUNTS && !st.contains_key(account_id) {
        st.retain(|_, q| q.back().is_some_and(|(t, _)| now.saturating_duration_since(*t) < cfg.window));
    }
    let q = st.entry(account_id.to_owned()).or_default();
    while q.front().is_some_and(|(t, _)| now.saturating_duration_since(*t) >= cfg.window) {
        q.pop_front();
    }
    q.push_back((now, source.to_owned()));
    while q.len() > MAX_EVENTS_PER_ACCOUNT {
        q.pop_front();
    }
    let count = distinct_sources(q);
    if count < cfg.threshold {
        return Some(Outcome::Counted { count, events: q.len() as u32 });
    }
    q.clear();
    TRIPS.fetch_add(1, Ordering::Relaxed);
    Some(Outcome::Trip { count, cooldown: cfg.cooldown, enforce: cfg.mode == RefusalGuardMode::Enforce })
}

/// `/health` 用:配置 + 窗口内有拒答的号(按次数降序,最多 20 个)。
pub fn snapshot(now: Instant) -> Value {
    let cfg = *CONFIG.read().unwrap_or_else(|p| p.into_inner());
    let st = STATE.lock().unwrap_or_else(|p| p.into_inner());
    let mut top: Vec<(String, usize, usize)> = st
        .iter()
        .map(|(a, q)| {
            let live: VecDeque<(Instant, String)> = q
                .iter()
                .filter(|(t, _)| now.saturating_duration_since(*t) < cfg.window)
                .cloned()
                .collect();
            (a.clone(), distinct_sources(&live) as usize, live.len())
        })
        .filter(|(_, _, n)| *n > 0)
        .collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)));
    top.truncate(20);
    json!({
        "mode": mode_str(cfg.mode),
        "threshold": cfg.threshold,
        "window_secs": cfg.window.as_secs(),
        "cooldown_secs": cfg.cooldown.as_secs(),
        "recorded_total": RECORDED.load(Ordering::Relaxed),
        "trips_total": TRIPS.load(Ordering::Relaxed),
        "threshold_counts": "distinct_sources",
        "top": top
            .into_iter()
            .map(|(a, sources, refusals)| json!({"account": a, "sources": sources, "refusals": refusals}))
            .collect::<Vec<_>>(),
    })
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    STATE.lock().unwrap_or_else(|p| p.into_inner()).clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    static LOCK: Mutex<()> = Mutex::new(());

    fn setup(mode: RefusalGuardMode, threshold: u32) -> std::sync::MutexGuard<'static, ()> {
        let g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        apply(&RefusalGuardConfig {
            account_mode: mode,
            account_threshold: threshold,
            account_window_secs: 1800,
            account_cooldown_secs: 7200,
            ..Default::default()
        });
        reset_for_test();
        g
    }

    #[test]
    fn 窗口内到阈值就冷却_之后重新数() {
        let _g = setup(RefusalGuardMode::Enforce, 3);
        let t0 = Instant::now();
        assert_eq!(on_refused("a", "u1", t0), Some(Outcome::Counted { count: 1, events: 1 }));
        assert_eq!(on_refused("b", "u1", t0), Some(Outcome::Counted { count: 1, events: 1 }), "别的号互不影响");
        assert_eq!(on_refused("a", "u2", t0 + Duration::from_secs(60)), Some(Outcome::Counted { count: 2, events: 2 }));
        assert_eq!(
            on_refused("a", "u3", t0 + Duration::from_secs(120)),
            Some(Outcome::Trip { count: 3, cooldown: Duration::from_secs(7200), enforce: true })
        );
        assert_eq!(on_refused("a", "u1", t0 + Duration::from_secs(130)), Some(Outcome::Counted { count: 1, events: 1 }));
    }

    #[test]
    fn 窗口外的旧拒答不算() {
        let _g = setup(RefusalGuardMode::Enforce, 2);
        let t0 = Instant::now();
        on_refused("a", "u1", t0);
        assert_eq!(on_refused("a", "u2", t0 + Duration::from_secs(1801)), Some(Outcome::Counted { count: 1, events: 1 }));
    }

    #[test]
    fn observe_只记不冷却_off_不记() {
        let _g = setup(RefusalGuardMode::Observe, 1);
        assert!(matches!(on_refused("a", "u1", Instant::now()), Some(Outcome::Trip { enforce: false, .. })));
        apply(&RefusalGuardConfig { account_mode: RefusalGuardMode::Off, ..Default::default() });
        assert_eq!(on_refused("a", "u1", Instant::now()), None);
        apply(&RefusalGuardConfig::default());
    }

    /// 12-14 事故复现：同一来源一秒内并发 4 次 × 多轮，号不冷却;换成 3 个不同来源才冷却。
    #[test]
    fn 同一来源反复被拒不冷却号() {
        let _g = setup(RefusalGuardMode::Enforce, 3);
        let t0 = Instant::now();
        let src = source_key("abc123", "");
        for i in 0..40u64 {
            let out = on_refused("ultra", &src, t0 + Duration::from_secs(i * 20));
            assert!(matches!(out, Some(Outcome::Counted { count: 1, .. })), "第 {i} 次:{out:?}");
        }
        let t = t0 + Duration::from_secs(900);
        assert!(matches!(on_refused("ultra", &source_key("abc123", "yapi:1"), t), Some(Outcome::Counted { count: 2, .. })));
        assert!(matches!(
            on_refused("ultra", &source_key("abc123", "yapi:2"), t),
            Some(Outcome::Trip { count: 3, .. })
        ));
    }

    #[test]
    fn 来源键区分终端用户与_key() {
        assert_eq!(source_key("k1", "yapi:5"), "u:k1:yapi:5");
        assert_ne!(source_key("k1", "yapi:5"), source_key("k2", "yapi:5"), "不同下游的同名用户不能撞");
        assert_eq!(source_key("k1", ""), "k:k1");
        assert_eq!(source_key("", ""), "anon");
    }

    #[test]
    fn 单号记录有上限() {
        let _g = setup(RefusalGuardMode::Enforce, 3);
        let t0 = Instant::now();
        for i in 0..(MAX_EVENTS_PER_ACCOUNT as u64 + 50) {
            on_refused("a", "same", t0 + Duration::from_millis(i));
        }
        let len = STATE.lock().unwrap().get("a").map(|q| q.len()).unwrap();
        assert_eq!(len, MAX_EVENTS_PER_ACCOUNT);
    }
}
