//! 会话续用诊断(2026-11-16):记住每个对话的 agy 会话「为什么不在注册表里」。
//!
//! 背景:线上 20 分钟 18 个客户端对话新开了 37 个 agy 会话,每次新开都要把十几万 token
//! 历史全价重发(缓存全不命中),而日志里没有一条换号/分叉记录 —— 都走了「注册表里没有」
//! 那条路。这里只做观测,不改任何续用判定:
//!
//! - `inflight`:会话被一个在途轮次独占取出(`Continue`)期间,同对话的并发请求只能新开;
//! - `dropped`:会话被移除的原因(`forget` 调用点、令牌续期整号清空、TTL、被覆盖)。
//!
//! 两张表都按 [`DIAG_RETENTION`] 自动修剪,条目只含对话 id 与短原因,不含内容。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// 诊断记录保留时长:超过这个时间的移除原因不再有意义(会话 TTL 是 2h)。
const DIAG_RETENTION: Duration = Duration::from_secs(3 * 3600);
/// 单表上限,防异常流量把诊断表撑大。
const DIAG_MAX_ENTRIES: usize = 8192;

#[derive(Default)]
pub struct SessionDiag {
    inflight: Mutex<HashMap<String, Instant>>,
    dropped: Mutex<HashMap<String, (&'static str, Instant)>>,
}

fn prune<V>(map: &mut HashMap<String, V>, at: impl Fn(&V) -> Instant) {
    if map.len() < DIAG_MAX_ENTRIES / 2 {
        return;
    }
    map.retain(|_, v| at(v).elapsed() < DIAG_RETENTION);
    if map.len() >= DIAG_MAX_ENTRIES {
        map.clear();
    }
}

impl SessionDiag {
    /// 会话被在途轮次独占取出。
    pub fn mark_inflight(&self, conv: &str) {
        let mut m = self.inflight.lock();
        prune(&mut m, |t| *t);
        m.insert(conv.to_string(), Instant::now());
    }

    /// 在途轮次结束(登记回注册表或被移除)。
    pub fn clear_inflight(&self, conv: &str) {
        self.inflight.lock().remove(conv);
    }

    /// 记录会话被移除的原因。
    pub fn note_drop(&self, conv: &str, reason: &'static str) {
        self.inflight.lock().remove(conv);
        let mut m = self.dropped.lock();
        prune(&mut m, |v| v.1);
        m.insert(conv.to_string(), (reason, Instant::now()));
    }

    /// 注册表里找不到该对话时,给出最可能的原因(`new` = 从没见过或记录已过期)。
    pub fn classify_missing(&self, conv: &str) -> (String, u64) {
        if let Some(t) = self.inflight.lock().get(conv) {
            return ("inflight".to_string(), t.elapsed().as_secs());
        }
        if let Some((r, t)) = self.dropped.lock().get(conv) {
            return (format!("dropped:{r}"), t.elapsed().as_secs());
        }
        ("new".to_string(), 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 在途优先_其次移除原因_都没有算新对话() {
        let d = SessionDiag::default();
        assert_eq!(d.classify_missing("c").0, "new");
        d.note_drop("c", "daemon_rotation");
        assert_eq!(d.classify_missing("c").0, "dropped:daemon_rotation");
        d.mark_inflight("c");
        assert_eq!(d.classify_missing("c").0, "inflight");
        d.clear_inflight("c");
        assert_eq!(d.classify_missing("c").0, "dropped:daemon_rotation");
        d.note_drop("c", "forget:error");
        assert_eq!(d.classify_missing("c").0, "dropped:forget:error");
    }
}
