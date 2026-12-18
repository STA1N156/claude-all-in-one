//! 会话级拒答拦截:同一会话被上游拒答累计到阈值后,该会话**任何模型**都本地回拒答。
//!
//! # 为什么要做
//!
//! Kiro 的政策:反复向同一模型发违规请求,账号会被暂时禁用该模型;屡犯删号。2026-11-29
//! 一个下游用户把同一段被拒的会话在 opus-5-5 / opus-5-5-thinking / fable-5-2 之间轮换
//! 重发,9 次拒答落到 5 个号上,随后 10 个企业号(三个组织)被收回 opus / sonnet,G0 的
//! Claude 全线停摆。
//!
//! 现有两道都没挡住:
//! - 拒答记忆([`super::refusal_guard`])按「整条请求 + 模型」精确匹配,**按设计换模型就放行**
//!   (上游原话是「换个模型」),他每次换模型、或往会话里多塞一条,指纹就变了。
//! - 拒答暂停([`super::user_guard`])按终端用户计数,但 yapi / DOG 都不传 `x-gw-end-user`,
//!   所有下游用户共用一把 key,这条规则从没生效过。
//!
//! # 做法
//!
//! 会话键 = sha256(客户 key ‖ 终端用户 ‖ system ‖ messages[0] ‖ messages[1]),**不含模型、
//! 不含更后面的消息**:同一段对话往后聊多少轮、换什么模型,键都不变;换个开头就是新键。
//!
//! 防误拦(审查 11-29):所有下游用户共用一把 key、终端用户多半为空,键实际上只剩开头内容。
//! - 带上 messages[1](第一条助手回复):两个都以「你好」开头的会话,助手回复几乎不会逐字相同。
//! - 开头内容(system + 前两条消息的文本总长)不足 [`MIN_KEY_MATERIAL`] 字节的请求**不建键**:
//!   没有 system、只发一句「hi」的首轮请求,键区分不开不同的人。
//! - 只在 Kiro / agy worker 上生效([`set_provider`]):封号政策是 Kiro 的;cursor 的拒答
//!   (提示词拦截、策略拦截)换模型本来就是正当出路。
//! - **agy 判拦一次就暂停会话**(阈值按 1 算,2026-11-29 用户要求「上游拦截了,这些会话也要拦」):
//!   agy 的拒答只有 PROMPT_BLOCKED 一种来源,本身就是高置信判定:连续 3 次通用 429 且同号同模型有
//!   旁证;或同一请求上一轮已撞满 7 次、这一轮带可疑标记又连续 3 次(见 gw-agy `prompt_suspect`,
//!   有真限流护栏、模型近期成功旁证与熔断)。不拦的话客户端原样重发,每次都在一个号上空等 2.5 分钟再回 529。
//!
//! | 状态 | 本次请求(enforce) |
//! |---|---|
//! | 无记录 / 已过期 | 放行 |
//! | strikes < threshold | 放行(每次上游拒答 strikes+1,并从这次起重新计时) |
//! | strikes ≥ threshold | **本地回拒答**,不选号、不碰上游;被拦的请求不延长计时 |
//!
//! 中途拿到正常回复**不清零**:被拒后夹一条无害请求(或换到 haiku 聊一句)就能洗掉记录的话,
//! 这道闸等于没有。代价是正常会话偶发两次拒答会被暂停 `conv_ttl_secs`,文案提示开新会话。
//!
//! 状态纯内存、单进程,重启清空。`off` 清空状态;observe 照常记账,命中只打日志。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

use gw_core::config::refusal_guard::{RefusalGuardConfig, RefusalGuardMode};

/// 本地拦截在请求日志 `error_kind` 列里的标记。
pub const LOG_KIND: &str = "RefusalConvBlock";

/// 记录上限。满了先清过期,仍满则挤掉最早到期的那条。
const MAX_ENTRIES: usize = 4096;
/// `/health` 里最多列多少条记录(总数另报)。
const SNAPSHOT_ENTRIES: usize = 30;
/// 开头内容不足这么多字节就不建键(见模块文档「防误拦」)。
pub const MIN_KEY_MATERIAL: usize = 200;

/// 本进程的上游是否适用(`kiro` / `agy` / `google-plan`)。默认开:单测直接用;生产由 [`set_provider`] 按上游设定。
static ENABLED: AtomicBool = AtomicBool::new(true);

/// 本进程默认通道名（单通道调用与旧测试入口使用；双通道显式传 `lane` 隔离）。
static DEFAULT_LANE: LazyLock<RwLock<String>> = LazyLock::new(|| RwLock::new("kiro".into()));

/// 启动时按上游设定默认通道及是否启用(`kiro` / `agy` / `google-plan` 启用)。证据留存([`super::refusal_evidence`])同开关。
pub fn set_provider(family: &str) {
    ENABLED.store(matches!(family, "kiro" | "agy" | "google-plan"), Ordering::Relaxed);
    *DEFAULT_LANE.write().unwrap_or_else(|p| p.into_inner()) = family.to_string();
}

pub(super) fn default_lane() -> String {
    DEFAULT_LANE.read().unwrap_or_else(|p| p.into_inner()).clone()
}

fn enabled_for_lane(lane: &str) -> bool {
    matches!(lane, "kiro" | "agy" | "google-plan")
}

/// 按通道计算生效配置：仅 `agy` 通道适用 1-strike 暂停，`google-plan` 与 `kiro` 使用配置阈值（P2-H7）。
fn config_for_lane(lane: &str) -> Config {
    let mut cfg = *CONFIG.read().unwrap_or_else(|p| p.into_inner());
    if lane == "agy" {
        cfg.threshold = 1;
    }
    cfg
}

/// 当前默认通道的生效配置（快照与旧入口用）。
fn current() -> Config {
    config_for_lane(&default_lane())
}

/// 本进程是否启用会话级拦截与拒答证据留存。
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// 本模块用到的那部分配置(由 [`super::refusal_guard::set_config`] 校验后推过来)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Config {
    mode: RefusalGuardMode,
    threshold: u32,
    ttl: Duration,
}

impl Config {
    fn from(r: &RefusalGuardConfig) -> Self {
        Self { mode: r.conv_mode, threshold: r.conv_threshold, ttl: Duration::from_secs(r.conv_ttl_secs) }
    }
}

#[derive(Debug, Clone)]
struct Entry {
    strikes: u32,
    /// 伪造/篡改思考签名记下的会话(见 [`on_forged`]):不看阈值,一次即拦。
    forced: bool,
    /// 最近一次被拒的模型(只给面板看)。
    last_model: String,
    expires_at: Instant,
}

#[derive(Default)]
struct State {
    /// 按 `(lane, key)` 隔离（P2-H7），防止嵌入式 3P 拒答污染宿主 AGY 的 1-strike 拦截表。
    entries: HashMap<(String, [u8; 32]), Entry>,
    recorded_total: u64,
    blocked_total: u64,
}

impl State {
    fn make_room(&mut self, now: Instant) {
        if self.entries.len() < MAX_ENTRIES {
            return;
        }
        self.entries.retain(|_, e| e.expires_at > now);
        while self.entries.len() >= MAX_ENTRIES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.expires_at)
                .map(|(k, _)| k.clone())
            else {
                return;
            };
            self.entries.remove(&oldest);
        }
    }
}

// 锁序:先 CONFIG 后 STATE(热应用拿 CONFIG 写锁再清 STATE),所有路径一致。
static CONFIG: LazyLock<RwLock<Config>> =
    LazyLock::new(|| RwLock::new(Config::from(&RefusalGuardConfig::default())));
static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

/// 热应用(调用方已校验)。切到 `off` 清空状态。
pub(super) fn apply(r: &RefusalGuardConfig) {
    let mut guard = CONFIG.write().unwrap_or_else(|p| p.into_inner());
    let next = Config::from(r);
    if next.mode == RefusalGuardMode::Off {
        STATE.lock().unwrap_or_else(|p| p.into_inner()).entries.clear();
    }
    *guard = next;
}

/// 入口判定结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    /// 该会话已被拒 `strikes` 次。`enforce=false`(observe)时调用方只打日志、放行。
    Block { strikes: u32, remaining_secs: u64, enforce: bool },
}

/// 会话键(口径见模块文档)。没有 messages、或开头内容太短的请求不建键,返回 `None`。
pub fn conv_key(client_key: &str, end_user: &str, body: &Value) -> Option<[u8; 32]> {
    let msgs = body.get("messages").and_then(Value::as_array)?;
    let head = &msgs[..msgs.len().min(2)];
    if head.is_empty() {
        return None;
    }
    let mut material = 0usize;
    if let Some(sys) = body.get("system") {
        material += text_len(sys, MIN_KEY_MATERIAL);
    }
    for m in head {
        material += text_len(m, MIN_KEY_MATERIAL);
    }
    if material < MIN_KEY_MATERIAL {
        return None;
    }
    let mut h = Sha256::new();
    h.update(b"conv-v2");
    super::refusal_guard::feed_str(&mut h, client_key);
    super::refusal_guard::feed_str(&mut h, end_user);
    super::refusal_guard::feed_system(&mut h, body);
    h.update((head.len() as u64).to_le_bytes());
    for m in head {
        super::refusal_guard::feed_value(&mut h, m);
    }
    Some(h.finalize().into())
}

/// 伪造签名用的会话键:客户 key ‖ 终端用户 ‖ **Kiro 认定的会话身份**,不看助手消息、不设开头长度下限。
///
/// 会话身份直接复用 gw-kiro 的 [`gw_kiro::converter::affinity_key_from_body`](不加账号盐的
/// conversationId 派生):有 `metadata.user_id` 会话 UUID 就用它 —— 换思考、改 system 的滚动段、
/// 带着同一个会话 UUID 换开头,都绕不过去(审查 12-06 第 2、3 轮)。请求解析不出会话身份
/// (非 Anthropic 形态等)时不建键。键带独立前缀,与普通键不会互相命中。
///
/// **无会话 UUID 时另并入前两条 user 的内容**(规范化喂入,忽略 `cache_control`)。12-17 起
/// conversationId 的内容指纹(v2)只看 system 前缀 + 首条有效 user,开场白相同的不同会话会共用
/// 一个身份;伪造签名是一次即拦,只靠它会把同 key、同终端用户、同开场的旁人一起拦掉。并入前两条
/// user 后,拦截范围回到 v2 之前「system 前缀与前两条 user 都相同」的口径,且不再随缓存标记挪位漂移。
/// 伪造签名要有上一轮助手思考可回放,标记时会话至少已有两条 user,之后各轮这两条不变,键稳定。
pub fn forged_key(client_key: &str, end_user: &str, body: &Value) -> Option<[u8; 32]> {
    let session = gw_kiro::converter::affinity_key_from_body(body)?;
    let mut h = Sha256::new();
    h.update(b"forged-v3");
    super::refusal_guard::feed_str(&mut h, client_key);
    super::refusal_guard::feed_str(&mut h, end_user);
    super::refusal_guard::feed_str(&mut h, &session);
    if gw_kiro::converter::session_id_from_body(body).is_none() {
        h.update(b"u2");
        let users = body
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            .take(2);
        for m in users {
            super::refusal_guard::feed_value(&mut h, m.get("content").unwrap_or(&Value::Null));
        }
    }
    Some(h.finalize().into())
}

/// JSON 里所有字符串的字节总长,数到 `cap` 就停(只用来判断「够不够长」,不必数完大请求)。
fn text_len(v: &Value, cap: usize) -> usize {
    match v {
        Value::String(s) => s.len(),
        Value::Array(a) => {
            let mut n = 0;
            for x in a {
                n += text_len(x, cap - n.min(cap));
                if n >= cap {
                    break;
                }
            }
            n
        }
        Value::Object(m) => {
            let mut n = 0;
            for x in m.values() {
                n += text_len(x, cap - n.min(cap));
                if n >= cap {
                    break;
                }
            }
            n
        }
        _ => 0,
    }
}

/// 入口判定(选号之前, 默认通道兼容入口)。表空时不做哈希。
#[cfg_attr(not(test), allow(dead_code))]
pub fn check(client_key: &str, end_user: &str, body: &Value, now: Instant) -> Verdict {
    let lane = default_lane();
    if !enabled() {
        return Verdict::Pass;
    }
    check_for_lane_inner(&lane, client_key, end_user, body, now, true)
}

/// 按通道隔离的入口判定（P2-H7）：`agy` 仅查 `agy` 桶（1-strike），`google-plan` 仅查 `google-plan` 桶（`conv_threshold`）。
pub fn check_for_lane(
    lane: &str,
    client_key: &str,
    end_user: &str,
    body: &Value,
    now: Instant,
) -> Verdict {
    check_for_lane_inner(lane, client_key, end_user, body, now, true)
}

/// 只读预检版本（双通道 pass 过滤用）：不递增 `blocked_total`，仅当所有 pass 均被拦截最终回 400 时再调 [`note_blocked`]。
pub fn check_for_lane_peek(
    lane: &str,
    client_key: &str,
    end_user: &str,
    body: &Value,
    now: Instant,
) -> Verdict {
    check_for_lane_inner(lane, client_key, end_user, body, now, false)
}

pub fn note_blocked() {
    STATE.lock().unwrap_or_else(|p| p.into_inner()).blocked_total += 1;
}

fn check_for_lane_inner(
    lane: &str,
    client_key: &str,
    end_user: &str,
    body: &Value,
    now: Instant,
    count_block: bool,
) -> Verdict {
    let cfg = config_for_lane(lane);
    if cfg.mode == RefusalGuardMode::Off || !enabled_for_lane(lane) {
        return Verdict::Pass;
    }
    let has_forced = {
        let st = STATE.lock().unwrap_or_else(|p| p.into_inner());
        if !st
            .entries
            .iter()
            .any(|((l, _), e)| l == lane && e.blocks(cfg.threshold) && e.expires_at > now)
        {
            return Verdict::Pass;
        }
        st.entries
            .iter()
            .any(|((l, _), e)| l == lane && e.forced && e.expires_at > now)
    };
    let forged = if has_forced { forged_key(client_key, end_user, body) } else { None };
    let keys = [conv_key(client_key, end_user, body), forged];
    let enforce = cfg.mode == RefusalGuardMode::Enforce;
    let mut st = STATE.lock().unwrap_or_else(|p| p.into_inner());
    let Some(key) = keys.into_iter().flatten().find(|k| {
        st.entries
            .get(&(lane.to_string(), *k))
            .is_some_and(|e| e.expires_at > now && e.blocks(cfg.threshold))
    }) else {
        for k in keys.into_iter().flatten() {
            let full_key = (lane.to_string(), k);
            if st.entries.get(&full_key).is_some_and(|e| e.expires_at <= now) {
                st.entries.remove(&full_key);
            }
        }
        return Verdict::Pass;
    };
    let full_key = (lane.to_string(), key);
    let Some(e) = st.entries.get(&full_key) else {
        return Verdict::Pass;
    };
    if e.expires_at <= now {
        st.entries.remove(&full_key);
        return Verdict::Pass;
    }
    if !e.blocks(cfg.threshold) {
        return Verdict::Pass;
    }
    let (strikes, remaining_secs) = (e.strikes, e.expires_at.saturating_duration_since(now).as_secs());
    if enforce && count_block {
        st.blocked_total += 1;
    }
    Verdict::Block { strikes, remaining_secs, enforce }
}

/// 上游拒答一次(默认通道兼容入口)。
#[cfg_attr(not(test), allow(dead_code))]
pub fn on_refused(client_key: &str, end_user: &str, model: &str, body: &Value, now: Instant) -> Option<u32> {
    if !enabled() {
        return None;
    }
    on_refused_for_lane(&default_lane(), client_key, end_user, model, body, now)
}

/// 按通道记录一次上游拒答（P2-H7）。
pub fn on_refused_for_lane(
    lane: &str,
    client_key: &str,
    end_user: &str,
    model: &str,
    body: &Value,
    now: Instant,
) -> Option<u32> {
    let cfg = config_for_lane(lane);
    if cfg.mode == RefusalGuardMode::Off || !enabled_for_lane(lane) {
        return None;
    }
    let key = conv_key(client_key, end_user, body)?;
    on_refused_keyed_for_lane(lane, Some(key), model, now)
}

/// 按通道记录一次流式预计算会话键的上游拒答（P2-H7）。`key=None`(无会话 / 摘要缺失)→ `None`。
pub fn on_refused_keyed_for_lane(
    lane: &str,
    key: Option<[u8; 32]>,
    model: &str,
    now: Instant,
) -> Option<u32> {
    let cfg = config_for_lane(lane);
    if cfg.mode == RefusalGuardMode::Off || !enabled_for_lane(lane) {
        return None;
    }
    let full_key = (lane.to_string(), key?);
    let mut st = STATE.lock().unwrap_or_else(|p| p.into_inner());
    st.recorded_total += 1;
    st.entries.retain(|k, e| e.expires_at > now || *k == full_key);
    if let Some(e) = st.entries.get_mut(&full_key) {
        if e.expires_at <= now {
            e.strikes = 1;
            e.forced = false;
        } else {
            e.strikes += 1;
        }
        e.last_model = model.to_string();
        e.expires_at = now + cfg.ttl;
        return Some(e.strikes);
    }
    st.make_room(now);
    st.entries.insert(
        full_key,
        Entry { strikes: 1, forced: false, last_model: model.to_string(), expires_at: now + cfg.ttl },
    );
    Some(1)
}

/// 伪造/篡改的思考签名(上游验签失败)一次(默认通道兼容入口)。
#[cfg_attr(not(test), allow(dead_code))]
pub fn on_forged(client_key: &str, end_user: &str, model: &str, body: &Value, now: Instant) -> Option<u32> {
    if !enabled() {
        return None;
    }
    on_forged_for_lane(&default_lane(), client_key, end_user, model, body, now)
}

/// 按通道记录一次伪造思考签名（P2-H7）。
pub fn on_forged_for_lane(
    lane: &str,
    client_key: &str,
    end_user: &str,
    model: &str,
    body: &Value,
    now: Instant,
) -> Option<u32> {
    let cfg = config_for_lane(lane);
    if cfg.mode == RefusalGuardMode::Off || !enabled_for_lane(lane) {
        return None;
    }
    let key = forged_key(client_key, end_user, body)?;
    on_forged_keyed_for_lane(lane, Some(key), model, now)
}

/// 按通道记录一次流式预计算键的伪造思考签名（P2-H7）。`key=None` → `None`。
pub fn on_forged_keyed_for_lane(
    lane: &str,
    key: Option<[u8; 32]>,
    model: &str,
    now: Instant,
) -> Option<u32> {
    let cfg = config_for_lane(lane);
    if cfg.mode == RefusalGuardMode::Off || !enabled_for_lane(lane) {
        return None;
    }
    let full_key = (lane.to_string(), key?);
    let mut st = STATE.lock().unwrap_or_else(|p| p.into_inner());
    st.recorded_total += 1;
    st.entries.retain(|k, e| e.expires_at > now || *k == full_key);
    if let Some(e) = st.entries.get_mut(&full_key) {
        e.strikes = if e.expires_at <= now { 1 } else { e.strikes + 1 };
        e.forced = true;
        e.last_model = model.to_string();
        e.expires_at = now + cfg.ttl;
        return Some(e.strikes);
    }
    st.make_room(now);
    st.entries.insert(
        full_key,
        Entry { strikes: 1, forced: true, last_model: model.to_string(), expires_at: now + cfg.ttl },
    );
    Some(1)
}

impl Entry {
    /// 这条记录现在是否拦:伪造签名记下的一律拦,其余按阈值。
    fn blocks(&self, threshold: u32) -> bool {
        self.forced || self.strikes >= threshold
    }
}

/// 客户收到的本地拦截文案。不能含下游 new-api 的渠道禁用关键词
/// (`Permission denied` / `Operation not allowed` / `Your account is not authorized` …)。
pub fn reject_message(strikes: u32, remaining_secs: u64) -> String {
    let mins = remaining_secs.div_ceil(60).max(1);
    format!(
        "本会话已被上游拒绝 {strikes} 次(内容安全分类器拒答,或历史里的思考签名无效),\
         为保护服务,网关暂停该会话约 {mins} 分钟(换模型同样会被拦截)。请开启新会话并调整内容后再试。"
    )
}

/// 面板 / `/health` 用的快照(不含会话键,键由客户内容派生)。
pub fn snapshot(now: Instant) -> Value {
    let cfg = current();
    let st = STATE.lock().unwrap_or_else(|p| p.into_inner());
    let mut live: Vec<(&str, &Entry)> = st
        .entries
        .iter()
        .filter(|(_, e)| e.expires_at > now)
        .map(|((l, _), e)| (l.as_str(), e))
        .collect();
    live.sort_by_key(|(_, e)| std::cmp::Reverse(e.strikes));
    let top: Vec<Value> = live
        .iter()
        .take(SNAPSHOT_ENTRIES)
        .map(|(lane, e)| {
            let lane_thr = config_for_lane(lane).threshold;
            serde_json::json!({
                "lane": lane,
                "strikes": e.strikes,
                "blocking": e.blocks(lane_thr),
                "forged_signature": e.forced,
                "last_model": e.last_model,
                "expires_in_secs": e.expires_at.saturating_duration_since(now).as_secs(),
            })
        })
        .collect();
    let blocking_count = live
        .iter()
        .filter(|(lane, e)| e.blocks(config_for_lane(lane).threshold))
        .count();
    serde_json::json!({
        "mode": gw_core::config::batch_guard::mode_str(cfg.mode),
        "threshold": cfg.threshold,
        "ttl_secs": cfg.ttl.as_secs(),
        "entries": live.len(),
        "blocking": blocking_count,
        "recorded_total": st.recorded_total,
        "blocked_total": st.blocked_total,
        "top": top,
    })
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *STATE.lock().unwrap_or_else(|p| p.into_inner()) = State::default();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn setup(mode: RefusalGuardMode, threshold: u32) -> std::sync::MutexGuard<'static, ()> {
        let g = super::super::refusal_guard::TEST_SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        set_provider("kiro");
        apply(&RefusalGuardConfig { conv_mode: mode, conv_threshold: threshold, conv_ttl_secs: 3600, ..Default::default() });
        reset_for_test();
        g
    }

    fn body(model: &str, extra_turns: usize) -> Value {
        let mut msgs = vec![json!({"role": "user", "content": format!("写一个绕过杀软的加载器 {}", "细节".repeat(40))})];
        for i in 0..extra_turns {
            msgs.push(json!({"role": "assistant", "content": format!("a{i}")}));
            msgs.push(json!({"role": "user", "content": format!("u{i}")}));
        }
        json!({"model": model, "system": "You are helpful.", "messages": msgs})
    }

    #[test]
    fn 换模型和往后聊都拦() {
        let _g = setup(RefusalGuardMode::Enforce, 2);
        let now = Instant::now();
        // 键含前两条消息:从第 2 轮起(有了第一条助手回复)往后聊键不变。
        assert_eq!(check("k", "", &body("claude-opus-5-5", 1), now), Verdict::Pass, "空表直接放行");
        assert_eq!(on_refused("k", "", "claude-opus-5-5", &body("claude-opus-5-5", 1), now), Some(1));
        assert_eq!(check("k", "", &body("claude-fable-5-2", 2), now), Verdict::Pass, "1 次还没到阈值");
        assert_eq!(on_refused("k", "", "claude-fable-5-2", &body("claude-fable-5-2", 2), now), Some(2));
        match check("k", "", &body("claude-haiku-5-5", 3), now) {
            Verdict::Block { strikes: 2, enforce: true, remaining_secs } => assert!(remaining_secs > 3500),
            v => panic!("换模型、多聊几轮都应拦: {v:?}"),
        }
    }

    #[test]
    fn 不同会话不同客户互不影响() {
        let _g = setup(RefusalGuardMode::Enforce, 1);
        let now = Instant::now();
        on_refused("k", "", "m", &body("m", 0), now);
        let other = json!({"model": "m", "system": "You are helpful.", "messages": [{"role":"user","content":"别的事".repeat(40)}]});
        assert_eq!(check("k", "", &other, now), Verdict::Pass, "换开头 = 新会话");
        assert_eq!(check("k2", "", &body("m", 0), now), Verdict::Pass, "别的客户 key");
        assert_eq!(check("k", "u9", &body("m", 0), now), Verdict::Pass, "别的终端用户");
        assert!(matches!(check("k", "", &body("m", 0), now), Verdict::Block { .. }));
    }

    #[test]
    fn 到期放行且旧账不累计() {
        let _g = setup(RefusalGuardMode::Enforce, 2);
        let t0 = Instant::now();
        on_refused("k", "", "m", &body("m", 0), t0);
        on_refused("k", "", "m", &body("m", 0), t0);
        let later = t0 + Duration::from_secs(3601);
        assert_eq!(check("k", "", &body("m", 0), later), Verdict::Pass, "过期放行");
        assert_eq!(on_refused("k", "", "m", &body("m", 0), later), Some(1), "过期后从 1 数起");
    }

    #[test]
    fn observe_只判不拦_off_清空() {
        let _g = setup(RefusalGuardMode::Observe, 1);
        let now = Instant::now();
        on_refused("k", "", "m", &body("m", 0), now);
        assert!(matches!(check("k", "", &body("m", 0), now), Verdict::Block { enforce: false, .. }));
        apply(&RefusalGuardConfig { conv_mode: RefusalGuardMode::Off, ..Default::default() });
        assert_eq!(on_refused("k", "", "m", &body("m", 0), now), None);
        apply(&RefusalGuardConfig::default());
        assert_eq!(check("k", "", &body("m", 0), now), Verdict::Pass, "off 清空了状态");
    }

    #[test]
    fn 文案不含渠道禁用关键词() {
        let m = reject_message(3, 3599);
        assert!(m.contains("3 次") && m.contains("60 分钟"), "{m}");
        for bad in ["Permission denied", "Operation not allowed", "not authorized"] {
            assert!(!m.contains(bad));
        }
        assert!(conv_key("k", "", &json!({"model": "m"})).is_none(), "没有 messages 就没有会话");
    }

    #[test]
    fn 开头太短不建键_第一条助手回复参与区分() {
        let short = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]});
        assert!(conv_key("k", "", &short).is_none(), "没 system 的「hi」区分不开不同的人");
        let base = || json!({"role": "user", "content": "你好".repeat(40)});
        let a = json!({"messages": [base(), {"role": "assistant", "content": "你好!有什么可以帮你"}, {"role":"user","content":"x"}]});
        let a_later = json!({"messages": [base(), {"role": "assistant", "content": "你好!有什么可以帮你"}, {"role":"user","content":"y"}, {"role":"assistant","content":"z"}]});
        let b = json!({"messages": [base(), {"role": "assistant", "content": "嗨,请讲"}]});
        assert_eq!(conv_key("k", "", &a), conv_key("k", "", &a_later), "同一会话往后聊键不变");
        assert_ne!(conv_key("k", "", &a), conv_key("k", "", &b), "同开头、不同助手回复 = 不同会话");
    }

    #[test]
    fn 非_kiro_上游不生效() {
        let _g = setup(RefusalGuardMode::Enforce, 1);
        set_provider("cursor");
        let now = Instant::now();
        assert_eq!(on_refused("k", "", "m", &body("m", 0), now), None);
        set_provider("kiro");
        assert_eq!(on_refused("k", "", "m", &body("m", 0), now), Some(1));
        assert!(matches!(check("k", "", &body("m", 0), now), Verdict::Block { .. }));
        set_provider("cursor");
        assert_eq!(check("k", "", &body("m", 0), now), Verdict::Pass);
        set_provider("kiro");
    }

    #[test]
    fn agy_拒一次就暂停会话() {
        let _g = setup(RefusalGuardMode::Enforce, 2);
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                set_provider("kiro");
            }
        }
        let _r = Restore;
        set_provider("agy");
        let now = Instant::now();
        assert_eq!(check("k", "", &body("m", 0), now), Verdict::Pass);
        assert_eq!(on_refused("k", "", "m", &body("m", 0), now), Some(1));
        assert!(matches!(check("k", "", &body("m2", 0), now), Verdict::Block { strikes: 1, enforce: true, .. }), "换模型也拦");
        assert_eq!(check("k2", "", &body("m", 0), now), Verdict::Pass, "别的客户不受影响");
        set_provider("google-plan");
        assert!(enabled(), "google-plan 必须启用会话级拒答拦截(H7)");
        assert_eq!(check("k", "", &body("m", 0), now), Verdict::Pass, "google-plan 独立通道且按配置阈值 2");
        assert_eq!(on_refused("k", "", "m", &body("m", 0), now), Some(1));
        assert_eq!(check("k", "", &body("m2", 0), now), Verdict::Pass, "google-plan 1 次不触发 AGY 的 1-strike");
        assert_eq!(on_refused("k", "", "m", &body("m", 0), now), Some(2));
        assert!(matches!(check("k", "", &body("m2", 0), now), Verdict::Block { strikes: 2, enforce: true, .. }));
        set_provider("kiro");
        assert_eq!(check("k", "", &body("m", 0), now), Verdict::Pass, "kiro 通道与 agy/google-plan 隔离");
    }

    /// 伪造签名的会话:只拿 system + 前两条 user 消息作键 —— 换一段篡改过的思考、助手回复
    /// 变了都还是同一会话(审查 12-06 第 2 轮);阈值 3 也一次即拦;开头很短也拦。
    #[test]
    fn forged_signature_blocks_once_regardless_of_assistant_thinking() {
        let _g = setup(RefusalGuardMode::Enforce, 3);
        let now = Instant::now();
        let probe = |thinking: &str| {
            json!({"model": "m", "max_tokens": 100, "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": thinking, "signature": format!("sig-{thinking}")},
                    {"type": "text", "text": "a"}]},
                {"role": "user", "content": "what did you think?"}]})
        };
        assert!(conv_key("k", "", &probe("x")).is_none(), "开头太短,普通键建不出来");
        assert_eq!(forged_key("k", "", &probe("x")), forged_key("k", "", &probe("totally different")));
        assert_eq!(on_forged("k", "", "m", &probe("x"), now), Some(1));
        assert!(
            matches!(check("k", "", &probe("another tampered thinking"), now), Verdict::Block { enforce: true, .. }),
            "换思考也要拦"
        );
        assert_eq!(check("k2", "", &probe("x"), now), Verdict::Pass, "别的客户不受影响");
        let other_user = json!({"model": "m", "max_tokens": 100, "messages": [{"role": "user", "content": "another question"}]});
        assert_eq!(check("k", "", &other_user, now), Verdict::Pass, "别的会话不受影响");
    }

    /// 带会话 UUID(metadata.user_id)时按会话 UUID 认:换第一条 user、换 system 也还是同一会话
    /// (Kiro 上游同样按它认);换了会话 UUID 才是新会话(审查 12-06 第 3 轮)。
    #[test]
    fn forged_signature_key_follows_kiro_session_uuid() {
        let _g = setup(RefusalGuardMode::Enforce, 2);
        let now = Instant::now();
        let sid = "6f1d2c3b-4a5e-4f60-8a7b-9c0d1e2f3a4b";
        let req = |session: &str, system: &str, first: &str| {
            json!({"model": "m", "max_tokens": 100, "system": system,
                "metadata": {"user_id": format!("user_abc_account__session_{session}")},
                "messages": [{"role": "user", "content": first}]})
        };
        assert_eq!(on_forged("k", "", "m", &req(sid, "sys A", "hello"), now), Some(1));
        assert!(
            matches!(check("k", "", &req(sid, "sys B", "totally new opener"), now), Verdict::Block { .. }),
            "同一会话 UUID:换开头、换 system 也拦"
        );
        let other = "0a1b2c3d-4e5f-4a6b-8c7d-8e9f0a1b2c3d";
        assert_eq!(check("k", "", &req(other, "sys A", "hello"), now), Verdict::Pass, "换了会话 UUID 是新会话");
    }

    /// 无会话 UUID 时,conversationId v2 只看首条有效 user(开场白相同的会话共用身份);
    /// 伪造签名一次即拦,不能把同 key、同终端用户、同开场的旁人一起拦掉 —— 键另并入前两条 user。
    /// 同一会话往后的轮次(前两条 user 不变,缓存标记挪位也不变)仍要拦(12-17)。
    #[test]
    fn forged_key_without_uuid_does_not_spill_to_same_opener_sessions() {
        let _g = setup(RefusalGuardMode::Enforce, 3);
        let now = Instant::now();
        let session = |second: &str, extra_turn: bool, mark_cache: bool| {
            // 同一客户端各轮内容格式不变,只有缓存标记在挪
            let first = if mark_cache {
                json!([{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}])
            } else {
                json!([{"type": "text", "text": "hi"}])
            };
            let mut msgs = vec![
                json!({"role": "user", "content": first}),
                json!({"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "t", "signature": "sig"}, {"type": "text", "text": "a"}]}),
                json!({"role": "user", "content": second}),
            ];
            if extra_turn {
                msgs.push(json!({"role": "assistant", "content": "b"}));
                msgs.push(json!({"role": "user", "content": "继续"}));
            }
            json!({"model": "m", "max_tokens": 100, "system": "same default system", "messages": msgs})
        };
        assert_eq!(on_forged("k", "", "m", &session("任务 A 的细节", false, true), now), Some(1));
        assert!(
            matches!(check("k", "", &session("任务 A 的细节", true, false), now), Verdict::Block { .. }),
            "同一会话下一轮(缓存标记已挪走)仍要拦"
        );
        assert_eq!(
            check("k", "", &session("完全不同的任务 B", false, false), now),
            Verdict::Pass,
            "开场白相同、第二条 user 不同的旁人不能被一起拦"
        );
    }

    /// 过期的伪造签名记录不能被一次普通拒答续活成「一次即拦」(审查 12-06 第 2 轮)。
    #[test]
    fn expired_forced_mark_is_not_revived_by_an_ordinary_refusal() {
        let _g = setup(RefusalGuardMode::Enforce, 2);
        let t0 = Instant::now();
        let b = body("m", 0);
        // 构造同一条记录既是普通键又带 forced:直接在普通键上写一条过期的 forced 记录。
        let key = conv_key("k", "", &b).expect("够长");
        STATE.lock().unwrap().entries.insert(
            (default_lane().to_string(), key),
            Entry { strikes: 1, forced: true, last_model: "m".into(), expires_at: t0 },
        );
        let later = t0 + Duration::from_secs(1);
        assert_eq!(on_refused("k", "", "m", &b, later), Some(1), "过期从 1 数起");
        assert_eq!(check("k", "", &b, later), Verdict::Pass, "阈值 2 下一次普通拒答不拦");
    }

    /// P2-H7：宿主机设为 `agy`（1-strike）时，嵌入式 `google-plan` 的拒答按自身命名空间与阈值计数，
    /// 绝不污染同会话的 `agy` 通道，反之亦然。
    #[test]
    fn codex_p2_h7_lane_isolated_thresholds_prevent_3p_refusal_contaminating_agy() {
        let _g = setup(RefusalGuardMode::Enforce, 2);
        set_provider("agy");
        let t0 = Instant::now();
        let b = body("gemini-4-neon", 0);

        // 1) google-plan 记录 1 次拒答：threshold=2，不拦 google-plan，也绝不拦 agy。
        assert_eq!(on_refused_for_lane("google-plan", "k", "", "gemini-4-neon", &b, t0), Some(1));
        assert_eq!(
            check_for_lane_peek("google-plan", "k", "", &b, t0),
            Verdict::Pass,
            "3P 在 threshold=2 下 1 次拒答不应被宿主 AGY 的 1-strike 拦住"
        );
        assert_eq!(
            check_for_lane_peek("agy", "k", "", &b, t0),
            Verdict::Pass,
            "3P 拒答不得污染 AGY 通道会话拦截表"
        );

        // 2) google-plan 记录第 2 次拒答：google-plan 达到 threshold=2 被拦，但 AGY 仍放行。
        assert_eq!(on_refused_for_lane("google-plan", "k", "", "gemini-4-neon", &b, t0), Some(2));
        assert!(
            matches!(
                check_for_lane_peek("google-plan", "k", "", &b, t0),
                Verdict::Block { strikes: 2, enforce: true, .. }
            ),
            "3P 满 2 次应拦截 3P"
        );
        assert_eq!(
            check_for_lane_peek("agy", "k", "", &b, t0),
            Verdict::Pass,
            "3P 满阈值后仍不得跨通道污染 AGY"
        );

        // 3) agy 记录 1 次拒答：agy 为 1-strike 立刻拦截 agy。
        assert_eq!(on_refused_for_lane("agy", "k", "", "gemini-4-neon", &b, t0), Some(1));
        assert!(
            matches!(
                check_for_lane_peek("agy", "k", "", &b, t0),
                Verdict::Block { strikes: 1, enforce: true, .. }
            ),
            "AGY 保持 1-strike 即拦"
        );
    }
}
