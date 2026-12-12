//! Antigravity 会话前缀缓存命中模拟器与请求体 Token 兜底估算(`cache_sim`)。
//!
//! ## 设计背景(2026-11-15 本机实测 agy 用量口径后定稿)
//!
//! 1. **agy 给的真实用量分两层**:
//!    - 每个模型步骤结束推 `usage_update.used` = 该步上下文总量(输入 + 输出),**不拆缓存**;
//!    - `session/prompt` 收尾(end_turn / 取消)给 `{inputTokens, cachedReadTokens, …}`,
//!      是**这一轮 prompt 内所有步骤的累计和**(实测 3 步 used 9313/9441/9542 之和 = totalTokens 28296);
//!      单步时就是该步的精确真实值,含真实缓存(同会话第二问 cachedRead 7484)。
//! 2. **「有真实用真实,没有就模拟」**(见 [`settle_usage`]):
//!    - 单步收尾(内置工具翻译轮的取消收尾、普通 end_turn)且真实缓存 > 0:全用真实值;
//!    - 只有真实总输入(挂流中间步、多步链路收尾减去前面已报部分)或真实缓存为 0:
//!      输入用真实值,缓存按本地前缀模拟的命中比例折算;
//!    - 都没有:按请求体估算输入 + 模拟命中。
//!
//!    模拟值永不写进 `real_cache_read_tokens`(对账列只认上游自报),与 `gw-cursor` 同口径。
//! 3. **多前缀槽位(`MAX_PREFIXES_PER_KEY = 16`)**:
//!    Claude Code / Grok Build 的子代理(`spawn_subagent` / `Agent`)与主对话常共用同一会话锚点,
//!    每键保留最多 16 条前缀链,主线程与子代理各自独立命中前缀、互不覆盖。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use gw_core::ChatUsage;
use serde_json::{json, Value};

/// 默认模拟缓存条目存活时间(秒,与 `gw_core` 默认 `cache_sim_ttl_secs = 1800` 对齐,支持热调)。
const DEFAULT_TTL_SECS: u64 = 1800;
/// 状态表最多保留的 `(account_id, base_conv_id)` 会话键数。
const DEFAULT_MAX_SESSIONS: usize = 4096;
/// 单条消息切分 chunk 指纹的字节阈值(2KB ≈ 500~700 tokens,防长消息末尾变动导致整条 miss)。
const FINGERPRINT_CHUNK_BYTES: usize = 2048;
/// 单会话键最多保留的并发前缀分支数(主对话 + 子代理互不踩踏)。
pub const MAX_PREFIXES_PER_KEY: usize = 16;
/// 内联图片/PDF 块的保守估算 Token 数(对齐 Gemini 单图标准 258 tokens)。
const MEDIA_BLOCK_TOKENS: u64 = 258;

/// 文本 Token 保守估算(与 `gw-cursor::chat::usage::est_text_tokens` 同口径):
/// ASCII 按 4 字符/token 向上取整,非 ASCII(中文/符号/Emoji)按 1 字符/token 计。
pub fn est_text_tokens(text: &str) -> u64 {
    let mut ascii = 0u64;
    let mut other = 0u64;
    for c in text.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
    }
    ascii.div_ceil(4) + other
}

/// 按累计字符数与非 ASCII 字符数计算估算 Token。
pub fn est_char_tokens(chars: usize, nonascii: usize) -> u64 {
    (chars.saturating_sub(nonascii) as u64).div_ceil(4) + nonascii as u64
}

/// 单轮流式产出统计器:同时覆盖思考块(即便客户端未开启透传,上游同样计费)、正文块与工具参数 JSON。
#[derive(Debug, Default, Clone, Copy)]
pub struct TurnGenTally {
    pub thinking_chars: usize,
    pub thinking_nonascii: usize,
    pub text_chars: usize,
    pub text_nonascii: usize,
    pub tool_tokens: u64,
}

impl TurnGenTally {
    pub fn observe_thinking(&mut self, s: &str) {
        if !s.is_empty() {
            self.thinking_chars += s.chars().count();
            self.thinking_nonascii += s.chars().filter(|c| !c.is_ascii()).count();
        }
    }

    pub fn observe_text(&mut self, s: &str) {
        if !s.is_empty() {
            self.text_chars += s.chars().count();
            self.text_nonascii += s.chars().filter(|c| !c.is_ascii()).count();
        }
    }

    pub fn observe_tool_call(&mut self, tool_name: &str, arg_json: &str) {
        self.tool_tokens = self
            .tool_tokens
            .saturating_add(est_text_tokens(tool_name))
            .saturating_add(est_text_tokens(arg_json));
    }

    pub fn estimated_output_tokens(&self) -> u64 {
        (est_char_tokens(self.thinking_chars, self.thinking_nonascii)
            + est_char_tokens(self.text_chars, self.text_nonascii)
            + self.tool_tokens)
            .max(1)
    }
}

/// 单块消息指纹:位置编码内容哈希 + 覆盖的估算 Token 数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MsgFingerprint {
    pub hash: u64,
    pub tokens: u32,
}

/// 模拟器单轮读取结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimResult {
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone)]
struct PrefixEntry {
    model: String,
    prev: Vec<MsgFingerprint>,
    last_seen: Instant,
}

#[derive(Debug, Clone, Default)]
struct SessionEntry {
    prefixes: Vec<PrefixEntry>,
}

impl SessionEntry {
    fn last_seen(&self) -> Option<Instant> {
        self.prefixes.iter().map(|p| p.last_seen).max()
    }
}

/// 进程级虚拟缓存前缀状态表。
pub struct CacheSimStore {
    inner: Mutex<HashMap<String, SessionEntry>>,
    ttl_secs: AtomicU64,
    max_sessions: AtomicUsize,
}

impl CacheSimStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            ttl_secs: AtomicU64::new(DEFAULT_TTL_SECS),
            max_sessions: AtomicUsize::new(DEFAULT_MAX_SESSIONS),
        }
    }

    pub fn set_ttl_secs(&self, secs: u64) {
        self.ttl_secs.store(secs.max(1), Ordering::Relaxed);
    }

    pub fn ttl_secs(&self) -> u64 {
        self.ttl_secs.load(Ordering::Relaxed)
    }

    pub fn peek_at(
        &self,
        session_key: &str,
        model: &str,
        curr: &[MsgFingerprint],
        now: Instant,
    ) -> SimResult {
        let total_tokens: u64 = curr.iter().map(|m| m.tokens as u64).sum();
        let ttl = Duration::from_secs(self.ttl_secs.load(Ordering::Relaxed).max(1));
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let cache_read = map
            .get(session_key)
            .map(|entry| {
                entry
                    .prefixes
                    .iter()
                    .filter(|p| p.model == model && now.duration_since(p.last_seen) <= ttl)
                    .map(|p| prefix_cache_read(&p.prev, curr))
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        SimResult {
            cache_read_tokens: cache_read.min(total_tokens),
            total_tokens,
        }
    }

    pub fn commit_at(
        &self,
        session_key: &str,
        model: &str,
        curr: Vec<MsgFingerprint>,
        now: Instant,
    ) {
        if curr.is_empty() {
            return;
        }
        let ttl = Duration::from_secs(self.ttl_secs.load(Ordering::Relaxed).max(1));
        let cap = self.max_sessions.load(Ordering::Relaxed).max(1);
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(session_key.to_string()).or_default();
        entry
            .prefixes
            .retain(|p| now.duration_since(p.last_seen) <= ttl);
        let extended = entry
            .prefixes
            .iter()
            .enumerate()
            .filter(|(_, p)| p.model == model && is_prefix_of(&p.prev, &curr))
            .max_by_key(|(_, p)| p.prev.len())
            .map(|(i, _)| i);
        let fresh = PrefixEntry {
            model: model.to_string(),
            prev: curr,
            last_seen: now,
        };
        match extended {
            Some(i) => entry.prefixes[i] = fresh,
            None => {
                entry.prefixes.push(fresh);
                if entry.prefixes.len() > MAX_PREFIXES_PER_KEY {
                    if let Some(oldest) = entry
                        .prefixes
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, p)| p.last_seen)
                        .map(|(i, _)| i)
                    {
                        entry.prefixes.swap_remove(oldest);
                    }
                }
            }
        }
        if map.len() > cap {
            evict(&mut map, now, ttl, cap);
        }
    }
}

impl Default for CacheSimStore {
    fn default() -> Self {
        Self::new()
    }
}

pub fn global() -> &'static CacheSimStore {
    static STORE: OnceLock<CacheSimStore> = OnceLock::new();
    STORE.get_or_init(CacheSimStore::new)
}

/// 生成按账号 + 稳定会话锚点双隔离的模拟键(跨号切换自动归零冷启动)。
pub fn sim_session_key(account_id: &str, base_conv_id: &str) -> String {
    format!("{account_id}\x1f{base_conv_id}")
}

pub fn peek(session_key: &str, model: &str, curr: &[MsgFingerprint]) -> SimResult {
    global().peek_at(session_key, model, curr, Instant::now())
}

pub fn commit(session_key: &str, model: &str, curr: Vec<MsgFingerprint>) {
    global().commit_at(session_key, model, curr, Instant::now());
}

fn prefix_cache_read(prev: &[MsgFingerprint], curr: &[MsgFingerprint]) -> u64 {
    let mut hit = 0u64;
    for (a, b) in prev.iter().zip(curr.iter()) {
        if a.hash == b.hash {
            hit += b.tokens as u64;
        } else {
            break;
        }
    }
    hit
}

fn is_prefix_of(prev: &[MsgFingerprint], curr: &[MsgFingerprint]) -> bool {
    prev.len() <= curr.len() && prev.iter().zip(curr).all(|(a, b)| a.hash == b.hash)
}

fn evict(map: &mut HashMap<String, SessionEntry>, now: Instant, ttl: Duration, cap: usize) {
    map.retain(|_, e| {
        e.prefixes
            .retain(|p| now.duration_since(p.last_seen) <= ttl);
        !e.prefixes.is_empty()
    });
    while map.len() > cap {
        if let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, e)| e.last_seen())
            .map(|(k, _)| k.clone())
        {
            map.remove(&oldest_key);
        } else {
            break;
        }
    }
}

fn fnv1a(s: &str) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(PRIME);
    }
    h
}

fn chunk_hash(text: &str, msg_idx: u32, chunk_idx: u32) -> u64 {
    let mut h = fnv1a(text);
    h ^= (msg_idx as u64).rotate_left(32) ^ chunk_idx as u64;
    h = h.wrapping_mul(0x0000_0100_0000_01b3);
    h
}

fn push_chunk_fingerprints(
    canon: &str,
    extra_media_tokens: u64,
    msg_idx: u32,
    out: &mut Vec<MsgFingerprint>,
) {
    let total_tokens = est_text_tokens(canon)
        .saturating_add(extra_media_tokens)
        .min(u32::MAX as u64);
    if canon.len() <= FINGERPRINT_CHUNK_BYTES {
        out.push(MsgFingerprint {
            hash: chunk_hash(canon, msg_idx, 0),
            tokens: total_tokens as u32,
        });
        return;
    }
    let bytes = canon.as_bytes();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        let mut end = (start + FINGERPRINT_CHUNK_BYTES).min(bytes.len());
        while end < bytes.len() && !canon.is_char_boundary(end) {
            end -= 1;
        }
        ranges.push((start, end));
        start = end;
    }
    let total_bytes = bytes.len() as u64;
    let mut assigned = 0u64;
    for (ci, (s, e)) in ranges.iter().enumerate() {
        let tok = if ci == ranges.len() - 1 {
            total_tokens.saturating_sub(assigned)
        } else {
            let t = total_tokens * (*e - *s) as u64 / total_bytes;
            assigned += t;
            t
        };
        out.push(MsgFingerprint {
            hash: chunk_hash(&canon[*s..*e], msg_idx, ci as u32),
            tokens: tok.min(u32::MAX as u64) as u32,
        });
    }
}

fn strip_billing_header_lines(s: &str) -> String {
    if !s.contains("x-anthropic-billing-header") {
        return s.to_string();
    }
    s.lines()
        .filter(|line| !line.trim_start().starts_with("x-anthropic-billing-header:"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn extract_system_canon(body: &Value) -> String {
    let mut buf = String::from("S\x1f");
    match body.get("system") {
        Some(Value::String(s)) => buf.push_str(&strip_billing_header_lines(s)),
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    let clean = strip_billing_header_lines(t);
                    if !clean.trim().is_empty() {
                        buf.push_str(&clean);
                        buf.push('\n');
                    }
                }
            }
        }
        _ => {}
    }
    buf
}

fn extract_tools_canon(body: &Value) -> String {
    let mut buf = String::from("T");
    if let Some(arr) = body.get("tools").and_then(Value::as_array) {
        for t in arr {
            buf.push('\x1f');
            if let Some(name) = t.get("name").and_then(Value::as_str) {
                buf.push_str(name);
            }
            buf.push('\x1e');
            if let Some(desc) = t.get("description").and_then(Value::as_str) {
                buf.push_str(desc);
            }
            buf.push('\x1e');
            if let Some(schema) = t.get("input_schema") {
                if let Ok(s) = serde_json::to_string(schema) {
                    buf.push_str(&s);
                }
            }
        }
    }
    buf
}

fn append_content_canon(content: Option<&Value>, buf: &mut String, media_tokens: &mut u64) {
    match content {
        Some(Value::String(s)) => buf.push_str(&strip_billing_header_lines(s)),
        Some(Value::Array(blocks)) => {
            for b in blocks {
                let kind = b.get("type").and_then(Value::as_str).unwrap_or("");
                buf.push('\x1e');
                buf.push_str(kind);
                buf.push(':');
                match kind {
                    "text" => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            buf.push_str(&strip_billing_header_lines(t));
                        }
                    }
                    "thinking" => {
                        if let Some(t) = b.get("thinking").and_then(Value::as_str) {
                            buf.push_str(t);
                        }
                    }
                    "tool_use" => {
                        if let Some(name) = b.get("name").and_then(Value::as_str) {
                            buf.push_str(name);
                        }
                        buf.push(':');
                        if let Some(inp) = b.get("input") {
                            if let Ok(s) = serde_json::to_string(inp) {
                                buf.push_str(&s);
                            }
                        }
                    }
                    "tool_result" => {
                        if let Some(id) = b.get("tool_use_id").and_then(Value::as_str) {
                            buf.push_str(id);
                        }
                        buf.push(':');
                        append_content_canon(b.get("content"), buf, media_tokens);
                    }
                    "image" | "document" => {
                        *media_tokens = media_tokens.saturating_add(MEDIA_BLOCK_TOKENS);
                        if let Some(src) = b.get("source") {
                            if let Some(mt) = src.get("media_type").and_then(Value::as_str) {
                                buf.push_str(mt);
                            }
                            if let Some(d) = src.get("data").and_then(Value::as_str) {
                                // 仅取前 64 + 后 64 字节入哈希,避免数 MB base64 被按文本计入 token!
                                // 文本型 document 的 data 是原文(可能含中文):按字符边界截,
                                // 2026-11-29 线上按字节切到「原」字中间 panic(10 分钟 44 次)。
                                let (head, tail) = head_tail(d, 64);
                                buf.push_str(head);
                                buf.push_str(&d.len().to_string());
                                buf.push_str(tail);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// 从归一化后的 Anthropic 请求体抽取稳定语义指纹序列(`system` -> `tools` -> `messages[]`)。
/// 必须在 `prepare_prompt` 折叠改写前调用,确保多轮历史前缀跨轮逐字节稳定。
pub fn fingerprints_from_request_body(body: &Value) -> Vec<MsgFingerprint> {
    let msgs = body
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut fps = Vec::with_capacity(msgs.len() + 2);

    let sys = extract_system_canon(body);
    push_chunk_fingerprints(&sys, 0, 0, &mut fps);

    let tools = extract_tools_canon(body);
    push_chunk_fingerprints(&tools, 0, 1, &mut fps);

    for (i, m) in msgs.iter().enumerate() {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let mut canon = format!("{role}\x1f");
        let mut media_tokens = 0u64;
        append_content_canon(m.get("content"), &mut canon, &mut media_tokens);
        push_chunk_fingerprints(&canon, media_tokens, (i + 2) as u32, &mut fps);
    }

    fps
}

/// 本步能拿到的上游用量(2026-11-15 本机实测 agy 口径)。
///
/// - `session/prompt` 收尾(end_turn / 取消)给 `{inputTokens, cachedReadTokens, cachedWriteTokens,
///   outputTokens, thoughtTokens}`,是**这一轮 prompt 内所有模型步骤的累计和**;
/// - 每个模型步骤结束时 `session/update` 推 `usage_update.used` = 该步上下文总量(输入+输出),
///   不拆缓存(实测 3 步 9313/9441/9542,累加正好等于收尾 totalTokens 28296)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepUpstream {
    /// 单步、上游真实全量(含缓存拆分)。`input_total` = 未命中 + 缓存读 + 缓存写。
    Full {
        input_total: u64,
        cached_read: u64,
        cached_write: u64,
        output: u64,
    },
    /// 只有真实总输入(挂流中间步 / 多步链路收尾扣减后),缓存拆不出来。
    TotalOnly { input_total: u64 },
    /// 上游什么都没给,按请求体估算。
    None,
}

impl StepUpstream {
    /// 诊断日志用的类别名(区分「上游真实未命中」与「上游没拆出缓存」,两者入库时真实缓存都是 0)。
    pub fn kind(&self) -> &'static str {
        match self {
            StepUpstream::Full { .. } => "full",
            StepUpstream::TotalOnly { .. } => "total_only",
            StepUpstream::None => "none",
        }
    }
}

/// 「有真实用真实,没有就模拟」的统一结算(入库口径:`input_tokens` = 含缓存的总输入)。
///
/// - 真实缓存读 > 0:输入、缓存全用上游真实值,`real_cache_read_tokens` 同步填真实值;
/// - 有真实总输入但缓存为 0 / 拆不出:按模拟命中比例(`sim.cache_read / sim.total`)折算到真实总输入上
///   (agy 自带系统提示与工具声明约 8.8k token 不在请求体里,真实总输入比估算大,所以按比例而非绝对值);
/// - 都没有:输入用请求体估算,缓存用模拟命中。
///
/// 模拟值永不写进 `real_cache_read_tokens`(对账列只认上游自报)。缓存读至少给未命中留 1 个 token。
pub fn settle_usage(up: StepUpstream, sim: SimResult, est_output: u64) -> ChatUsage {
    let scaled_sim = |total: u64| -> u64 {
        if sim.cache_read_tokens == 0 || sim.total_tokens == 0 || total <= 1 {
            return 0;
        }
        let v = (total as u128 * sim.cache_read_tokens as u128 / sim.total_tokens as u128) as u64;
        v.min(total - 1)
    };
    match up {
        StepUpstream::Full {
            input_total,
            cached_read,
            cached_write,
            output,
        } if input_total > 0 => {
            let output_tokens = output.max(1);
            if cached_read > 0 {
                let cr = cached_read.min(input_total);
                ChatUsage {
                    input_tokens: input_total,
                    output_tokens,
                    cache_read_tokens: cr,
                    cache_creation_tokens: cached_write.min(input_total - cr),
                    real_cache_read_tokens: cr,
                    metering_credit: 0.0,
                }
            } else {
                let cr = scaled_sim(input_total);
                ChatUsage {
                    input_tokens: input_total,
                    output_tokens,
                    cache_read_tokens: cr,
                    cache_creation_tokens: cached_write.min(input_total - cr),
                    real_cache_read_tokens: 0,
                    metering_credit: 0.0,
                }
            }
        }
        StepUpstream::TotalOnly { input_total } if input_total > 0 => ChatUsage {
            input_tokens: input_total,
            output_tokens: est_output.max(1),
            cache_read_tokens: scaled_sim(input_total),
            cache_creation_tokens: 0,
            real_cache_read_tokens: 0,
            metering_credit: 0.0,
        },
        _ => {
            let total_in = sim.total_tokens.max(1);
            ChatUsage {
                input_tokens: total_in,
                output_tokens: est_output.max(1),
                cache_read_tokens: if total_in > 1 {
                    sim.cache_read_tokens.min(total_in - 1)
                } else {
                    0
                },
                cache_creation_tokens: 0,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
            }
        }
    }
}

/// 直连路径(agy-wire 直接读谷歌 `usageMetadata`)的结算:**上游给全了就照实记**。
///
/// 与 [`settle_usage`] 的唯一区别在 `Full` 且缓存读为 0:那里按模拟命中比例补缓存(ACP 时代
/// 官方 agy 进程常拆不出缓存,0 不可信);直连路径的 0 是谷歌明确报的「这次没命中」(典型是
/// 换号后重建),照实记 0。2026-12-11 线上 1 小时:谷歌报 0 的 1221 轮里 711 轮被模拟补成命中
/// 共 9900 万 token,计费缓存 84% 而实际 64%。`TotalOnly` / `None`(缺数字)仍回退模拟。
pub fn settle_usage_exact(up: StepUpstream, sim: SimResult, est_output: u64) -> ChatUsage {
    match up {
        StepUpstream::Full {
            input_total,
            cached_read,
            cached_write,
            output,
        } if input_total > 0 => {
            let cr = cached_read.min(input_total);
            ChatUsage {
                input_tokens: input_total,
                output_tokens: output.max(1),
                cache_read_tokens: cr,
                cache_creation_tokens: cached_write.min(input_total - cr),
                real_cache_read_tokens: cr,
                metering_credit: 0.0,
            }
        }
        other => settle_usage(other, sim, est_output),
    }
}

/// 将入库口径 [`ChatUsage`](`input_tokens` 为总上下文)转换为 Anthropic SSE `message_delta.usage`
/// 线上规范口径(`input_tokens` 为未命中缓存的新增部分,避免下游 `new-api` 重复计收缓存部分)。
pub fn chat_usage_to_sse_delta(u: &ChatUsage) -> Value {
    let cache_read = u.cache_read_tokens.min(u.input_tokens);
    let cache_creation = u
        .cache_creation_tokens
        .min(u.input_tokens.saturating_sub(cache_read));
    let uncached_input = u
        .input_tokens
        .saturating_sub(cache_read)
        .saturating_sub(cache_creation);
    json!({
        "input_tokens": uncached_input,
        "output_tokens": u.output_tokens,
        "cache_read_input_tokens": cache_read,
        "cache_creation_input_tokens": cache_creation,
    })
}

/// 前 `n` 字节与后 `n` 字节(都向字符边界收缩,不会切在多字节字符中间)。
fn head_tail(s: &str, n: usize) -> (&str, &str) {
    let mut h = s.len().min(n);
    while !s.is_char_boundary(h) {
        h -= 1;
    }
    let mut t = s.len().saturating_sub(n);
    while !s.is_char_boundary(t) {
        t += 1;
    }
    (&s[..h], &s[t..])
}

#[cfg(test)]
mod tests {
    #[test]
    fn head_tail_不切多字节字符() {
        let s = format!("{}原文{}", "R".repeat(63), "尾".repeat(30));
        let (h, t) = head_tail(&s, 64);
        assert_eq!(h, "R".repeat(63));
        assert!(t.len() <= 64 && t.chars().all(|c| c == '尾'));
        assert_eq!(head_tail("abc", 64), ("abc", "abc"));
        assert_eq!(head_tail("", 64), ("", ""));
    }

    use super::*;

    #[test]
    fn 冷启动零命中_续轮同号命中前缀且跨号归零() {
        let store = CacheSimStore::new();
        let now = Instant::now();

        let req1 = json!({
            "system": "You are a helpful coding agent with a detailed system prompt.",
            "tools": [{"name": "read_file", "description": "Read file", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": "Inspect the project structure and fix bug #1."}
            ]
        });
        let fps1 = fingerprints_from_request_body(&req1);
        let key_a = sim_session_key("agy-acct-a", "conv-1");
        let s1 = store.peek_at(&key_a, "gemini-4-carbon", &fps1, now);
        assert_eq!(s1.cache_read_tokens, 0, "首轮冷启动缓存命中必须为 0");
        assert!(s1.total_tokens > 10);
        store.commit_at(&key_a, "gemini-4-carbon", fps1, now);

        // 第二轮追加 assistant tool_use + user tool_result
        let req2 = json!({
            "system": "You are a helpful coding agent with a detailed system prompt.",
            "tools": [{"name": "read_file", "description": "Read file", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": "Inspect the project structure and fix bug #1."},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "read_file", "input": {"path": "a.rs"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "fn main() {}"}]}
            ]
        });
        let fps2 = fingerprints_from_request_body(&req2);
        let s2 = store.peek_at(&key_a, "gemini-4-carbon", &fps2, now + Duration::from_secs(5));
        assert_eq!(
            s2.cache_read_tokens, s1.total_tokens,
            "同号同会话第二轮必须命中第一轮完整前缀"
        );
        assert!(s2.total_tokens > s2.cache_read_tokens);

        // 切换到账号 B:必须按冷启动 0 命中
        let key_b = sim_session_key("agy-acct-b", "conv-1");
        let sb = store.peek_at(&key_b, "gemini-4-carbon", &fps2, now + Duration::from_secs(5));
        assert_eq!(sb.cache_read_tokens, 0);

        // 无上游用量兜底结算:input_tokens > 0 且保留未缓存增量
        let u_tool = settle_usage(StepUpstream::None, s2, 42);
        assert_eq!(u_tool.input_tokens, s2.total_tokens);
        assert_eq!(u_tool.cache_read_tokens, s1.total_tokens);
        assert_eq!(u_tool.real_cache_read_tokens, 0);
        assert_eq!(u_tool.output_tokens, 42);
        let sse = chat_usage_to_sse_delta(&u_tool);
        assert_eq!(
            sse["input_tokens"].as_u64().unwrap()
                + sse["cache_read_input_tokens"].as_u64().unwrap(),
            u_tool.input_tokens
        );
    }

    #[test]
    fn 真实缓存优先_上游未报缓存或只有总量时按比例回退模拟() {
        let sim = SimResult { cache_read_tokens: 30_000, total_tokens: 40_000 };
        // 1. 上游真实 cachedRead > 0 -> 原样真实
        let u_real = settle_usage(
            StepUpstream::Full { input_total: 40_000, cached_read: 30_000, cached_write: 0, output: 500 },
            sim,
            120,
        );
        assert_eq!((u_real.input_tokens, u_real.cache_read_tokens, u_real.real_cache_read_tokens), (40_000, 30_000, 30_000));
        assert_eq!(u_real.output_tokens, 500);
        // 2. 上游报 0 缓存 -> 按模拟比例 75% 折算到真实总输入,对账列为 0
        let u_virt = settle_usage(
            StepUpstream::Full { input_total: 48_000, cached_read: 0, cached_write: 0, output: 500 },
            sim,
            120,
        );
        assert_eq!((u_virt.cache_read_tokens, u_virt.real_cache_read_tokens), (36_000, 0));
        // 3. 只有真实总量(挂流中间步)
        let u_tot = settle_usage(StepUpstream::TotalOnly { input_total: 10_000 }, sim, 80);
        assert_eq!((u_tot.input_tokens, u_tot.cache_read_tokens, u_tot.output_tokens), (10_000, 7_500, 80));
        // 4. 模拟全命中时也给未命中留 1
        let full = SimResult { cache_read_tokens: 100, total_tokens: 100 };
        let u_cap = settle_usage(StepUpstream::TotalOnly { input_total: 50 }, full, 1);
        assert_eq!(u_cap.cache_read_tokens, 49);
    }
    #[test]
    fn 直连路径_上游给全时缓存照实记_0就是0_缺数字才回退模拟() {
        let sim = SimResult { cache_read_tokens: 30_000, total_tokens: 40_000 };
        // 谷歌报命中:与旧口径一致
        let hit = settle_usage_exact(
            StepUpstream::Full { input_total: 40_000, cached_read: 30_000, cached_write: 0, output: 500 },
            sim,
            120,
        );
        assert_eq!((hit.input_tokens, hit.cache_read_tokens, hit.real_cache_read_tokens, hit.output_tokens), (40_000, 30_000, 30_000, 500));
        // 谷歌明确报 0:不再按模拟补(旧口径这里会给 36_000)
        let miss = settle_usage_exact(
            StepUpstream::Full { input_total: 48_000, cached_read: 0, cached_write: 0, output: 500 },
            sim,
            120,
        );
        assert_eq!((miss.input_tokens, miss.cache_read_tokens, miss.real_cache_read_tokens), (48_000, 0, 0));
        // 缓存读超过总输入时钳到总输入
        let over = settle_usage_exact(
            StepUpstream::Full { input_total: 100, cached_read: 500, cached_write: 0, output: 0 },
            sim,
            1,
        );
        assert_eq!((over.cache_read_tokens, over.output_tokens), (100, 1));
        // 只有总量 / 什么都没有:与旧口径逐字段相同
        for up in [StepUpstream::TotalOnly { input_total: 10_000 }, StepUpstream::None] {
            let a = settle_usage_exact(up, sim, 80);
            let b = settle_usage(up, sim, 80);
            assert_eq!((a.input_tokens, a.cache_read_tokens, a.output_tokens, a.real_cache_read_tokens), (b.input_tokens, b.cache_read_tokens, b.output_tokens, b.real_cache_read_tokens));
        }
    }
    #[test]
    fn 上游用量类别名_诊断日志区分真实未命中与拆不出() {
        let full = StepUpstream::Full { input_total: 1, cached_read: 0, cached_write: 0, output: 1 };
        assert_eq!(full.kind(), "full");
        assert_eq!(StepUpstream::TotalOnly { input_total: 1 }.kind(), "total_only");
        assert_eq!(StepUpstream::None.kind(), "none");
    }
}
