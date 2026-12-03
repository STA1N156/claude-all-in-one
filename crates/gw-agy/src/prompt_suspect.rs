//! 按请求记住「通用 429 把重试撞满了一轮」,第二轮快速判定内容被谷歌风控拦截(2026-11-29)。
//!
//! # 为什么要做
//!
//! 谷歌拦截请求内容时回的是不带 reason 的通用 429(`Resource has been exhausted (e.g. check quota).`)。
//! agy-wire 的旁证判定(promptblock.go)要求「同号同模型在第一次被拒之后有别人的请求被接受」。
//! 11-29 线上被拦的会话粘在只服务它自己的号上,旁证永远不成立:20 小时只判出 7 次,其余每轮都在
//! 同一个号上撞满 7 次(约 2.5 分钟)再回 529「服务繁忙」,客户端原样重发又是一轮。yapi 31 号渠道
//! 24 小时 529 约 700 次,一条请求占号 5~10 分钟。
//! 回放(11-29,临时分组单号)确认:同号「你好」秒回、同期别人正常,原报文无论重发几次都 429,与号无关。
//!
//! # 规则
//!
//! - **一轮** = agy-wire 重试用尽,且结尾连续 [`FULL_ROUND_ATTEMPTS`] 次都是通用 429(agy-wire 在错误尾部
//!   附 `[generic=N]`;带 reason / 重试提示的 429、夹在中间的别的错误都会打断计数),且没有
//!   `[guard=recovered]`(本号这个模型正处在真限流期)。旧 sidecar 不附 `[generic=N]` → 一律不算。
//! - **键** = 会话键 + 最后一轮输入的指纹:客户端原样重发能对上;不同用户恰好同开场、或同一会话往后聊
//!   了新的一轮,都算新请求。
//! - 第一轮照旧按过载回 529(单独一轮撞满也可能是真限流,只凭一轮不判),记下这条请求。
//! - [`WINDOW`] 内同一请求再来,且两道保险都过([`flag_allowed`]),发给 agy-wire 时带 `suspectBlock`:
//!   通用 429 连续 3 次即判 PROMPT_BLOCKED(约 15 秒,agy-wire 的真限流护栏照样生效)。两道保险:
//!   - 这个上游模型最近 [`MODEL_OK_WINDOW`] 内在本 worker 上有过成功出字,否则疑似模型整体故障;
//!   - [`BREAKER_WINDOW`] 内因可疑标记判出的拦截不超过 [`BREAKER_MAX`] 次,否则熔断,疑似上游整体异常。
//! - 带标记的请求被判拦截时计入熔断([`record_escalation`]);熔断已满就降回 529。
//! - 带了标记仍撞满一轮(旧 sidecar 等),网关自己升级为内容拦截,同样过两道保险。
//! - 这条请求正常出字就清掉记录(之前那轮是真限流,不能冤枉)。
//!
//! 判成内容拦截后走分类器拒答口径(400 + 明确文案),由 worker 的拒答记忆 / 会话级拦截接手。
//! 状态纯内存、单进程,重启清空。

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// agy-wire 一轮的尝试次数 = 1 + retryMaxRetries(6);结尾连续通用 429 达到这个数才算撞满一轮。
pub const FULL_ROUND_ATTEMPTS: u32 = 7;
/// 两轮之间最长间隔。客户端重发通常几秒到一两分钟;隔太久的旧账不算。
pub const WINDOW: Duration = Duration::from_secs(30 * 60);
/// 网关自己升级前要求「这个模型最近在本 worker 上成功出过字」的时间窗。
pub const MODEL_OK_WINDOW: Duration = Duration::from_secs(10 * 60);
/// 熔断:这段时间内网关自己升级超过 [`BREAKER_MAX`] 次就停止升级。
pub const BREAKER_WINDOW: Duration = Duration::from_secs(10 * 60);
pub const BREAKER_MAX: usize = 5;
/// 记录上限。满了先清过期,仍满则挤掉最早的。
const MAX_ENTRIES: usize = 4096;

#[derive(Default)]
struct State {
    /// 请求键 → (轮数, 最近一轮时刻)。
    rounds: HashMap<String, (u32, Instant)>,
    /// 上游模型 → 最近一次成功出字时刻。
    model_ok: HashMap<String, Instant>,
    /// 网关自己升级的时刻(熔断用)。
    escalations: VecDeque<Instant>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|p| p.into_inner())
}

/// 请求键:会话键 + 最后一轮输入的指纹。会话键为空 → 不跟踪。
pub fn request_key(conv: &str, last_turn_fp: &str) -> Option<String> {
    (!conv.is_empty()).then(|| format!("{conv}#{last_turn_fp}"))
}

/// 从 agy-wire 错误尾部取 `[generic=N]`,并看有没有 `[guard=recovered]`。
fn parse_hint(message: &str) -> (u32, bool) {
    let generic = message
        .rsplit_once("[generic=")
        .and_then(|(_, r)| r.split(']').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    (generic, message.contains("[guard=recovered]"))
}

/// 这条错误是不是「通用 429 撞满一轮」(见模块文档)。
pub fn is_full_generic_round(message: &str) -> bool {
    let (generic, guard) = parse_hint(message);
    generic >= FULL_ROUND_ATTEMPTS && !guard
}

/// 发请求前:这条请求在窗口内是否已撞满过一轮(决定是否给 agy-wire 带 `suspectBlock`)。
pub fn is_suspect(key: Option<&str>, now: Instant) -> bool {
    let Some(key) = key else { return false };
    state().rounds.get(key).is_some_and(|(_, last)| now.duration_since(*last) < WINDOW)
}

/// 撞满一轮之后怎么交回。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundVerdict {
    /// 照旧按过载交回(第一轮,或本轮没带可疑标记)。
    Overloaded { rounds: u32 },
    /// 升级为内容拦截。
    Block { rounds: u32 },
    /// 本该升级,但保险按住了(模型近期无成功 / 熔断),照旧按过载交回。
    Held { rounds: u32, reason: &'static str },
}

/// 记一轮撞满并给出交回方式。`suspect` = 本轮发出时是否带了可疑标记(并发的两条同样请求
/// 都没带标记时,即使计数到 2 也不升级,避免同一份证据数两次)。
pub fn on_full_round(key: Option<&str>, model: &str, suspect: bool, now: Instant) -> RoundVerdict {
    let Some(key) = key else { return RoundVerdict::Overloaded { rounds: 1 } };
    let mut st = state();
    let rounds = match st.rounds.get_mut(key) {
        Some((n, last)) => {
            *n = if now.duration_since(*last) < WINDOW { *n + 1 } else { 1 };
            *last = now;
            *n
        }
        None => {
            if st.rounds.len() >= MAX_ENTRIES {
                st.rounds.retain(|_, (_, last)| now.duration_since(*last) < WINDOW);
                if st.rounds.len() >= MAX_ENTRIES {
                    if let Some(k) = st.rounds.iter().min_by_key(|(_, (_, last))| *last).map(|(k, _)| k.clone()) {
                        st.rounds.remove(&k);
                    }
                }
            }
            st.rounds.insert(key.to_string(), (1, now));
            1
        }
    };
    if !suspect || rounds < 2 {
        return RoundVerdict::Overloaded { rounds };
    }
    if let Err(reason) = st.check_guards(model, now) {
        return RoundVerdict::Held { rounds, reason };
    }
    st.escalations.push_back(now);
    RoundVerdict::Block { rounds }
}

const NO_MODEL_OK: &str = "该模型近 10 分钟在本 worker 上没有成功出字,疑似整体故障";
const BREAKER_OPEN: &str = "10 分钟内因可疑标记判出的拦截过多,熔断";

impl State {
    /// 两道保险:模型近期有成功出字、熔断未满。顺手清掉窗口外的升级记录。
    fn check_guards(&mut self, model: &str, now: Instant) -> Result<(), &'static str> {
        if !self.model_ok.get(model).is_some_and(|t| now.duration_since(*t) < MODEL_OK_WINDOW) {
            return Err(NO_MODEL_OK);
        }
        while self.escalations.front().is_some_and(|t| now.duration_since(*t) >= BREAKER_WINDOW) {
            self.escalations.pop_front();
        }
        if self.escalations.len() >= BREAKER_MAX {
            return Err(BREAKER_OPEN);
        }
        Ok(())
    }
}

/// 发请求前:可疑请求能不能带 `suspectBlock`(两道保险都过才带)。不记账。
pub fn flag_allowed(model: &str, now: Instant) -> Result<(), &'static str> {
    state().check_guards(model, now)
}

/// 带标记的请求被 agy-wire 判成内容拦截:计入熔断。熔断已满(期间别的请求先占满了名额)返回 Err,
/// 调用方降回 529。
pub fn record_escalation(now: Instant) -> Result<(), &'static str> {
    let mut st = state();
    while st.escalations.front().is_some_and(|t| now.duration_since(*t) >= BREAKER_WINDOW) {
        st.escalations.pop_front();
    }
    if st.escalations.len() >= BREAKER_MAX {
        return Err(BREAKER_OPEN);
    }
    st.escalations.push_back(now);
    Ok(())
}

/// 正常出字:记下这个模型此刻可用;这条请求之前那轮撞满是真限流,清掉记录。返回是否清了记录。
pub fn on_answered(key: Option<&str>, model: &str, now: Instant) -> bool {
    let mut st = state();
    if !model.is_empty() {
        st.model_ok.insert(model.to_string(), now);
    }
    key.is_some_and(|k| st.rounds.remove(k).is_some())
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *state() = State::default();
}

#[cfg(test)]
mod tests {
    use super::*;

    static LOCK: Mutex<()> = Mutex::new(());
    const M: &str = "gemini-4-argon-high";
    const ROUND: &str = "agy RPC _wire/chat 失败: RESOURCE_EXHAUSTED (code 429): Resource has been exhausted (e.g. check quota). [attempts=7] [generic=7]";

    fn k(s: &str) -> Option<String> {
        request_key(s, "fp1")
    }

    #[test]
    fn 识别撞满一轮() {
        assert!(is_full_generic_round(ROUND));
        assert!(!is_full_generic_round("RESOURCE_EXHAUSTED (code 429): Resource has been exhausted [attempts=7]"), "旧 sidecar 无 generic 提示不算");
        assert!(!is_full_generic_round("... [attempts=7] [generic=2]"), "夹了别的错误,结尾只连续 2 次");
        assert!(!is_full_generic_round("... [attempts=7] [generic=7] [guard=recovered]"), "护栏期不算");
        assert!(!is_full_generic_round("UNAVAILABLE (code 503): No capacity [attempts=7]"));
    }

    #[test]
    fn 第二轮带标记才升级_出字清零() {
        let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_for_test();
        let t0 = Instant::now();
        let key = k("c1");
        on_answered(None, M, t0); // 模型近期正常
        assert!(!is_suspect(key.as_deref(), t0));
        assert_eq!(on_full_round(key.as_deref(), M, false, t0), RoundVerdict::Overloaded { rounds: 1 });
        assert!(is_suspect(key.as_deref(), t0 + Duration::from_secs(60)));
        assert!(!is_suspect(k("c2").as_deref(), t0), "别的会话不受影响");
        assert!(!is_suspect(request_key("c1", "fp2").as_deref(), t0), "同会话新的一轮是新请求");
        assert_eq!(on_full_round(key.as_deref(), M, false, t0), RoundVerdict::Overloaded { rounds: 2 }, "没带标记(并发)不升级");
        assert_eq!(on_full_round(key.as_deref(), M, true, t0 + Duration::from_secs(90)), RoundVerdict::Block { rounds: 3 });
        assert!(on_answered(key.as_deref(), M, t0 + Duration::from_secs(100)));
        assert!(!is_suspect(key.as_deref(), t0 + Duration::from_secs(100)), "正常出字后不再可疑");
        let late = t0 + Duration::from_secs(100) + WINDOW;
        assert_eq!(on_full_round(key.as_deref(), M, true, late), RoundVerdict::Overloaded { rounds: 1 }, "过期旧账从 1 数起");
    }

    #[test]
    fn 模型近期无成功不升级() {
        let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_for_test();
        let t0 = Instant::now();
        let key = k("c1");
        on_full_round(key.as_deref(), M, false, t0);
        assert!(matches!(on_full_round(key.as_deref(), M, true, t0), RoundVerdict::Held { rounds: 2, .. }));
        on_answered(None, "gemini-4-carbon", t0);
        assert!(matches!(on_full_round(key.as_deref(), M, true, t0), RoundVerdict::Held { .. }), "别的模型成功不作数");
        on_answered(None, M, t0);
        assert!(matches!(on_full_round(key.as_deref(), M, true, t0), RoundVerdict::Block { .. }));
        let stale = t0 + MODEL_OK_WINDOW;
        assert!(matches!(on_full_round(key.as_deref(), M, true, stale), RoundVerdict::Held { .. }), "成功太久以前不作数");
    }

    #[test]
    fn 升级过多熔断() {
        let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_for_test();
        let t0 = Instant::now();
        on_answered(None, M, t0);
        for i in 0..BREAKER_MAX {
            let key = k(&format!("c{i}"));
            on_full_round(key.as_deref(), M, false, t0);
            assert!(matches!(on_full_round(key.as_deref(), M, true, t0), RoundVerdict::Block { .. }));
        }
        let key = k("cx");
        on_full_round(key.as_deref(), M, false, t0);
        assert!(matches!(on_full_round(key.as_deref(), M, true, t0), RoundVerdict::Held { .. }), "熔断");
        on_answered(None, M, t0 + BREAKER_WINDOW);
        assert!(matches!(on_full_round(key.as_deref(), M, true, t0 + BREAKER_WINDOW), RoundVerdict::Block { .. }), "窗口过后恢复");
    }

    #[test]
    fn 带标记前过保险_标记判拦计入熔断() {
        let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_for_test();
        let t0 = Instant::now();
        assert_eq!(flag_allowed(M, t0), Err(NO_MODEL_OK), "模型近期无成功不带标记(整体故障时不升级)");
        on_answered(None, M, t0);
        assert_eq!(flag_allowed(M, t0), Ok(()));
        for _ in 0..BREAKER_MAX {
            assert_eq!(record_escalation(t0), Ok(()));
        }
        assert_eq!(record_escalation(t0), Err(BREAKER_OPEN), "熔断满了降回 529");
        assert_eq!(flag_allowed(M, t0), Err(BREAKER_OPEN), "熔断期间不再带标记");
        on_answered(None, M, t0 + BREAKER_WINDOW);
        assert_eq!(flag_allowed(M, t0 + BREAKER_WINDOW), Ok(()), "窗口过后恢复");
    }

    #[test]
    fn 空会话键不跟踪() {
        let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_for_test();
        let t0 = Instant::now();
        assert_eq!(request_key("", "fp"), None);
        assert_eq!(on_full_round(None, M, true, t0), RoundVerdict::Overloaded { rounds: 1 });
        assert!(!is_suspect(None, t0));
        assert!(!on_answered(None, M, t0));
    }
}
