//! 按终端用户的批量检测:单轮量 / 新会话速率 / 拒答暂停。只对带 `x-gw-end-user` 的请求生效。
//!
//! # 为什么要做
//!
//! 2026-11-20 凌晨 某 yapi 用户 把 OpenCode 当批量引擎跑论文标注:每篇论文开一个新会话、
//! 并发跑,每个会话 = 一条起标题(单轮无工具)+ 一条真正干活的请求(OpenCode 系统提示 +
//! 工具,约 10k token)。模板规则([`super::batch_guard`])只数「单轮无工具」,拦下的全是
//! 无害的起标题请求;干活的请求带工具,根本不进统计 —— 72% 被上游拒答,约 15 个号被封。
//! 而所有下游用户共用同一个 caio key,按模板全局计数还会把别人的同款模板(OpenCode 起标题)
//! 一起拦掉。所以这里按 (客户 key, 终端用户) 单独计数、不看模板:
//!
//! | 规则 | 计数对象 | 窗口 / 暂停 | 判定后暂停什么 |
//! |---|---|---|---|
//! | `volume` | 无工具且 1~3 条消息 | `batch_guard_window_secs` / `batch_guard_user_block_secs` | 该用户同形态的请求 |
//! | `session` | 只有一条 user 消息(开新对话;带不带工具、子代理都算) | 同上 | 该用户开新对话的请求 |
//! | `refusal` | 上游拒答(零产出 + 答到一半 `stop_reason=refusal`) | `refusal_guard_storm_window_secs` / `refusal_guard_pause_secs`(默认 10 分钟内 3 次 → 停 10 分钟) | 该用户**全部**请求(任何模型) |
//!
//! 拒答暂停只按终端用户算:不带终端用户的请求**不按客户 key 算**,那会把整个下游站一起停掉。
//!
//! 一次判定 + 它的暂停期 = 一个事件(episode),拦截文案带 `[GW-GUARD:<rule>:<episode>]`,
//! 下游据此记警告次数(见 [`super::guard_notice`])。暂停期内同形态请求不再计数;到期后从零数起。
//!
//! # 模式
//!
//! 三条规则各自 off / observe / enforce。observe 照常判定(建事件、只打一次 warn),不拦;
//! 热切到 enforce 后,还在暂停期内的事件立即生效(先观察、再拦)。切到 off 清掉该规则的
//! 计数与事件。状态纯内存、单进程(一个 worker 服务一个池),重启清空。
//! 没有终端用户的请求完全不经过这里(行为与改动前一致)。

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use gw_core::config::batch_guard::{mode_str, BatchGuardConfig, BatchGuardMode};
use gw_core::config::refusal_guard::RefusalGuardConfig;

use super::guard_notice::{episode_id, wall_ms, Rule, Scope};

/// 在记的用户数上限。满了先清空闲的,仍满则挤掉最久没来的(优先挤没在暂停中的)。
const MAX_USERS: usize = 8192;
/// `/health` 里最多列多少个暂停中的事件(总数另报)。
const SNAPSHOT_FLAGS: usize = 50;
/// 计数的规则,按拦截优先级排:拒答暂停拦该用户全部请求,先看。
const RULES: [Rule; 3] = [Rule::Refusal, Rule::Session, Rule::Volume];

/// 一条规则的模式与阈值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleConfig {
    pub mode: BatchGuardMode,
    pub threshold: u32,
}

/// 本模块的有效配置。键分散在两段热设置里(`batch_guard_*` 与 `refusal_guard_storm_*` /
/// `refusal_guard_pause_secs`),由各自的 `set_config` 校验通过后推过来([`apply_batch`] /
/// [`apply_refusal`])。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserGuardConfig {
    /// volume / session 的计数窗口与暂停时长。
    pub window_secs: u64,
    pub block_secs: u64,
    pub volume: RuleConfig,
    pub session: RuleConfig,
    pub storm: RuleConfig,
    /// 拒答暂停自己的计数窗口与暂停时长。
    pub storm_window_secs: u64,
    pub pause_secs: u64,
}

impl UserGuardConfig {
    fn from_parts(b: &BatchGuardConfig, r: &RefusalGuardConfig) -> Self {
        Self {
            window_secs: b.window_secs,
            block_secs: b.user_block_secs,
            volume: RuleConfig { mode: b.volume_mode, threshold: b.volume_threshold },
            session: RuleConfig { mode: b.session_mode, threshold: b.session_threshold },
            storm: RuleConfig { mode: r.storm_mode, threshold: r.storm_threshold },
            storm_window_secs: r.storm_window_secs,
            pause_secs: r.pause_secs,
        }
    }

    /// 这条规则的 (计数窗口, 暂停时长)。
    fn timing(&self, rule: Rule) -> (Duration, Duration) {
        let (window, block) = match rule {
            Rule::Refusal => (self.storm_window_secs, self.pause_secs),
            _ => (self.window_secs, self.block_secs),
        };
        (Duration::from_secs(window), Duration::from_secs(block))
    }

    fn rule(&self, rule: Rule) -> RuleConfig {
        match rule {
            Rule::Volume => self.volume,
            Rule::Session => self.session,
            Rule::Refusal => self.storm,
            // 模板规则不在这里计数(见 batch_guard)。
            Rule::Template => RuleConfig { mode: BatchGuardMode::Off, threshold: u32::MAX },
        }
    }
}

impl Default for UserGuardConfig {
    fn default() -> Self {
        Self::from_parts(&BatchGuardConfig::default(), &RefusalGuardConfig::default())
    }
}

// 锁序:**先 CONFIG 后 STATE**,所有路径一致 —— 热应用(`switch`)拿 CONFIG 写锁再拿 STATE;
// 入口判定 / 收尾记账 / 快照拿 CONFIG 读锁再拿 STATE,并且**读锁一直拿到 STATE 改完**。
// 若先拷一份配置就放掉读锁,`off` 热切换可能夹在「读配置」与「改状态」之间:在途请求拿着
// 旧的 enforce 配置把事件写进刚被清空的表 —— 关掉之后还拦一条,重新打开时这条旧事件还会复活。
// 没有任何路径先拿 STATE 再拿 CONFIG(不会死锁);热应用的调用方(batch_guard / refusal_guard
// 的 set_config)在外层另拿着它们自己的配置写锁,本模块拿着锁时从不回调它们。
static CONFIG: LazyLock<RwLock<UserGuardConfig>> = LazyLock::new(|| RwLock::new(UserGuardConfig::default()));
static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn config_read() -> std::sync::RwLockReadGuard<'static, UserGuardConfig> {
    CONFIG.read().unwrap_or_else(|p| p.into_inner())
}

fn state_lock() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|p| p.into_inner())
}

/// 批量拦截配置热应用的一部分(窗口、暂停时长、volume、session)。调用方已校验。
pub(super) fn apply_batch(b: &BatchGuardConfig) {
    let mut guard = CONFIG.write().unwrap_or_else(|p| p.into_inner());
    let next = UserGuardConfig {
        storm: guard.storm,
        storm_window_secs: guard.storm_window_secs,
        pause_secs: guard.pause_secs,
        ..UserGuardConfig::from_parts(b, &RefusalGuardConfig::default())
    };
    switch(&mut guard, next);
}

/// 拒答记忆配置热应用的一部分(拒答暂停)。调用方已校验。
pub(super) fn apply_refusal(r: &RefusalGuardConfig) {
    let mut guard = CONFIG.write().unwrap_or_else(|p| p.into_inner());
    let next = UserGuardConfig {
        storm: RuleConfig { mode: r.storm_mode, threshold: r.storm_threshold },
        storm_window_secs: r.storm_window_secs,
        pause_secs: r.pause_secs,
        ..*guard
    };
    switch(&mut guard, next);
}

/// 换配置。切到 off 的规则清掉计数与事件:关掉就该是干净的,重新打开从零开始,
/// 不能让关闭前的旧事件一打开就拦人。其余变化不清状态(observe → enforce 立即生效)。
fn switch(cur: &mut UserGuardConfig, next: UserGuardConfig) {
    let off = BatchGuardMode::Off;
    let turned_off: Vec<Rule> =
        RULES.into_iter().filter(|&r| next.rule(r).mode == off && cur.rule(r).mode != off).collect();
    if !turned_off.is_empty() {
        state_lock().clear_rules(&turned_off);
    }
    *cur = next;
}

/// 当前配置的一份拷贝。只给测试用:生产路径要在同一把读锁下改状态(见 CONFIG 处的锁序说明)。
#[cfg(test)]
fn current() -> UserGuardConfig {
    *config_read()
}

/// 请求形态(只看结构,不看内容)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Shape {
    /// 无工具且 1~3 条消息:脚本 / SDK 单轮调用的样子(编程客户端的主对话带工具、轮数多)。
    pub light: bool,
    /// 只有一条 user 消息:开新对话(子代理首轮也是这个样子)。
    pub new_session: bool,
}

impl Shape {
    pub fn of(body: &Value) -> Self {
        let msgs = body.get("messages").and_then(Value::as_array);
        let n = msgs.map_or(0, Vec::len);
        let has_tools = body.get("tools").and_then(Value::as_array).is_some_and(|t| !t.is_empty());
        let first_role = msgs.and_then(|m| m.first()).and_then(|m| m.get("role")).and_then(Value::as_str);
        Self { light: !has_tools && (1..=3).contains(&n), new_session: n == 1 && first_role == Some("user") }
    }

    fn matches(self, rule: Rule) -> bool {
        match rule {
            Rule::Refusal => true,
            Rule::Session => self.new_session,
            Rule::Volume => self.light,
            Rule::Template => false,
        }
    }
}

/// 一条规则对本次请求的结论(命中才有)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub rule: Rule,
    /// 是否真的拦(enforce);observe 下为 false。
    pub block: bool,
    /// 判定时窗口内的计数。
    pub count: u32,
    /// 是不是**这一条**触发的判定(调用方据此只打一次 warn)。
    pub newly: bool,
    pub episode: String,
    /// 暂停还剩多久。
    pub remaining: Duration,
}

#[derive(Default)]
struct Track {
    /// 窗口内的计数时刻(最多保留 threshold 个,够判定即可)。
    hits: VecDeque<Instant>,
    flag: Option<Flag>,
}

#[derive(Debug, Clone, Copy)]
struct Flag {
    /// 判定时刻(墙上毫秒),episode 的输入。
    start_ms: u64,
    until: Instant,
    count: u32,
    /// 判定后又命中了多少条(含被拦的)。
    since: u64,
}

impl Track {
    /// 还在暂停期内的事件;过期的顺手清掉。
    fn live_flag(&mut self, now: Instant) -> Option<&mut Flag> {
        if self.flag.is_some_and(|f| f.until <= now) {
            self.flag = None;
        }
        self.flag.as_mut()
    }

    /// 记一次;窗口内够阈值即建事件并清空计数。返回新建的事件。
    fn count(&mut self, now: Instant, window: Duration, threshold: u32, block_for: Duration) -> Option<Flag> {
        let cap = threshold.max(1) as usize;
        while self.hits.front().is_some_and(|&x| now.saturating_duration_since(x) >= window) {
            self.hits.pop_front();
        }
        self.hits.push_back(now);
        while self.hits.len() > cap {
            self.hits.pop_front();
        }
        if self.hits.len() < cap {
            return None;
        }
        let flag = Flag { start_ms: wall_ms(now), until: now + block_for, count: cap as u32, since: 0 };
        self.hits.clear();
        self.flag = Some(flag);
        Some(flag)
    }
}

struct UserState {
    client_key: String,
    end_user: String,
    refusal: Track,
    session: Track,
    volume: Track,
    last_seen: Instant,
}

impl UserState {
    fn new(scope: Scope<'_>, now: Instant) -> Self {
        Self {
            client_key: scope.client_key.to_string(),
            end_user: scope.end_user.to_string(),
            refusal: Track::default(),
            session: Track::default(),
            volume: Track::default(),
            last_seen: now,
        }
    }

    fn track(&self, rule: Rule) -> Option<&Track> {
        match rule {
            Rule::Refusal => Some(&self.refusal),
            Rule::Session => Some(&self.session),
            Rule::Volume => Some(&self.volume),
            Rule::Template => None,
        }
    }

    fn track_mut(&mut self, rule: Rule) -> Option<&mut Track> {
        match rule {
            Rule::Refusal => Some(&mut self.refusal),
            Rule::Session => Some(&mut self.session),
            Rule::Volume => Some(&mut self.volume),
            Rule::Template => None,
        }
    }

    fn has_live_flag(&self, now: Instant) -> bool {
        RULES.iter().filter_map(|&r| self.track(r)).any(|t| t.flag.is_some_and(|f| f.until > now))
    }

    fn episode(&self, rule: Rule, flag: &Flag) -> String {
        episode_id(&self.client_key, &self.end_user, rule, flag.start_ms)
    }

    fn make_hit(&self, rule: Rule, flag: &Flag, block: bool, newly: bool, now: Instant) -> Hit {
        Hit {
            rule,
            block,
            count: flag.count,
            newly,
            episode: self.episode(rule, flag),
            remaining: flag.until.saturating_duration_since(now),
        }
    }
}

#[derive(Default)]
struct State {
    users: HashMap<String, UserState>,
    flagged_total: u64,
    blocked_total: u64,
}

fn user_key(scope: Scope<'_>) -> String {
    format!("{}\0{}", scope.client_key, scope.end_user)
}

impl State {
    fn user_mut(&mut self, scope: Scope<'_>, now: Instant, window: Duration) -> &mut UserState {
        let key = user_key(scope);
        if !self.users.contains_key(&key) && self.users.len() >= MAX_USERS {
            self.make_room(now, window);
        }
        let u = self.users.entry(key).or_insert_with(|| UserState::new(scope, now));
        u.last_seen = now;
        u
    }

    /// 用户表满了:先清掉窗口内没来过、也没在暂停中的,仍满则挤掉最久没来的(优先没在暂停中的)。
    /// `window` 取各规则窗口里最长的那个(调用方给)。
    fn make_room(&mut self, now: Instant, window: Duration) {
        self.users.retain(|_, u| u.has_live_flag(now) || now.saturating_duration_since(u.last_seen) < window);
        while self.users.len() >= MAX_USERS {
            let victim = self
                .users
                .iter()
                .min_by_key(|(_, u)| (u.has_live_flag(now), u.last_seen))
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    self.users.remove(&k);
                }
                None => break,
            }
        }
    }

    fn clear_rules(&mut self, rules: &[Rule]) {
        for u in self.users.values_mut() {
            for &r in rules {
                if let Some(t) = u.track_mut(r) {
                    *t = Track::default();
                }
            }
        }
    }
}

/// 入口判定(选号之前)。返回命中的规则,按拦截优先级排;第一条 `block` 的就是要拦的那条,
/// 拦了就不再往下数(被拦的请求不碰上游,不该再算进别的规则)。
pub fn check(scope: Scope<'_>, shape: Shape, now: Instant) -> Vec<Hit> {
    // 配置读锁拿到状态改完为止(锁序见 CONFIG 处的说明)。
    let cfg = config_read();
    check_with(&cfg, &mut state_lock(), scope, shape, now)
}

/// 用户表清理时「最近来过」的判据:各规则窗口取最长。
fn idle_window(cfg: &UserGuardConfig) -> Duration {
    Duration::from_secs(cfg.window_secs.max(cfg.storm_window_secs))
}

fn check_with(cfg: &UserGuardConfig, st: &mut State, scope: Scope<'_>, shape: Shape, now: Instant) -> Vec<Hit> {
    let applies = |r: Rule| cfg.rule(r).mode != BatchGuardMode::Off && shape.matches(r);
    let mut hits = Vec::new();
    // 只有拒答暂停在看(它在收尾时计数):查已有的表项即可,不为每条请求建表项。
    let counted = applies(Rule::Session) || applies(Rule::Volume);
    let user = if counted {
        st.user_mut(scope, now, idle_window(cfg))
    } else if applies(Rule::Refusal) {
        match st.users.get_mut(&user_key(scope)) {
            Some(u) => u,
            None => return hits,
        }
    } else {
        return hits;
    };
    for rule in RULES.into_iter().filter(|&r| applies(r)) {
        let rc = cfg.rule(rule);
        let (window, block_for) = cfg.timing(rule);
        let Some(track) = user.track_mut(rule) else { continue };
        let found = match track.live_flag(now) {
            Some(f) => {
                f.since += 1;
                Some((*f, false))
            }
            // 拒答暂停在请求收尾时计数([`record_refusal`]),入口只看有没有暂停中的事件。
            None if rule == Rule::Refusal => None,
            None => track.count(now, window, rc.threshold, block_for).map(|f| (f, true)),
        };
        if let Some((flag, newly)) = found {
            let hit = user.make_hit(rule, &flag, rc.mode == BatchGuardMode::Enforce, newly, now);
            let stop = hit.block;
            hits.push(hit);
            if stop {
                break;
            }
        }
    }
    st.flagged_total += hits.iter().filter(|h| h.newly).count() as u64;
    st.blocked_total += u64::from(hits.iter().any(|h| h.block));
    hits
}

/// 请求收尾时记一次上游拒答(零产出拒答,或答到一半 `stop_reason=refusal`)。
/// 返回本次触发的判定(调用方据此打 warn);暂停期内的拒答不再计数(同一事件)。
pub fn record_refusal(scope: Scope<'_>, now: Instant) -> Option<Hit> {
    // 配置读锁拿到状态改完为止(锁序见 CONFIG 处的说明)。
    let cfg = config_read();
    record_refusal_with(&cfg, &mut state_lock(), scope, now)
}

fn record_refusal_with(cfg: &UserGuardConfig, st: &mut State, scope: Scope<'_>, now: Instant) -> Option<Hit> {
    let rc = cfg.storm;
    if rc.mode == BatchGuardMode::Off {
        return None;
    }
    let (window, pause) = cfg.timing(Rule::Refusal);
    let user = st.user_mut(scope, now, idle_window(cfg));
    if user.refusal.live_flag(now).is_some() {
        return None;
    }
    let flag = user.refusal.count(now, window, rc.threshold, pause)?;
    let hit = user.make_hit(Rule::Refusal, &flag, rc.mode == BatchGuardMode::Enforce, true, now);
    st.flagged_total += 1;
    Some(hit)
}

/// 面板 / `/health` 用的快照。列出暂停中的事件(终端用户、规则、编号、剩余秒数),不列客户 key。
pub fn snapshot(now: Instant) -> Value {
    let cfg = config_read();
    let st = state_lock();
    snapshot_with(&cfg, &st, now)
}

fn snapshot_with(cfg: &UserGuardConfig, st: &State, now: Instant) -> Value {
    let mut active: Vec<(u64, Value)> = Vec::new();
    for u in st.users.values() {
        for rule in RULES {
            let Some(f) = u.track(rule).and_then(|t| t.flag).filter(|f| f.until > now) else { continue };
            let remaining = f.until.saturating_duration_since(now).as_secs();
            active.push((
                remaining,
                serde_json::json!({
                    "end_user": u.end_user,
                    "rule": rule.as_str(),
                    "episode": u.episode(rule, &f),
                    "count": f.count,
                    "since": f.since,
                    "remaining_secs": remaining,
                }),
            ));
        }
    }
    active.sort_by_key(|a| std::cmp::Reverse(a.0));
    let active_total = active.len();
    let rule_view = |r: RuleConfig| serde_json::json!({"mode": mode_str(r.mode), "threshold": r.threshold});
    let mut refusal = rule_view(cfg.storm);
    refusal["window_secs"] = serde_json::json!(cfg.storm_window_secs);
    refusal["pause_secs"] = serde_json::json!(cfg.pause_secs);
    serde_json::json!({
        "window_secs": cfg.window_secs,
        "block_secs": cfg.block_secs,
        "volume": rule_view(cfg.volume),
        "session": rule_view(cfg.session),
        "refusal_pause": refusal,
        "users": st.users.len(),
        "flagged_total": st.flagged_total,
        "blocked_total": st.blocked_total,
        "active_total": active_total,
        "active": active.into_iter().take(SNAPSHOT_FLAGS).map(|(_, v)| v).collect::<Vec<_>>(),
    })
}

/// 全局状态是进程级的:碰本模块全局配置 / 状态的测试(worker 入口级测试)要清干净。
#[cfg(test)]
pub(crate) fn reset_for_test() {
    *state_lock() = State::default();
}

/// 测试用:走与热应用相同的路径换配置(CONFIG 写锁 → `switch`)。
#[cfg(test)]
fn replace_config_for_test(next: UserGuardConfig) {
    let mut guard = CONFIG.write().unwrap_or_else(|p| p.into_inner());
    switch(&mut guard, next);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KEY: &str = "sk-shared";

    fn cfg(mode: BatchGuardMode) -> UserGuardConfig {
        let rc = |threshold| RuleConfig { mode, threshold };
        UserGuardConfig {
            window_secs: 600,
            block_secs: 1800,
            volume: rc(5),
            session: rc(4),
            storm: rc(3),
            storm_window_secs: 600,
            pause_secs: 600,
        }
    }

    fn user(end_user: &str) -> Scope<'_> {
        Scope { client_key: KEY, end_user }
    }

    /// 无工具单轮:同时是 light 和 new_session。
    fn title() -> Shape {
        Shape::of(&json!({"system": "You are a title generator", "messages": [{"role": "user", "content": "x"}]}))
    }

    /// 带工具的新会话(OpenCode 干活的那条):只算 new_session。
    fn agent_first() -> Shape {
        Shape::of(&json!({"tools": [{"name": "bash"}], "messages": [{"role": "user", "content": "x"}]}))
    }

    /// 带工具的多轮对话:什么都不算。
    fn agent_turn() -> Shape {
        Shape::of(&json!({"tools": [{"name": "bash"}], "messages": [
            {"role": "user", "content": "a"}, {"role": "assistant", "content": "b"}, {"role": "user", "content": "c"}]}))
    }

    fn at(t: Instant, secs: u64) -> Instant {
        t + Duration::from_secs(secs)
    }

    #[test]
    fn shape_classification() {
        assert_eq!(title(), Shape { light: true, new_session: true });
        assert_eq!(agent_first(), Shape { light: false, new_session: true });
        assert_eq!(agent_turn(), Shape::default());
        let three = Shape::of(&json!({"messages": [
            {"role": "user", "content": "a"}, {"role": "assistant", "content": "b"}, {"role": "user", "content": "c"}]}));
        assert_eq!(three, Shape { light: true, new_session: false }, "≤3 条无工具算单轮量");
        let four = Shape::of(&json!({"messages": [
            {"role": "user", "content": "a"}, {"role": "assistant", "content": "b"},
            {"role": "user", "content": "c"}, {"role": "assistant", "content": "d"}]}));
        assert_eq!(four, Shape::default());
        assert!(!Shape::of(&json!({"messages": [{"role": "assistant", "content": "a"}]})).new_session);
        assert_eq!(Shape::of(&json!({})), Shape::default());
    }

    #[test]
    fn volume_flags_at_threshold_and_blocks_light_requests_only() {
        let c = UserGuardConfig { session: RuleConfig { mode: BatchGuardMode::Off, threshold: 4 }, ..cfg(BatchGuardMode::Enforce) };
        let mut st = State::default();
        let t = Instant::now();
        for i in 0..4 {
            assert!(check_with(&c, &mut st, user("yapi:1"), title(), at(t, i)).is_empty(), "第 {i} 条未到阈值");
        }
        let hits = check_with(&c, &mut st, user("yapi:1"), title(), at(t, 4));
        assert_eq!(hits.len(), 1);
        let h = &hits[0];
        assert_eq!((h.rule, h.block, h.newly, h.count), (Rule::Volume, true, true, 5));
        assert_eq!(h.remaining, Duration::from_secs(1800));
        // 暂停期内:单轮量请求继续被拦(同一事件),带工具的多轮对话照常放行。
        let again = check_with(&c, &mut st, user("yapi:1"), title(), at(t, 5));
        assert_eq!((again[0].block, again[0].newly), (true, false));
        assert_eq!(again[0].episode, h.episode, "同一事件同一编号");
        assert!(check_with(&c, &mut st, user("yapi:1"), agent_turn(), at(t, 5)).is_empty());
        assert_eq!((st.flagged_total, st.blocked_total), (1, 2));
    }

    #[test]
    fn hits_outside_window_do_not_count() {
        let c = cfg(BatchGuardMode::Enforce);
        let mut st = State::default();
        let t = Instant::now();
        // 每 200 秒一条,600 秒窗口内最多 3 条,到不了 4/5。
        for i in 0..30 {
            assert!(check_with(&c, &mut st, user("yapi:1"), title(), at(t, i * 200)).is_empty());
        }
    }

    #[test]
    fn session_counts_new_conversations_with_or_without_tools() {
        let c = UserGuardConfig { volume: RuleConfig { mode: BatchGuardMode::Off, threshold: 5 }, ..cfg(BatchGuardMode::Enforce) };
        let mut st = State::default();
        let t = Instant::now();
        // OpenCode 当批量引擎:起标题 + 带工具的首轮交替,都算开新对话。
        for i in 0..3 {
            let s = if i % 2 == 0 { agent_first() } else { title() };
            assert!(check_with(&c, &mut st, user("yapi:u123"), s, at(t, i)).is_empty());
        }
        let hits = check_with(&c, &mut st, user("yapi:u123"), agent_first(), at(t, 3));
        assert_eq!((hits[0].rule, hits[0].block, hits[0].newly, hits[0].count), (Rule::Session, true, true, 4));
        // 已在进行的对话(多轮)不受影响。
        assert!(check_with(&c, &mut st, user("yapi:u123"), agent_turn(), at(t, 4)).is_empty());
        assert!(check_with(&c, &mut st, user("yapi:u123"), agent_first(), at(t, 4))[0].block);
    }

    #[test]
    fn users_are_isolated_under_one_shared_key() {
        let c = cfg(BatchGuardMode::Enforce);
        let mut st = State::default();
        let t = Instant::now();
        // 两个用户共用一个 caio key、发同一模板,交替各 3 条:谁都没到阈值(4/5)。
        for i in 0..3 {
            assert!(check_with(&c, &mut st, user("yapi:1"), title(), at(t, i)).is_empty());
            assert!(check_with(&c, &mut st, user("yapi:2"), title(), at(t, i)).is_empty());
        }
        // 用户 1 再发一条 → 新会话判定;用户 2 不受牵连。
        assert!(check_with(&c, &mut st, user("yapi:1"), title(), at(t, 3))[0].block);
        assert!(check_with(&c, &mut st, user("yapi:2"), agent_turn(), at(t, 3)).is_empty());
        assert!(check_with(&c, &mut st, user("dog:1"), title(), at(t, 3)).is_empty(), "别的站同号用户也是另一个人");
    }

    #[test]
    fn observe_flags_once_without_blocking_then_enforce_takes_over() {
        let mut st = State::default();
        let t = Instant::now();
        let obs = cfg(BatchGuardMode::Observe);
        let mut newly = 0;
        for i in 0..10 {
            for h in check_with(&obs, &mut st, user("yapi:1"), title(), at(t, i)) {
                assert!(!h.block, "observe 不拦");
                newly += usize::from(h.newly);
            }
        }
        assert_eq!(newly, 2, "session 与 volume 各判定一次,只打一次 warn");
        assert_eq!(st.blocked_total, 0);
        // 热切到 enforce:暂停期内的事件立即生效。
        let hits = check_with(&cfg(BatchGuardMode::Enforce), &mut st, user("yapi:1"), title(), at(t, 11));
        assert_eq!(hits.len(), 1, "拦下就不再往下数");
        assert!(hits[0].block && !hits[0].newly);
    }

    #[test]
    fn episode_is_stable_within_block_and_new_after_expiry() {
        let c = UserGuardConfig { session: RuleConfig { mode: BatchGuardMode::Off, threshold: 4 }, ..cfg(BatchGuardMode::Enforce) };
        let mut st = State::default();
        let t = Instant::now();
        // 从 `from` 起连发 5 条,返回第一次命中(就是触发判定的那一条)。
        let flag = |st: &mut State, from: u64| {
            (from..from + 5).find_map(|i| check_with(&c, st, user("yapi:1"), title(), at(t, i)).pop()).unwrap()
        };
        let first = flag(&mut st, 0);
        assert!(first.newly);
        let mid = check_with(&c, &mut st, user("yapi:1"), title(), at(t, 1000)).pop().unwrap();
        assert_eq!(mid.episode, first.episode, "暂停期内同一编号");
        assert!(mid.remaining < first.remaining, "剩余时间在走");
        // 暂停 1800 秒到期:重新从零数,下一次判定是新事件。
        assert!(check_with(&c, &mut st, user("yapi:1"), title(), at(t, 1805)).is_empty(), "到期放行");
        let second = flag(&mut st, 1806);
        assert!(second.newly);
        assert_ne!(second.episode, first.episode, "到期后再判定换新编号");
    }

    #[test]
    fn refusal_storm_blocks_every_request_of_that_user() {
        let c = cfg(BatchGuardMode::Enforce);
        let mut st = State::default();
        let t = Instant::now();
        assert_eq!(record_refusal_with(&c, &mut st, user("yapi:u123"), at(t, 0)), None);
        assert_eq!(record_refusal_with(&c, &mut st, user("yapi:u123"), at(t, 1)), None);
        let h = record_refusal_with(&c, &mut st, user("yapi:u123"), at(t, 2)).unwrap();
        assert_eq!((h.rule, h.block, h.newly, h.count), (Rule::Refusal, true, true, 3));
        // 暂停期内:什么形态都拦,而且编号与判定时一致。
        for s in [agent_turn(), agent_first(), title()] {
            let hits = check_with(&c, &mut st, user("yapi:u123"), s, at(t, 3));
            assert_eq!(hits.len(), 1);
            assert_eq!((hits[0].rule, hits[0].block, &hits[0].episode), (Rule::Refusal, true, &h.episode));
        }
        assert_eq!(h.remaining, Duration::from_secs(600), "拒答暂停用 pause_secs,不用 block_secs");
        assert_eq!(record_refusal_with(&c, &mut st, user("yapi:u123"), at(t, 4)), None, "暂停期内不再计数");
        assert!(check_with(&c, &mut st, user("yapi:9"), agent_turn(), at(t, 3)).is_empty(), "别的用户不受影响");
        assert!(!check_with(&c, &mut st, user("yapi:u123"), agent_turn(), at(t, 2 + 599)).is_empty(), "10 分钟内仍暂停");
        assert!(check_with(&c, &mut st, user("yapi:u123"), agent_turn(), at(t, 2 + 600)).is_empty(), "10 分钟后放行");
    }

    #[test]
    fn refusal_window_is_its_own_setting() {
        // 拒答窗口 60 秒:每 40 秒被拒一次,窗口内最多 2 次,到不了 3。
        let c = UserGuardConfig { storm_window_secs: 60, ..cfg(BatchGuardMode::Enforce) };
        let mut st = State::default();
        let t = Instant::now();
        for i in 0..10 {
            assert_eq!(record_refusal_with(&c, &mut st, user("u"), at(t, i * 40)), None);
        }
        // 同样的节奏,窗口 600 秒 → 第 3 次就暂停。
        let wide = cfg(BatchGuardMode::Enforce);
        let mut st2 = State::default();
        let hits: Vec<_> = (0..3).filter_map(|i| record_refusal_with(&wide, &mut st2, user("u"), at(t, i * 40))).collect();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn refusal_storm_observe_never_blocks_and_off_ignores() {
        let mut st = State::default();
        let t = Instant::now();
        let obs = cfg(BatchGuardMode::Observe);
        for i in 0..2 {
            record_refusal_with(&obs, &mut st, user("u"), at(t, i));
        }
        assert!(!record_refusal_with(&obs, &mut st, user("u"), at(t, 2)).unwrap().block);
        assert!(check_with(&obs, &mut st, user("u"), agent_turn(), at(t, 3)).iter().all(|h| !h.block));
        let off = cfg(BatchGuardMode::Off);
        let mut st2 = State::default();
        for i in 0..10 {
            assert_eq!(record_refusal_with(&off, &mut st2, user("u"), at(t, i)), None);
        }
        assert!(st2.users.is_empty(), "关掉不建表项");
    }

    #[test]
    fn refusal_only_check_does_not_create_entries() {
        let c = cfg(BatchGuardMode::Enforce);
        let mut st = State::default();
        assert!(check_with(&c, &mut st, user("u"), agent_turn(), Instant::now()).is_empty());
        assert!(st.users.is_empty(), "没有在计数的规则时不为每条请求建表项");
    }

    #[test]
    fn user_table_is_bounded() {
        let c = cfg(BatchGuardMode::Observe);
        let mut st = State::default();
        let t = Instant::now();
        for i in 0..(MAX_USERS + 50) {
            let name = format!("yapi:{i}");
            check_with(&c, &mut st, user(&name), title(), t + Duration::from_millis(i as u64));
        }
        assert!(st.users.len() <= MAX_USERS, "{}", st.users.len());
    }

    #[test]
    fn snapshot_lists_active_episodes_without_client_key() {
        let c = cfg(BatchGuardMode::Enforce);
        let mut st = State::default();
        let t = Instant::now();
        for i in 0..3 {
            record_refusal_with(&c, &mut st, user("yapi:u123"), at(t, i));
        }
        let snap = snapshot_with(&c, &st, at(t, 10));
        assert_eq!(snap["active_total"], 1);
        assert_eq!(snap["active"][0]["end_user"], "yapi:u123");
        assert_eq!(snap["active"][0]["rule"], "refusal");
        assert_eq!(snap["refusal_pause"]["mode"], "enforce");
        assert_eq!(snap["refusal_pause"]["pause_secs"], 600);
        assert!(!snap.to_string().contains(KEY), "快照不带客户 key");
    }

    /// 热切到 off 不能夹进在途判定的「读配置 → 改状态」之间。
    ///
    /// 做法:测试先拿住 STATE,让在途判定 A 卡在 STATE 上;等确认 A 此时**仍拿着 CONFIG 读锁**
    /// (`try_write` 拿不到)再发起关闭 B。B 必须等 A 改完状态才能换配置并清表,所以关掉之后
    /// 不留事件、重新打开也不复活。旧写法(先拷配置、放锁、再拿 STATE)下 A 等 STATE 时不拿
    /// 读锁,`try_write` 一直拿得到,这条测试会在等待处超时失败。
    #[test]
    fn off_switch_cannot_interleave_with_an_in_flight_check() {
        // 碰全局配置 / 状态:和其它碰它们的测试串行(它们都持这把锁)。
        let _serial = super::super::refusal_guard::TEST_SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        struct Restore(UserGuardConfig);
        impl Drop for Restore {
            fn drop(&mut self) {
                replace_config_for_test(self.0);
                reset_for_test();
            }
        }
        let _restore = Restore(current());
        let off_rule = RuleConfig { mode: BatchGuardMode::Off, threshold: 1 };
        let enforce = UserGuardConfig {
            session: RuleConfig { mode: BatchGuardMode::Enforce, threshold: 1 },
            volume: off_rule,
            storm: off_rule,
            ..cfg(BatchGuardMode::Enforce)
        };
        replace_config_for_test(enforce);
        reset_for_test();
        let scope = Scope { client_key: KEY, end_user: "race:1" };

        let held = state_lock();
        let a = std::thread::spawn(move || check(scope, title(), Instant::now()));
        let deadline = Instant::now() + Duration::from_secs(5);
        while CONFIG.try_write().is_ok() {
            assert!(Instant::now() < deadline, "在途判定等 STATE 时必须仍拿着 CONFIG 读锁");
            std::thread::sleep(Duration::from_millis(1));
        }
        let b = std::thread::spawn(move || {
            replace_config_for_test(UserGuardConfig { session: RuleConfig { mode: BatchGuardMode::Off, threshold: 1 }, ..enforce })
        });
        drop(held);
        let hits = a.join().unwrap();
        b.join().unwrap();
        assert!(hits.iter().all(|h| h.block), "A 用的是完整一份 enforce 配置: {hits:?}");

        // 关掉时清干净了;重新打开(阈值调高,一条不够判定)不会复活关闭前的旧事件。
        replace_config_for_test(UserGuardConfig { session: RuleConfig { mode: BatchGuardMode::Enforce, threshold: 100 }, ..enforce });
        assert!(check(scope, title(), Instant::now()).is_empty(), "关闭前的旧事件复活了");
    }

    #[test]
    fn default_config_matches_plan() {
        let c = UserGuardConfig::default();
        assert_eq!((c.window_secs, c.block_secs), (600, 1800));
        assert_eq!(c.volume, RuleConfig { mode: BatchGuardMode::Observe, threshold: 60 });
        assert_eq!(c.session, RuleConfig { mode: BatchGuardMode::Observe, threshold: 40 });
        assert_eq!(c.storm, RuleConfig { mode: BatchGuardMode::Enforce, threshold: 3 });
        assert_eq!((c.storm_window_secs, c.pause_secs), (600, 600), "10 分钟内 3 次 → 停 10 分钟");
    }
}
