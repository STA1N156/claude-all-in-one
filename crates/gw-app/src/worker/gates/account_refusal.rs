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
/// 号 → 窗口内每次被拒的时刻。
static STATE: LazyLock<Mutex<HashMap<String, VecDeque<Instant>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static RECORDED: AtomicU64 = AtomicU64::new(0);
static TRIPS: AtomicU64 = AtomicU64::new(0);
/// 号数上限(防异常输入撑爆内存;正常号池远小于它)。
const MAX_ACCOUNTS: usize = 10_000;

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
    /// 已记账,窗口内共 `count` 次,还没到阈值。
    Counted { count: u32 },
    /// 到阈值:该冷却 `cooldown`。`enforce=false`(observe)时只记日志。计数随之清零,
    /// 冷却回来后重新数。
    Trip { count: u32, cooldown: Duration, enforce: bool },
}

/// 号被上游拒答一次。off 模式返回 None。
pub fn on_refused(account_id: &str, now: Instant) -> Option<Outcome> {
    let cfg = *CONFIG.read().unwrap_or_else(|p| p.into_inner());
    if cfg.mode == RefusalGuardMode::Off || account_id.is_empty() {
        return None;
    }
    RECORDED.fetch_add(1, Ordering::Relaxed);
    let mut st = STATE.lock().unwrap_or_else(|p| p.into_inner());
    if st.len() >= MAX_ACCOUNTS && !st.contains_key(account_id) {
        st.retain(|_, q| q.back().is_some_and(|t| now.saturating_duration_since(*t) < cfg.window));
    }
    let q = st.entry(account_id.to_owned()).or_default();
    while q.front().is_some_and(|t| now.saturating_duration_since(*t) >= cfg.window) {
        q.pop_front();
    }
    q.push_back(now);
    let count = q.len() as u32;
    if count < cfg.threshold {
        return Some(Outcome::Counted { count });
    }
    q.clear();
    TRIPS.fetch_add(1, Ordering::Relaxed);
    Some(Outcome::Trip { count, cooldown: cfg.cooldown, enforce: cfg.mode == RefusalGuardMode::Enforce })
}

/// `/health` 用:配置 + 窗口内有拒答的号(按次数降序,最多 20 个)。
pub fn snapshot(now: Instant) -> Value {
    let cfg = *CONFIG.read().unwrap_or_else(|p| p.into_inner());
    let st = STATE.lock().unwrap_or_else(|p| p.into_inner());
    let mut top: Vec<(String, usize)> = st
        .iter()
        .map(|(a, q)| (a.clone(), q.iter().filter(|t| now.saturating_duration_since(**t) < cfg.window).count()))
        .filter(|(_, n)| *n > 0)
        .collect();
    top.sort_by(|a, b| b.1.cmp(&a.1));
    top.truncate(20);
    json!({
        "mode": mode_str(cfg.mode),
        "threshold": cfg.threshold,
        "window_secs": cfg.window.as_secs(),
        "cooldown_secs": cfg.cooldown.as_secs(),
        "recorded_total": RECORDED.load(Ordering::Relaxed),
        "trips_total": TRIPS.load(Ordering::Relaxed),
        "top": top.into_iter().map(|(a, n)| json!({"account": a, "refusals": n})).collect::<Vec<_>>(),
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
        assert_eq!(on_refused("a", t0), Some(Outcome::Counted { count: 1 }));
        assert_eq!(on_refused("b", t0), Some(Outcome::Counted { count: 1 }), "别的号互不影响");
        assert_eq!(on_refused("a", t0 + Duration::from_secs(60)), Some(Outcome::Counted { count: 2 }));
        assert_eq!(
            on_refused("a", t0 + Duration::from_secs(120)),
            Some(Outcome::Trip { count: 3, cooldown: Duration::from_secs(7200), enforce: true })
        );
        assert_eq!(on_refused("a", t0 + Duration::from_secs(130)), Some(Outcome::Counted { count: 1 }));
    }

    #[test]
    fn 窗口外的旧拒答不算() {
        let _g = setup(RefusalGuardMode::Enforce, 2);
        let t0 = Instant::now();
        on_refused("a", t0);
        assert_eq!(on_refused("a", t0 + Duration::from_secs(1801)), Some(Outcome::Counted { count: 1 }));
    }

    #[test]
    fn observe_只记不冷却_off_不记() {
        let _g = setup(RefusalGuardMode::Observe, 1);
        assert!(matches!(on_refused("a", Instant::now()), Some(Outcome::Trip { enforce: false, .. })));
        apply(&RefusalGuardConfig { account_mode: RefusalGuardMode::Off, ..Default::default() });
        assert_eq!(on_refused("a", Instant::now()), None);
        apply(&RefusalGuardConfig::default());
    }
}
