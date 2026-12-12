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

/// 本进程的上游是否适用(只 Kiro)。默认开:单测直接用;生产由 [`set_provider`] 按上游设定。
static ENABLED: AtomicBool = AtomicBool::new(true);

/// agy worker:判拦一次即暂停(见模块文档)。
static ONE_STRIKE: AtomicBool = AtomicBool::new(false);

/// 启动时按上游设定是否启用(`kiro` / `agy` 启用)。证据留存([`super::refusal_evidence`])同开关。
pub fn set_provider(family: &str) {
    ENABLED.store(matches!(family, "kiro" | "agy"), Ordering::Relaxed);
    ONE_STRIKE.store(family == "agy", Ordering::Relaxed);
}

/// 当前生效配置:agy worker 的阈值按 1 算。
fn current() -> Config {
    let mut cfg = *CONFIG.read().unwrap_or_else(|p| p.into_inner());
    if ONE_STRIKE.load(Ordering::Relaxed) {
        cfg.threshold = 1;
    }
    cfg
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
    entries: HashMap<[u8; 32], Entry>,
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
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.expires_at).map(|(k, _)| *k) else {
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
/// conversationId 派生):有 `metadata.user_id` 会话 UUID 就用它;否则 = 剥掉滚动指纹的
/// system 前 8192 字节 + 前两条 user 消息。上游认同一会话,本地就认同一会话 —— 换思考、
/// 改 system 的滚动段或 8192 字节后的内容、带着同一个会话 UUID 换开头,都绕不过去
/// (审查 12-06 第 2、3 轮)。请求解析不出会话身份(非 Anthropic 形态等)时不建键。
/// 代价:同 key、同会话身份的别人也会被拦(会话 UUID 不会撞;无 UUID 时需 system 前缀与
/// 前两条 user 消息逐字相同)。键带独立前缀,与普通键不会互相命中。
pub fn forged_key(client_key: &str, end_user: &str, body: &Value) -> Option<[u8; 32]> {
    let session = gw_kiro::converter::affinity_key_from_body(body)?;
    let mut h = Sha256::new();
    h.update(b"forged-v2");
    super::refusal_guard::feed_str(&mut h, client_key);
    super::refusal_guard::feed_str(&mut h, end_user);
    super::refusal_guard::feed_str(&mut h, &session);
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

/// 入口判定(选号之前)。表空时不做哈希。
pub fn check(client_key: &str, end_user: &str, body: &Value, now: Instant) -> Verdict {
    let cfg = current();
    if cfg.mode == RefusalGuardMode::Off || !enabled() {
        return Verdict::Pass;
    }
    // 只有「已到阈值且未过期」的记录才可能拦:没有就不做哈希(绝大多数请求走这里)。
    // 表上限 4096、实际只有最近一小时被拒过的会话,线性扫一遍比哈希一次大请求便宜得多。
    let has_forced = {
        let st = STATE.lock().unwrap_or_else(|p| p.into_inner());
        if !st.entries.values().any(|e| e.blocks(cfg.threshold) && e.expires_at > now) {
            return Verdict::Pass;
        }
        st.entries.values().any(|e| e.forced && e.expires_at > now)
    };
    // 哈希放在锁外(system 可能几十 KB)。普通键(到阈值才拦)+ 伪造签名键(forced,一次即拦)。
    // 伪造签名键要把整个请求体反序列化一遍(多 MB 图片时不便宜):只有表里确有未过期的
    // forced 记录时才算(审查 12-06 第 4 轮)。
    let forged = if has_forced { forged_key(client_key, end_user, body) } else { None };
    let keys = [conv_key(client_key, end_user, body), forged];
    let enforce = cfg.mode == RefusalGuardMode::Enforce;
    let mut st = STATE.lock().unwrap_or_else(|p| p.into_inner());
    let Some(key) = keys.into_iter().flatten().find(|k| {
        st.entries.get(k).is_some_and(|e| e.expires_at > now && e.blocks(cfg.threshold))
    }) else {
        // 顺手删掉命中的过期记录(免得过期的 forced 标记被后来的普通拒答续活)。
        for k in keys.into_iter().flatten() {
            if st.entries.get(&k).is_some_and(|e| e.expires_at <= now) {
                st.entries.remove(&k);
            }
        }
        return Verdict::Pass;
    };
    let Some(e) = st.entries.get(&key) else {
        return Verdict::Pass;
    };
    if e.expires_at <= now {
        st.entries.remove(&key);
        return Verdict::Pass;
    }
    if !e.blocks(cfg.threshold) {
        return Verdict::Pass;
    }
    let (strikes, remaining_secs) = (e.strikes, e.expires_at.saturating_duration_since(now).as_secs());
    if enforce {
        st.blocked_total += 1;
    }
    Verdict::Block { strikes, remaining_secs, enforce }
}

/// 上游拒答一次:该会话 strikes+1,从现在起重新计时。返回累计次数(`off` / 无会话 → `None`)。
pub fn on_refused(client_key: &str, end_user: &str, model: &str, body: &Value, now: Instant) -> Option<u32> {
    let cfg = current();
    if cfg.mode == RefusalGuardMode::Off || !enabled() {
        return None;
    }
    let key = conv_key(client_key, end_user, body)?;
    let mut st = STATE.lock().unwrap_or_else(|p| p.into_inner());
    st.recorded_total += 1;
    // 顺手清过期(拒答很少,这里扫一遍不心疼),免得表里堆满早该放行的旧账。
    st.entries.retain(|k, e| e.expires_at > now || *k == key);
    if let Some(e) = st.entries.get_mut(&key) {
        // 过期的记录从零数起(到期就该放行,不能把一小时前的旧账算进来);
        // 过期的伪造签名标记也一并清掉,不能被一次普通拒答续活(审查 12-06 第 2 轮)。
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
    st.entries.insert(key, Entry { strikes: 1, forced: false, last_model: model.to_string(), expires_at: now + cfg.ttl });
    Some(1)
}

/// 伪造/篡改的思考签名(上游验签失败)一次:该会话记为 forced —— **不看阈值,一次即拦**,
/// 键见 [`forged_key`](复用 Kiro 的会话身份,换思考绕不过去)。2026-12-06 用户定「假签名直接报错、拦截会话」。
/// 返回累计次数(`off` / 无会话 → `None`)。
pub fn on_forged(client_key: &str, end_user: &str, model: &str, body: &Value, now: Instant) -> Option<u32> {
    let cfg = current();
    if cfg.mode == RefusalGuardMode::Off || !enabled() {
        return None;
    }
    let key = forged_key(client_key, end_user, body)?;
    let mut st = STATE.lock().unwrap_or_else(|p| p.into_inner());
    st.recorded_total += 1;
    st.entries.retain(|k, e| e.expires_at > now || *k == key);
    if let Some(e) = st.entries.get_mut(&key) {
        e.strikes = if e.expires_at <= now { 1 } else { e.strikes + 1 };
        e.forced = true;
        e.last_model = model.to_string();
        e.expires_at = now + cfg.ttl;
        return Some(e.strikes);
    }
    st.make_room(now);
    st.entries.insert(key, Entry { strikes: 1, forced: true, last_model: model.to_string(), expires_at: now + cfg.ttl });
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
    let mut live: Vec<&Entry> = st.entries.values().filter(|e| e.expires_at > now).collect();
    live.sort_by_key(|e| std::cmp::Reverse(e.strikes));
    let top: Vec<Value> = live
        .iter()
        .take(SNAPSHOT_ENTRIES)
        .map(|e| {
            serde_json::json!({
                "strikes": e.strikes,
                "blocking": e.blocks(cfg.threshold),
                "forged_signature": e.forced,
                "last_model": e.last_model,
                "expires_in_secs": e.expires_at.saturating_duration_since(now).as_secs(),
            })
        })
        .collect();
    serde_json::json!({
        "mode": gw_core::config::batch_guard::mode_str(cfg.mode),
        "threshold": cfg.threshold,
        "ttl_secs": cfg.ttl.as_secs(),
        "entries": live.len(),
        "blocking": live.iter().filter(|e| e.blocks(cfg.threshold)).count(),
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
        set_provider("kiro");
        assert_eq!(check("k", "", &body("m", 0), now), Verdict::Pass, "kiro 仍按阈值 2");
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

    /// 过期的伪造签名记录不能被一次普通拒答续活成「一次即拦」(审查 12-06 第 2 轮)。
    #[test]
    fn expired_forced_mark_is_not_revived_by_an_ordinary_refusal() {
        let _g = setup(RefusalGuardMode::Enforce, 2);
        let t0 = Instant::now();
        let b = body("m", 0);
        // 构造同一条记录既是普通键又带 forced:直接在普通键上写一条过期的 forced 记录。
        let key = conv_key("k", "", &b).expect("够长");
        STATE.lock().unwrap().entries.insert(
            key,
            Entry { strikes: 1, forced: true, last_model: "m".into(), expires_at: t0 },
        );
        let later = t0 + Duration::from_secs(1);
        assert_eq!(on_refused("k", "", "m", &b, later), Some(1), "过期从 1 数起");
        assert_eq!(check("k", "", &b, later), Verdict::Pass, "阈值 2 下一次普通拒答不拦");
    }
}
