//! 按「轮」累计采样结果,轮结束时交出一条 [`TurnRecord`]。
//!
//! 真 Codex 一轮(用户发一次话 → 模型连续调工具 → 给出最终回答)只发一条 `codex_turn_event`;
//! 网关看到的是这一轮里的多次采样请求,它们带同一个 `client_metadata.turn_id`。
//! 结束判定:
//! - 某次采样正常完成且没有需要客户端执行的工具调用 → 本轮完成;
//! - 采样失败 → 本轮失败;客户端中途断开 → 本轮中断;
//! - 同一线程来了新的 turn_id 而上一轮还开着(客户端放弃了那一轮)→ 上一轮按中断收尾。
//! 长时间没有动静的未结束轮直接丢弃,不补发(真客户端被强杀时也不会发)。

use std::collections::HashMap;

use super::facts::{RequestFacts, SamplingEnd, SamplingObservation, ToolCall};

/// 未结束的轮超过这么久没有新采样就丢弃。
pub const STALE_TURN_MS: u64 = 30 * 60 * 1000;

/// 一轮的终态。字符串取值见 `analytics::build`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStatus {
    Completed,
    Failed,
    Interrupted,
}

/// 收尾后的一轮,交给事件组装。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnRecord {
    pub thread_id: String,
    pub turn_id: String,
    /// 本轮第一次采样时的请求信息(配置类字段取它)。
    pub first: RequestFacts,
    pub status: TurnStatus,
    /// 本轮开始时刻(客户端 turn-metadata 的 `turn_started_at_unix_ms`,没有就用第一次采样到达时刻)。
    pub started_at_ms: u64,
    pub samplings: Vec<SamplingObservation>,
    pub is_first_turn: bool,
}

impl TurnRecord {
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.samplings.iter().flat_map(|sampling| sampling.tool_calls.iter())
    }

    pub fn last_finished_at_ms(&self) -> u64 {
        self.samplings
            .last()
            .map(|sampling| sampling.finished_at_ms)
            .unwrap_or(self.started_at_ms)
    }
}

#[derive(Debug, Clone)]
struct OpenTurn {
    record: TurnRecord,
    last_activity_ms: u64,
}

/// 每个 (账号, 线程) 至多一轮在进行。
#[derive(Debug, Default)]
pub struct TurnTracker {
    open: HashMap<(String, String), OpenTurn>,
    /// 见过的线程(判 is_first_turn 的兜底:同线程第二轮起一定不是首轮)。
    seen_turns: HashMap<(String, String), usize>,
}

impl TurnTracker {
    /// 记一次采样;返回因此收尾的轮(0~2 条:被新轮顶掉的旧轮 + 本轮)。
    pub fn record(
        &mut self,
        account_id: &str,
        facts: &RequestFacts,
        observation: SamplingObservation,
    ) -> Vec<TurnRecord> {
        let Some(thread_id) = facts.thread_id() else {
            return Vec::new();
        };
        let key = (account_id.to_owned(), thread_id.clone());
        let now = observation.finished_at_ms;
        self.reap_stale(now);
        let mut finished = Vec::new();
        if let Some(open) = self.open.get(&key) {
            if open.record.turn_id != facts.turn_id {
                let mut superseded = self.open.remove(&key).expect("刚取到").record;
                superseded.status = TurnStatus::Interrupted;
                finished.push(superseded);
            }
        }
        let seen = self.seen_turns.get(&key).copied().unwrap_or(0);
        let open = self.open.entry(key.clone()).or_insert_with(|| OpenTurn {
            record: TurnRecord {
                thread_id: thread_id.clone(),
                turn_id: facts.turn_id.clone(),
                first: facts.clone(),
                status: TurnStatus::Completed,
                started_at_ms: facts
                    .meta_u64("turn_started_at_unix_ms")
                    .filter(|at| *at < observation.started_at_ms)
                    .unwrap_or(0),
                samplings: Vec::new(),
                is_first_turn: seen == 0 && facts.no_prior_model_output,
            },
            last_activity_ms: now,
        });
        open.last_activity_ms = now;
        let end = observation.end;
        let followup = observation.expects_followup();
        open.record.samplings.push(observation);
        let status = match end {
            SamplingEnd::Completed | SamplingEnd::Incomplete if followup => None,
            SamplingEnd::Completed | SamplingEnd::Incomplete => Some(TurnStatus::Completed),
            SamplingEnd::Failed => Some(TurnStatus::Failed),
            SamplingEnd::ClientAborted => Some(TurnStatus::Interrupted),
        };
        if let Some(status) = status {
            let mut record = self.open.remove(&key).expect("刚插入").record;
            record.status = status;
            // 失败的采样会被网关换号/重试,同一轮还会再来:不算「已经过了一轮」。
            if status != TurnStatus::Failed {
                *self.seen_turns.entry(key).or_default() += 1;
            }
            finished.push(record);
        }
        finished
    }

    /// 丢弃长时间没动静的未结束轮(不发事件)。
    fn reap_stale(&mut self, now_ms: u64) {
        self.open
            .retain(|_, open| now_ms.saturating_sub(open.last_activity_ms) < STALE_TURN_MS);
        if self.seen_turns.len() > 10_000 {
            self.seen_turns.clear();
        }
    }

    pub fn open_turns(&self) -> usize {
        self.open.len()
    }

    /// 原地换绑凭据或账号重置时清理该账号的全部活跃轮次与已见线程计数，防止旧身份串扰新身份。
    pub fn clear_account(&mut self, account_id: &str) {
        self.open.retain(|(acc, _), _| acc != account_id);
        self.seen_turns.retain(|(acc, _), _| acc != account_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analytics::facts::ToolCall;
    use serde_json::json;

    fn facts(turn_id: &str, first: bool) -> RequestFacts {
        let turn = json!({"thread_id": "th", "turn_id": turn_id, "turn_started_at_unix_ms": 1_000u64});
        RequestFacts {
            model: "gpt-6.2-sol".to_owned(),
            turn_id: turn_id.to_owned(),
            turn_metadata: turn.as_object().unwrap().clone(),
            trailing_user_images: 0,
            no_prior_model_output: first,
            continues_tool_loop: false,
            ..Default::default()
        }
    }

    fn sampling(start: u64, end: u64, tool: bool, how: SamplingEnd) -> SamplingObservation {
        let mut observation = SamplingObservation::new(start);
        observation.finished_at_ms = end;
        observation.end = how;
        if tool {
            observation.tool_calls.push(ToolCall {
                item_type: "custom_tool_call".to_owned(),
                name: Some("exec".to_owned()),
                namespace: None,
            });
        }
        observation
    }

    #[test]
    fn tool_loop_is_one_turn() {
        let mut tracker = TurnTracker::default();
        assert!(tracker.record("a", &facts("t1", true), sampling(1_100, 2_000, true, SamplingEnd::Completed)).is_empty());
        assert!(tracker.record("a", &facts("t1", false), sampling(2_500, 3_000, true, SamplingEnd::Completed)).is_empty());
        let done = tracker.record("a", &facts("t1", false), sampling(3_400, 4_000, false, SamplingEnd::Completed));
        assert_eq!(done.len(), 1);
        let turn = &done[0];
        assert_eq!(turn.status, TurnStatus::Completed);
        assert_eq!(turn.samplings.len(), 3);
        assert_eq!(turn.tool_calls().count(), 2);
        assert_eq!(turn.started_at_ms, 1_000, "取客户端声明的开始时刻");
        assert!(turn.is_first_turn);
        assert_eq!(tracker.open_turns(), 0);
    }

    #[test]
    fn new_turn_id_closes_abandoned_turn_as_interrupted() {
        let mut tracker = TurnTracker::default();
        tracker.record("a", &facts("t1", true), sampling(1_100, 2_000, true, SamplingEnd::Completed));
        let done = tracker.record("a", &facts("t2", false), sampling(5_000, 6_000, false, SamplingEnd::Completed));
        assert_eq!(done.len(), 2);
        assert_eq!((done[0].turn_id.as_str(), done[0].status), ("t1", TurnStatus::Interrupted));
        assert_eq!((done[1].turn_id.as_str(), done[1].status), ("t2", TurnStatus::Completed));
        assert!(!done[1].is_first_turn);
    }

    #[test]
    fn client_abort_and_failure_end_the_turn() {
        let mut tracker = TurnTracker::default();
        let done = tracker.record("a", &facts("t1", true), sampling(1_100, 1_500, false, SamplingEnd::ClientAborted));
        assert_eq!(done[0].status, TurnStatus::Interrupted);
        let done = tracker.record("a", &facts("t2", false), sampling(2_000, 2_100, false, SamplingEnd::Failed));
        assert_eq!(done[0].status, TurnStatus::Failed);
    }

    #[test]
    fn second_turn_of_thread_is_not_first_even_if_history_looks_empty() {
        let mut tracker = TurnTracker::default();
        tracker.record("a", &facts("t1", true), sampling(1_100, 1_500, false, SamplingEnd::Completed));
        let done = tracker.record("a", &facts("t2", true), sampling(2_000, 2_500, false, SamplingEnd::Completed));
        assert!(!done[0].is_first_turn);
    }

    #[test]
    fn retried_first_turn_after_failure_is_still_first() {
        let mut tracker = TurnTracker::default();
        let done = tracker.record("a", &facts("t1", true), sampling(1_100, 1_200, false, SamplingEnd::Failed));
        assert_eq!(done[0].status, TurnStatus::Failed);
        let done = tracker.record("a", &facts("t1", true), sampling(1_300, 1_900, false, SamplingEnd::Completed));
        assert!(done[0].is_first_turn);
    }

    #[test]
    fn stale_open_turn_is_dropped_silently() {
        let mut tracker = TurnTracker::default();
        tracker.record("a", &facts("t1", true), sampling(1_100, 2_000, true, SamplingEnd::Completed));
        let later = 2_000 + STALE_TURN_MS + 1;
        let done = tracker.record("a", &facts("t2", false), sampling(later, later + 10, false, SamplingEnd::Completed));
        assert_eq!(done.len(), 1, "过期的 t1 不补发");
        assert_eq!(done[0].turn_id, "t2");
    }

    #[test]
    fn client_clock_ahead_leaves_started_at_zero_for_fallback_estimate() {
        let mut tracker = TurnTracker::default();
        let mut ahead = facts("t-ahead", true);
        ahead
            .turn_metadata
            .insert("turn_started_at_unix_ms".to_owned(), json!(5_000u64));
        let done = tracker.record("a", &ahead, sampling(4_900, 5_100, false, SamplingEnd::Completed));
        assert_eq!(done[0].started_at_ms, 0, "时钟超前时置 0，交由 build::turn_timing 使用非零估计值");
    }

    #[test]
    fn requests_without_thread_are_ignored() {
        let mut tracker = TurnTracker::default();
        let mut no_thread = facts("t1", true);
        no_thread.turn_metadata.remove("thread_id");
        assert!(tracker.record("a", &no_thread, sampling(1, 2, false, SamplingEnd::Completed)).is_empty());
    }
}
