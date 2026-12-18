//! 被动额度 provider 的定时主动刷新(2026-12-11,目前只有 agy)。
//!
//! 背景:1.5.27 对齐后 agy 改成被动读额度(官方客户端只在启动时查一次),管理台上没被用过的号
//! 就一直没有额度。用户要求「还是要定期刷新,但要随机,别 4~5 分钟一次」。
//!
//! 做法:
//! - **每个号各自排期、到点单独触发**,不按统一节拍成批刷新(旧版是全池每 240~300s 一轮);
//! - 间隔由 provider 抽([`Provider::quota_refresh_delay`],agy 是两层对数正态,全池中位数 90 分钟);
//! - 只排「在役」和「额度冷却中」的号,其他原因停用的号不碰;号停用后移出排期,重新启用时按
//!   「第一次」重新排(不会把过期的排期一下子全触发);
//! - 设置面板关掉后台额度轮询时,定时刷新也停,并清空排期;
//! - 单独的并发闸(2),不占管理台手动操作共用的 `quota_sem`(一次刷新可能要等进程启动几十秒)。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::WorkerState;

/// 定时刷新的并发上限。
const SCHEDULED_REFRESH_CONCURRENCY: usize = 2;

/// 排期循环最长睡多久就醒来一次(看有没有新启用/新停用的号、设置面板开关)。
const MAX_IDLE_WAKE: Duration = Duration::from_secs(60);

/// 单个号两次排期的最小间隔:provider 回了 0 也不会让循环原地自旋(审查 L1)。
const MIN_DELAY: Duration = Duration::from_secs(1);

/// 排期(纯函数):按「该排期的号」同步 `due`,返回此刻到点的号,并给它们排好下一次。
/// - 新出现的号按 `delay(id, true)` 排第一次;不再符合条件的号移出排期;
/// - 到点的号按 `delay(id, false)` 排下一次;`delay` 回 `None`(关闭)则移出。
pub(super) fn plan_quota_refreshes(
    due: &mut HashMap<String, Instant>,
    eligible: &[String],
    now: Instant,
    mut delay: impl FnMut(&str, bool) -> Option<Duration>,
) -> Vec<String> {
    let keep: HashSet<&str> = eligible.iter().map(String::as_str).collect();
    due.retain(|id, _| keep.contains(id.as_str()));
    let mut fire = Vec::new();
    for id in eligible {
        let first = match due.get(id) {
            None => true,
            Some(at) if *at <= now => {
                fire.push(id.clone());
                false
            }
            Some(_) => continue,
        };
        match delay(id, first) {
            Some(d) => {
                due.insert(id.clone(), now + d.max(MIN_DELAY));
            }
            None => {
                due.remove(id);
            }
        }
    }
    fire
}

/// 排期循环下一次该醒的时刻:最近的到点时刻,但最多睡 [`MAX_IDLE_WAKE`]。
pub(super) fn next_wake(due: &HashMap<String, Instant>, now: Instant) -> Instant {
    let cap = now + MAX_IDLE_WAKE;
    due.values().copied().min().map_or(cap, |t| t.min(cap))
}

impl WorkerState {
    /// 判断单个账号在 AGY 场景下是否允许进入后台定时刷新（避开 AGY 通道禁用与 3P 懒探测休眠号）。
    fn scheduled_refresh_allowed_for(&self, account_id: &str) -> bool {
        if self.provider.family() != "agy" {
            return true;
        }
        let Some(acc) = self.scheduler.account(account_id) else {
            return false;
        };
        !self.should_skip_agy_background_quota(&acc, super::now_unix())
    }

    /// 该排期的号:在役,或只是额度冷却中(刷新到晚于冷却开始的余量就能提前解除冷却)。
    pub(super) fn quota_refresh_eligible(&self) -> Vec<String> {
        self.scheduler
            .status_snapshot()
            .into_iter()
            .filter(|s| {
                (!s.disabled || s.reason == "quota_window")
                    && self.scheduled_refresh_allowed_for(&s.account_id)
            })
            .map(|s| s.account_id)
            .collect()
    }

    /// 真正动手前再确认一次:排队期间面板可能关了轮询、号可能被停用(审查 M1)。
    fn quota_refresh_still_wanted(&self, account_id: &str) -> bool {
        self.scheduler.quota_poll_enabled()
            && self.scheduled_refresh_allowed_for(account_id)
            && self
                .scheduler
                .status_snapshot()
                .into_iter()
                .any(|s| s.account_id == account_id && (!s.disabled || s.reason == "quota_window"))
    }

    /// 启动定时刷新循环(provider 声明被动额度时才有意义;`quota_refresh_delay` 回 `None` 时什么都不排)。
    pub(super) fn spawn_quota_refresh_scheduler(self: &Arc<Self>, warmup: Duration) {
        let st = self.clone();
        let sem = Arc::new(tokio::sync::Semaphore::new(SCHEDULED_REFRESH_CONCURRENCY));
        tokio::spawn(async move {
            tokio::time::sleep(warmup).await;
            let mut due: HashMap<String, Instant> = HashMap::new();
            loop {
                let now = Instant::now();
                if st.scheduler.quota_poll_enabled() {
                    let eligible = st.quota_refresh_eligible();
                    let provider = st.provider.clone();
                    let fire = plan_quota_refreshes(&mut due, &eligible, now, |id, first| {
                        provider.quota_refresh_delay(id, first)
                    });
                    for id in fire {
                        st.spawn_scheduled_quota_refresh(id, sem.clone());
                    }
                } else {
                    due.clear(); // 重新打开时按「第一次」重新排,不会把过期排期一起触发
                }
                let wake = next_wake(&due, now);
                tokio::time::sleep(wake.saturating_duration_since(Instant::now())).await;
            }
        });
    }

    /// 触发一个号的定时刷新(与其他额度刷新共用在途去重)。
    fn spawn_scheduled_quota_refresh(self: &Arc<Self>, account_id: String, sem: Arc<tokio::sync::Semaphore>) {
        if !self.quota_inflight.lock().insert(account_id.clone()) {
            tracing::debug!(account = %account_id, "定时刷新额度:已有刷新在途,本次跳过(下一次照常排)");
            return;
        }
        // 在途标记用守卫释放:任务里任何 panic 也不会让这个号永远挂在 inflight 上(审查 M4)。
        let guard = InflightGuard { st: self.clone(), account_id };
        tokio::spawn(async move {
            if let Ok(_permit) = sem.acquire_owned().await {
                guard.st.scheduled_quota_refresh_once(&guard.account_id).await;
            }
            drop(guard);
        });
    }

    pub(super) async fn scheduled_quota_refresh_once(self: &Arc<Self>, account_id: &str) {
        if !self.quota_refresh_still_wanted(account_id) {
            tracing::debug!(account = %account_id, "定时刷新额度:排队期间已停用或关闭轮询,跳过");
            return;
        }
        let epoch = super::account_ops::quota_epoch(account_id);
        let Some(account) = self.scheduler.account(account_id) else {
            return;
        };
        tracing::debug!(account = %account_id, "定时刷新额度");
        let snap = self.provider.scheduled_quota_refresh(&account).await;
        self.apply_quota_snapshot(account_id, epoch, snap).await;
    }
}

/// 定时刷新任务结束(含 panic 展开)时释放该号的在途标记。
struct InflightGuard {
    st: Arc<WorkerState>,
    account_id: String,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.st.quota_inflight.lock().remove(&self.account_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn 新号先排第一次_到点才触发并排下一次() {
        let t0 = Instant::now();
        let mut due = HashMap::new();
        let mut calls = Vec::new();
        let mut delay = |id: &str, first: bool| {
            calls.push((id.to_string(), first));
            Some(if first { Duration::from_secs(10) } else { Duration::from_secs(100) })
        };
        // 第一轮:都是新号,只排期不触发
        assert!(plan_quota_refreshes(&mut due, &ids(&["a", "b"]), t0, &mut delay).is_empty());
        assert_eq!(due["a"], t0 + Duration::from_secs(10));
        // 没到点:不触发、不重排
        assert!(plan_quota_refreshes(&mut due, &ids(&["a", "b"]), t0 + Duration::from_secs(5), &mut delay).is_empty());
        // 到点:触发并按「非第一次」排下一次
        let t1 = t0 + Duration::from_secs(10);
        let mut fired = plan_quota_refreshes(&mut due, &ids(&["a", "b"]), t1, &mut delay);
        fired.sort();
        assert_eq!(fired, ids(&["a", "b"]));
        assert_eq!(due["a"], t1 + Duration::from_secs(100));
        drop(delay);
        assert_eq!(calls.iter().filter(|(_, f)| *f).count(), 2, "每个号只有一次「第一次」");
    }

    #[test]
    fn 停用的号移出排期_重新启用按第一次重排而不是立刻触发() {
        let t0 = Instant::now();
        let mut due = HashMap::new();
        let delay = |_: &str, first: bool| Some(Duration::from_secs(if first { 30 } else { 3600 }));
        plan_quota_refreshes(&mut due, &ids(&["a", "b"]), t0, delay);
        // b 停用
        plan_quota_refreshes(&mut due, &ids(&["a"]), t0 + Duration::from_secs(1), delay);
        assert!(!due.contains_key("b"));
        // 很久以后 b 重新启用:旧排期早已过期,但它是按「第一次」重排,不当场触发
        let later = t0 + Duration::from_secs(10_000);
        let fired = plan_quota_refreshes(&mut due, &ids(&["a", "b"]), later, delay);
        assert_eq!(fired, ids(&["a"]), "只有 a 到点");
        assert_eq!(due["b"], later + Duration::from_secs(30));
    }

    #[test]
    fn provider_回0也不会原地自旋() {
        let t0 = Instant::now();
        let mut due = HashMap::new();
        plan_quota_refreshes(&mut due, &ids(&["a"]), t0, |_, _| Some(Duration::ZERO));
        assert!(due["a"] >= t0 + MIN_DELAY);
        assert!(next_wake(&due, t0) > t0);
    }

    #[test]
    fn 关闭时不排期() {
        let mut due = HashMap::new();
        let fired = plan_quota_refreshes(&mut due, &ids(&["a"]), Instant::now(), |_, _| None);
        assert!(fired.is_empty() && due.is_empty());
    }

    #[test]
    fn 醒来时刻取最近的到点但最多睡一分钟() {
        let t0 = Instant::now();
        let mut due = HashMap::new();
        assert_eq!(next_wake(&due, t0), t0 + MAX_IDLE_WAKE);
        due.insert("a".to_string(), t0 + Duration::from_secs(20));
        due.insert("b".to_string(), t0 + Duration::from_secs(5));
        assert_eq!(next_wake(&due, t0), t0 + Duration::from_secs(5));
        due.clear();
        due.insert("c".to_string(), t0 + Duration::from_secs(3600));
        assert_eq!(next_wake(&due, t0), t0 + MAX_IDLE_WAKE);
    }
}
