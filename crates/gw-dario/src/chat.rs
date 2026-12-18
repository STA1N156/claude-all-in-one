use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use gw_core::provider::{
    AccountQuota, CallCtx, ChatStream, ChatUsage, QuotaWindow, SseEvent, StreamItem,
};
use crate::DarioConfig;

// ── 5h/7d 配额快照(从 Anthropic 经 sidecar 透传的响应头捕获)─────────────────────

/// 每账号最近一次的 Anthropic 限额利用率快照。`util5h`/`util7d` 是**分数**(0–1,原始头值),
/// 转 `AccountQuota` 时 ×100 变百分比;**`None` = 本窗口未知**(该响应没带这个头),与"0%"区分
/// (避免 5h-only 响应把未知的 7d 显示成 0%)。聊天响应头用于补充 OAuth 用量接口的缓存。
#[derive(Debug, Clone, Default)]
pub(crate) struct DarioRateLimit {
    /// 5 小时滚动窗口利用率(分数 0–1);`None` = 本窗口未知。
    pub util5h: Option<f64>,
    /// 7 天滚动窗口利用率(分数 0–1);`None` = 本窗口未知。
    pub util7d: Option<f64>,
    pub reset5h: Option<i64>,
    pub reset7d: Option<i64>,
    pub observed5h: i64,
    pub observed7d: i64,
    /// 限额状态串(`anthropic-ratelimit-unified-status`,如 allowed/rejected),作标签展示。
    pub status: String,
}

/// 每账号快照表:account_id → 最近一次利用率。chat 写(merge)、account_quota 读。
/// ⚠️ 进程生命周期缓存,按 account_id 键;账号删除/改名后旧键不主动清理(对抗审查 #4:
/// 受 admin 改动量而非请求量约束,数量级=账号数,接受不剪枝)。
pub(crate) type RateLimitStore = Arc<Mutex<HashMap<String, DarioRateLimit>>>;

impl DarioRateLimit {
    /// 用一份新解析的快照**就地合并**:只覆盖本次响应真带到的字段,缺失字段保留旧值
    /// (5h-only 响应不会把已知的 7d 抹掉,对抗审查 #2)。
    pub(crate) fn merge_present(&mut self, fresh: &DarioRateLimit) {
        if fresh.util5h.is_some() {
            self.util5h = fresh.util5h;
            self.observed5h = fresh.observed5h;
            self.reset5h = fresh.reset5h.or(self.reset5h.filter(|t| *t > fresh.observed5h));
        }
        if fresh.util7d.is_some() {
            self.util7d = fresh.util7d;
            self.observed7d = fresh.observed7d;
            self.reset7d = fresh.reset7d.or(self.reset7d.filter(|t| *t > fresh.observed7d));
        }
        if !fresh.status.is_empty() {
            self.status = fresh.status.clone();
        }
    }

    /// 转成 admin 面板用的 `AccountQuota`:**只发已知窗口**(未知窗口不渲染,不伪造 0%)。
    /// 两窗口都未知 → `None`(面板显示「—」)。
    pub(crate) fn to_quota(&self) -> Option<AccountQuota> {
        let mut windows = Vec::new();
        if let Some(u) = self.util5h {
            windows.push(QuotaWindow { label: "5h".into(), percent_used: u * 100.0, reset_at: self.reset5h, observed_at: Some(self.observed5h), ..Default::default() });
        }
        if let Some(u) = self.util7d {
            windows.push(QuotaWindow { label: "7d".into(), percent_used: u * 100.0, reset_at: self.reset7d, observed_at: Some(self.observed7d), ..Default::default() });
        }
        if windows.is_empty() {
            return None;
        }
        let label = if self.status.is_empty() { None } else { Some(self.status.clone()) };
        Some(AccountQuota::from_windows(windows, label))
    }
}

/// 从 sidecar 透传回来的响应头解析 5h/7d 利用率。无 5h **且** 无 7d 头(如非 messages 响应或
/// 上游未带限额头)→ `None`,调用方**保留旧快照**(不拿空响应抹掉已知用量)。
pub(crate) fn parse_dario_ratelimit(headers: &reqwest::header::HeaderMap) -> Option<DarioRateLimit> {
    let get_f = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<f64>().ok())
    };
    let util5h = get_f("anthropic-ratelimit-unified-5h-utilization");
    let util7d = get_f("anthropic-ratelimit-unified-7d-utilization");
    if util5h.is_none() && util7d.is_none() {
        return None;
    }
    let get_reset = |key: &str| headers
        .get(key)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok());
    // unified-reset 不说明属于哪个窗口，不能同时当成 5h 和 7d 的重置时间。
    let reset5h = get_reset("anthropic-ratelimit-unified-5h-reset");
    let reset7d = get_reset("anthropic-ratelimit-unified-7d-reset");
    let status = headers
        .get("anthropic-ratelimit-unified-status")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_secs() as i64;
    Some(DarioRateLimit { util5h, util7d, reset5h, reset7d,
        observed5h: if util5h.is_some() { now } else { 0 },
        observed7d: if util7d.is_some() { now } else { 0 }, status })
}

// ── Task 3.1: Usage accumulator ──────────────────────────────────────────────

/// SSE usage accumulator.  Observes `message_start` + `message_delta` events
/// and exposes the final `ChatUsage` for billing.
/// Implements `Default` + `std::mem::take` so mid-stream errors can still
/// emit a partial usage snapshot without cloning.
#[derive(Default)]
pub(crate) struct UsageAcc {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_creation: u64,
}

impl UsageAcc {
    /// Absorb a parsed SSE event.  Idempotent across non-usage events.
    pub(crate) fn observe(&mut self, event: &str, data: &serde_json::Value) {
        let u = match event {
            "message_start" => data.get("message").and_then(|m| m.get("usage")),
            "message_delta" => data.get("usage"),
            _ => None,
        };
        let Some(u) = u else { return };
        if let Some(v) = u.get("input_tokens").and_then(|v| v.as_u64()) {
            self.input = v;
        }
        if let Some(v) = u.get("output_tokens").and_then(|v| v.as_u64()) {
            self.output = v;
        }
        if let Some(v) = u.get("cache_read_input_tokens").and_then(|v| v.as_u64()) {
            self.cache_read = v;
        }
        if let Some(v) = u.get("cache_creation_input_tokens").and_then(|v| v.as_u64()) {
            self.cache_creation = v;
        }
    }

    /// Consume the accumulator and produce a `ChatUsage`.
    /// `real_cache_read_tokens` and `metering_credit` are 0 for non-Kiro providers.
    pub(crate) fn into_usage(self) -> ChatUsage {
        ChatUsage {
            input_tokens: self.input,
            output_tokens: self.output,
            cache_read_tokens: self.cache_read,
            cache_creation_tokens: self.cache_creation,
            real_cache_read_tokens: 0,
            metering_credit: 0.0,
        }
    }
}

// ── Task 3.1: SSE frame splitter ─────────────────────────────────────────────

/// Split `buf` (bytes) into complete SSE frames separated by `\n\n` and return
/// `(frames, leftover_bytes)`.  Each frame is `(event_name, data_string)`.
///
/// Operating on bytes (not lossy-decoded strings) is **critical** for
/// multi-byte UTF-8 characters (CJK / emoji) that span chunk boundaries.
/// `String::from_utf8_lossy` would silently replace the straddle bytes with
/// U+FFFD replacement characters, corrupting the content forwarded to clients.
/// Here we accumulate raw bytes; only after finding a complete `\n\n`-terminated
/// frame do we decode to `&str` via `std::str::from_utf8`.  A valid, complete
/// SSE frame must be well-formed UTF-8.
///
/// Partial frames at the tail are returned as `Vec<u8>` and must be
/// prepended to the next chunk.
pub(crate) fn drain_sse_frames_bytes(buf: &[u8]) -> (Vec<(String, String)>, Vec<u8>) {
    let mut frames = Vec::new();
    let mut start = 0usize;

    while start < buf.len() {
        // Find the `\n\n` (0x0A 0x0A) separator that terminates an SSE message.
        let search = &buf[start..];
        let rel = search
            .windows(2)
            .position(|w| w[0] == b'\n' && w[1] == b'\n');

        let Some(rel_pos) = rel else {
            break; // No complete frame yet; leave remaining bytes as leftover.
        };

        let frame_end = start + rel_pos;
        let frame_bytes = &buf[start..frame_end];

        match std::str::from_utf8(frame_bytes) {
            Ok(frame_str) => {
                let (mut event, mut data) = (String::new(), String::new());
                for line in frame_str.lines() {
                    if let Some(v) = line.strip_prefix("event:") {
                        event = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("data:") {
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(v.trim());
                    }
                }
                if !event.is_empty() || !data.is_empty() {
                    frames.push((event, data));
                }
            }
            Err(e) => {
                tracing::warn!(
                    valid_up_to = e.valid_up_to(),
                    "dario SSE frame contains invalid UTF-8, skipping frame"
                );
            }
        }

        start = frame_end + 2; // skip the "\n\n"
    }

    let leftover = buf[start..].to_vec();
    (frames, leftover)
}

/// Legacy string-based frame splitter (kept for unit-test backward compat;
/// streaming code uses `drain_sse_frames_bytes` instead).
#[allow(dead_code)]
pub(crate) fn drain_sse_frames(buf: &str) -> (Vec<(String, String)>, String) {
    let mut frames = Vec::new();
    let mut rest = buf;
    while let Some(idx) = rest.find("\n\n") {
        let (frame, after) = rest.split_at(idx);
        let (mut event, mut data) = (String::new(), String::new());
        for line in frame.lines() {
            if let Some(v) = line.strip_prefix("event:") {
                event = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(v.trim());
            }
        }
        if !event.is_empty() || !data.is_empty() {
            frames.push((event, data));
        }
        rest = &after[2..]; // skip the "\n\n"
    }
    (frames, rest.to_string())
}

// ── 转发 body 归一 ───────────────────────────────────────────────────────────

/// 转发给 dario sidecar 前对客户端 body 的归一:
/// ① 强制 `stream=true`(dario 恒以 SSE 返回,与下游是否要流无关);
/// ② 强制 `service_tier="standard_only"` —— **屏蔽 Claude Code `/fast` 优先级档**。
///    `/fast` = 客户端发 `service_tier:"auto"`(opt-in priority,更快但**额外计费**,
///    Max 订阅也照扣)。dario 是唯一 verbatim 透传 body 的路径,不拦就会原样上真 Anthropic
///    在用户 Max 号上多花钱。`"standard_only"` 是官方两个合法请求值之一(另一个就是 "auto"),
///    强制设它=只能走普通档,不会 400。
///    ⚠️ 这是**速度/计费档**,与 `output_config.effort`(思考强度)、`thinking` 完全无关,
///    本函数绝不触碰它们——thinking 强度由客户端原样保留。
///
/// 直接从借用的 body 写出字节(两个顶层字段走覆盖视图),不复制请求树;键序与 `Map` 相同。
pub(crate) fn forwarded_body_bytes(body: &serde_json::Value) -> Vec<u8> {
    let serde_json::Value::Object(m) = body else {
        return serde_json::to_vec(body).expect("序列化请求体");
    };
    let stream = serde_json::Value::Bool(true);
    let standard = serde_json::Value::String("standard_only".into());
    let mut view: std::collections::BTreeMap<&str, &serde_json::Value> =
        m.iter().map(|(k, v)| (k.as_str(), v)).collect();
    view.insert("stream", &stream);
    view.insert("service_tier", &standard);
    serde_json::to_vec(&view).expect("序列化请求体")
}

/// 已备好、发往 dario 的一条请求。
pub(crate) struct Outbound<'a> {
    pub body: Vec<u8>,
    pub reverse: Option<crate::cc::ReverseMapper>,
    /// 走了透传或翻译时的客户端类型(回包日志用)。
    pub client: Option<crate::cc::CcClientKind>,
    /// 仅原生 CC 透传时带上的客户端控制 beta。
    pub anthropic_beta: Option<&'a str>,
}

// ── 会话亲和键 ───────────────────────────────────────────────────────────────

/// 会话亲和键入口(worker 据此把同会话钉到组内同账号,对齐 Anthropic prompt cache 的会话粒度)。
///
/// 优先级:
/// ① `metadata.user_id` 里的 **session_id(UUID)** —— Claude Code 原生会话 ID,跨轮恒定、
///    与消息内容无关,且在**请求 body 内**(不受 caio router 第一跳丢客户端 header 影响)。
///    worker 的显式会话头优先于这里的派生；账号不可用时仍可正常换号。
/// ② 回退:完整首条用户内容哈希([`affinity_from_body`])，包含所有文本、图片和工具块。
///    同客户的两个会话若完整首消息相同，仍需显式会话标识区分。
///
/// 两路都拿不到 → `None`(调用方退化为无亲和的 LRU 选号)。
pub(crate) fn affinity_key_from_body(body: &serde_json::Value) -> Option<String> {
    if let Some(sid) = body
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(|u| u.as_str())
        .and_then(extract_session_id)
    {
        return Some(format!("dario-sid-{sid}"));
    }
    affinity_from_body(body)
}

/// 从 Claude Code 的 `metadata.user_id` 提取会话 UUID。
///
/// CC 的 user_id 可能是 JSON(`{"session_id":"<uuid>", ...}`)或形如
/// `...session_<uuid>...` 的字符串。两种都覆盖;非合法 UUID 返回 `None`。
/// (自包含实现,不依赖 gw-kiro;与其 `converter::session::extract_session_id` 同口径。)
fn extract_session_id(user_id: &str) -> Option<String> {
    // 先试 JSON 解析
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(user_id) {
        if let Some(sid) = json.get("session_id").and_then(|v| v.as_str()) {
            if is_valid_uuid(sid) {
                return Some(sid.to_string());
            }
        }
    }
    // 回退:查找 "session_" 之后的 36 字符 UUID
    if let Some(pos) = user_id.find("session_") {
        let rest = &user_id[pos + "session_".len()..];
        if let Some(candidate) = rest.get(..36) {
            if is_valid_uuid(candidate) {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

/// 粗校验 UUID:36 字符且含 4 个连字符(与 gw-kiro 一致,够区分会话键即可)。
fn is_valid_uuid(s: &str) -> bool {
    s.len() == 36 && s.chars().filter(|c| *c == '-').count() == 4
}

/// 完整首条 user content 的稳定哈希；不含后续轮次，续轮不漂移。
pub(crate) fn affinity_from_body(body: &serde_json::Value) -> Option<String> {
    let msgs = body.get("messages")?.as_array()?;
    let content = msgs
        .iter()
        .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
        .and_then(|m| m.get("content"))?;
    match content {
        serde_json::Value::String(s) if !s.trim().is_empty() => {},
        serde_json::Value::Array(blocks) if !blocks.is_empty() => {},
        _ => return None,
    }
    let semantic = serde_json::to_string(&SessionContent(content)).unwrap();
    Some(format!("dario-content-{}", gw_core::routing::short_hash(&["dario-first-user-v1", &semantic])))
}

/// 缓存断点可逐轮移动；仅忽略内容块的传输标记，不改工具 input/source 等语义字段。
struct SessionContent<'a>(&'a serde_json::Value);

impl serde::Serialize for SessionContent<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self.0 {
            serde_json::Value::Array(blocks) => {
                let mut seq = serializer.serialize_seq(Some(blocks.len()))?;
                for block in blocks { seq.serialize_element(&SessionContent(block))?; }
                seq.end()
            }
            serde_json::Value::Object(block) => {
                let mut map = serializer.serialize_map(None)?;
                for (key, value) in block {
                    if key == "cache_control" { continue; }
                    if key == "content" {
                        map.serialize_entry(key, &SessionContent(value))?;
                    } else {
                        map.serialize_entry(key, value)?;
                    }
                }
                map.end()
            }
            value => serde::Serialize::serialize(value, serializer),
        }
    }
}

// ── Task 3.2: chat status classifier ─────────────────────────────────────────

/// Map an HTTP error status code (+ response body text) to an `UpstreamErrorKind`.
///
/// Key change vs the original inline `match`: a bare **403** is now `BadRequest`
/// rather than `TokenInvalid`.  A 403 that does *not* mention "suspend" typically
/// means model-not-available, wrong region, or permission denied — errors that are
/// the same on every account, so permanently banning the token is wrong.
/// Only a `suspend`-bearing 403 indicates an account-level block.
///
/// 令牌由该号的 dario 进程托管后,几类响应来自 dario 自己而非 Anthropic:
/// - **401**:上游拒了 access token。dario 会把号放进鉴权冷却并在下一轮刷新;真死号由
///   dario-supervisor 判定后在 `ensure` 返回 409(→ TokenInvalid)。这里只当瞬时失败,
///   不永久禁用(caio 已不持有 refresh token,无从「刷新后重试」);
/// - **503 `dario_overage_guard`**:dario 发现该号被按超额计费,停服 30 分钟 → 临时封禁冷却;
/// - **503 `No accounts available in pool`**:该号在 dario 内部的鉴权冷却或限流窗口里 → 限流;
/// - **429**(含 dario 本地 `pool_parked`)→ 限流。
pub(crate) fn classify_chat_status(code: u16, body: &str) -> UpstreamErrorKind {
    if let Some(issue) = crate::account_issue::classify(code, body) {
        return match issue {
            gw_core::error::AccountIssue::Suspended => UpstreamErrorKind::TemporarilyBlocked,
            gw_core::error::AccountIssue::CredentialInvalid => UpstreamErrorKind::TokenInvalid,
        };
    }
    match code {
        400 => UpstreamErrorKind::BadRequest,
        401 => UpstreamErrorKind::ServerError,
        402 => UpstreamErrorKind::QuotaExhausted, // Anthropic monthly quota (aligns gw-kiro)
        403 => UpstreamErrorKind::BadRequest, // model/region/permission; not a dead token
        429 => UpstreamErrorKind::RateLimited,
        503 if body.contains("dario_overage_guard") => UpstreamErrorKind::TemporarilyBlocked,
        503 if body.contains("No accounts available in pool") => UpstreamErrorKind::RateLimited,
        // 上游 5xx 是模型端点/容量问题,不是账号健康问题:归 Overloaded 后
        // 1) 不累加 failure_count、不禁用账号;2) 不换号(单号 pool 也无号可换);
        // 3) 是否可同号重试另由送达证据决定,不能仅凭 5xx 推断尚未执行。
        // 529 是 Anthropic 明确的 overloaded_error;500/502/503/504 同样不该
        // 由某个健康账号背锅(2026-07-25 opus-5 事故的同一教训)。
        500..=599 => UpstreamErrorKind::Overloaded,
        _ => UpstreamErrorKind::Other,
    }
}

pub(crate) fn chat_status_error(code: u16, body: &str) -> UpstreamError {
    let kind = classify_chat_status(code, body);
    let delivery = if kind == UpstreamErrorKind::Overloaded {
        // 普通 5xx 也可能是旧 dario 在上游提交后合成的 502/504。
        // 只有结构化的 529 过载拒绝能证明未接纳,免罚号不等于允许重放。
        let rejected = code == 529
            && serde_json::from_str::<serde_json::Value>(body).is_ok_and(|v| {
                v["type"] == "error" && v["error"]["type"] == "overloaded_error"
            });
        if rejected { RequestDelivery::NotSubmitted } else { RequestDelivery::Unknown }
    } else {
        RequestDelivery::Untracked
    };
    let mut error = UpstreamError::new(
        kind,
        format!("dario/anthropic {code}: {}", body.chars().take(500).collect::<String>()),
    )
    .with_status(code)
    .with_delivery(delivery);
    error.account_issue = crate::account_issue::classify(code, body);
    error
}

/// 只用明确的窗口耗尽证据区分普通限速；未来的 reset 本身不代表额度已用完。
fn chat_response_error(code: u16, headers: &reqwest::header::HeaderMap, body: &str) -> UpstreamError {
    let mut error = chat_status_error(code, body);
    if code != 429 {
        return error;
    }
    let retry_after = headers.get("retry-after").and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let parked = headers.get("x-dario-upstream-rejection").is_some_and(|v| v == "pool_parked")
        || serde_json::from_str::<serde_json::Value>(body).is_ok_and(|v| v["reason"] == "pool_parked");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_secs();
    let mut reset_wait: Option<u64> = None;
    let mut exhausted = false;
    for window in ["5h", "7d"] {
        let utilization = headers.get(format!("anthropic-ratelimit-unified-{window}-utilization"))
            .and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<f64>().ok());
        if utilization.is_some_and(|v| v >= 1.0) {
            exhausted = true;
            if let Some(reset) = headers.get(format!("anthropic-ratelimit-unified-{window}-reset"))
                .and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok()).filter(|reset| *reset > now) {
                reset_wait = Some(reset_wait.unwrap_or(0).max(reset - now));
            }
        }
    }
    if let Some(seconds) = if parked || exhausted { reset_wait.into_iter().chain(retry_after).max() } else { None } {
        error.kind = UpstreamErrorKind::QuotaExhausted;
        error.delivery = RequestDelivery::NotSubmitted;
        error.quota_retry_after = Some(std::time::Duration::from_secs(seconds.max(1)));
    }
    error
}

// ── Task 3.2: Forward to dario sidecar ───────────────────────────────────────

/// Forward a chat request to the local dario sidecar and stream back
/// `StreamItem` events.
///
/// # Key invariants
/// - **Force `stream: true`**: Anthropic returns a single JSON blob for
///   `stream: false`; `drain_sse_frames` cannot split it → zero events, zero
///   usage.  caio's `collect_response` folds the SSE into a non-streaming
///   response for clients that requested `stream: false` (spec §6.3).
/// - **Emit Usage even on error**: a mid-stream network error must still yield
///   the usage observed so far so per-key billing is not truncated.
pub(crate) async fn chat_via_sidecar(
    cfg: &DarioConfig,
    client: &reqwest::Client,
    ratelimit: RateLimitStore,
    outbound: Outbound<'_>,
    ctx: &CallCtx,
    url: &str,
) -> Result<ChatStream, UpstreamError> {
    // 凭证、身份(device_id / account_uuid)、出口代理都在该号自己的 dario 进程里,
    // 这里只带入站鉴权与会话键。
    let session_id = ctx.session_id.as_str();

    let Outbound { body, reverse: mut cc_reverse, client: cc_client, anthropic_beta } = outbound;

    let mut rb = client
        .post(url)
        .header("content-type", "application/json")
        .header("x-api-key", &cfg.api_key); // dario 入站鉴权(DARIO_API_KEY)
    // 只恢复原生 CC 明确携带的逐轮控制协议;其余 beta、鉴权与身份仍由 dario 管理。
    if let Some(beta) = anthropic_beta {
        rb = rb.header("anthropic-beta", beta);
    }
    // 只在非空时发 x-session-id:空串会让 dario 把所有无会话请求并成同一个会话。
    // 进程以 --session-per-client 启动:同号不同会话各有自己的上游会话 ID。
    //
    // 摘要完整命名空间，保留 NUL/Unicode 的区别且不把客户身份泄露到 HTTP 头。
    if !session_id.is_empty() {
        rb = rb.header("x-session-id", format!("caio-session-v1-{}", gw_core::routing::short_hash(&["dario-sidecar-v1", session_id])));
    }

    // 翻译 / 透传路径的字节已按 CC 字段顺序写好(见 crate::cc);否则是 forwarded_body_bytes 的结果。
    let resp = rb
        .body(body)
        .send()
        .await
        // 连不上本机 dario 进程是基础设施故障(supervisor 重启/进程回收),
        // 不是这个账号的错:标为连带故障,不扣账号健康、不累计连续失败。
        .map_err(|e| UpstreamError::network(format!("dario 进程连接失败: {e}"))
            .with_delivery(gw_core::error::RequestDelivery::Unknown)
            .as_collateral_failure())?;

    let status = resp.status();

    // 翻译 / 透传过的请求:记下 Anthropic 的计费归类(five_hour / seven_day = 仍按订阅额度;
    // 其它值说明被归到了别的计费口径),按客户端看翻译是否把请求留在订阅里。
    if let Some(kind) = cc_client {
        let claim = resp
            .headers()
            .get("anthropic-ratelimit-unified-representative-claim")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        tracing::info!(
            target: "dario_cc",
            account = %ctx.account.account_id,
            client = kind.as_str(),
            status = status.as_u16(),
            claim,
            "dario CC 回包"
        );
    }

    // 抓取经 sidecar 透传回来的 Anthropic 5h/7d 利用率头,缓存供 account_quota 只读返回。
    // 成功与 429 响应都带这些头(429 尤其有价值:正好命中限额),故在成功/错误分流**之前**捕获。
    // 无相关头 → 保留旧快照(不拿空响应抹掉已知用量)。**就地 merge**(只覆盖本次带到的窗口,
    // 保留另一窗口的上次已知值)。poison 用 into_inner 恢复(与 account_quota 读路径一致,#3)。
    if let Some(fresh) = parse_dario_ratelimit(resp.headers()) {
        let mut m = ratelimit.lock().unwrap_or_else(|p| p.into_inner());
        m.entry(ctx.account.account_id.clone()).or_default().merge_present(&fresh);
    }

    if !status.is_success() {
        let code = status.as_u16();
        let response_headers = resp.headers().clone();
        // 子机号:hub 的标记(子机离线/排空/途中断开)与子机侧的阶段标记(ensure / dario
        // 转发失败),都不是 Anthropic 的回答,先于状态码分类处理。
        let mark = crate::supervisor::node_mark(resp.headers());
        let stage = resp
            .headers()
            .get(gw_core::node::HDR_STAGE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let text = resp.text().await.unwrap_or_default();
        if let Some(mark) = mark {
            return Err(crate::supervisor::node_mark_error(mark, &text));
        }
        match stage.as_deref() {
            Some(gw_core::node::STAGE_ENSURE) => {
                // 带 x-caio-stage: ensure 的回包只可能来自子机(本机路径不经过它)。
                return Err(crate::supervisor::ensure_failure(&ctx.account.account_id, code, &text, true));
            }
            Some(gw_core::node::STAGE_DARIO) => {
                // agent 自己产的 502/504(连不上 dario / dario 没回响应头)。这是远端基础设施
                // 状态,不该计入账号健康(同 node_mark_error 的理由,用 RateLimited);
                // 投递语义是 Unknown —— 请求可能已发到 dario,就地失败,不换号重发。
                return Err(UpstreamError::new(
                    UpstreamErrorKind::RateLimited,
                    format!("子机转发 dario 失败({code}): {}", text.chars().take(200).collect::<String>()),
                )
                .with_delivery(gw_core::error::RequestDelivery::Unknown));
            }
            _ => {}
        }
        return Err(chat_response_error(code, &response_headers, &text));
    }

    // Stream response bytes, parse SSE frames on the fly.
    // Fix1: use a raw byte buffer so multi-byte UTF-8 characters (CJK / emoji)
    // that straddle chunk boundaries are never corrupted by lossy decoding.
    let mut byte_stream = resp.bytes_stream();
    let stream = async_stream::stream! {
        let mut buf: Vec<u8> = Vec::new();
        let mut acc = UsageAcc::default();
        loop {
            match byte_stream.next().await {
                Some(Ok(chunk)) => {
                    buf.extend_from_slice(&chunk);
                    let (frames, rest) = drain_sse_frames_bytes(&buf);
                    buf = rest;
                    for (event, data_str) in frames {
                        // Skip empty data and OpenAI-style [DONE] sentinel silently.
                        if data_str.is_empty() || data_str == "[DONE]" {
                            continue;
                        }
                        // Fix1: skip (warn) on JSON parse failure instead of emitting
                        // a Null data frame, which would be forwarded to the client as
                        // a malformed SSE event.
                        match serde_json::from_str::<serde_json::Value>(&data_str) {
                            Ok(data) => {
                                if event == "error" || data["type"] == "error" {
                                    let error = chat_status_error(403, &data_str)
                                        .with_delivery(RequestDelivery::Submitted);
                                    if error.account_issue.is_some() {
                                        yield Ok(StreamItem::Usage(std::mem::take(&mut acc).into_usage()));
                                        yield Err(error);
                                        return;
                                    }
                                }
                                // 翻译过工具名的回包:工具调用改回客户端的名字与参数(按块缓冲)。
                                let events = match cc_reverse.as_mut() {
                                    Some(m) => m.on_event(event, data),
                                    None => vec![(event, data)],
                                };
                                for (event, data) in events {
                                    acc.observe(&event, &data);
                                    yield Ok(StreamItem::Sse(SseEvent::new(event, data)));
                                }
                            }
                            Err(_) => {
                                tracing::warn!(
                                    event = %event,
                                    data = %data_str.chars().take(200).collect::<String>(),
                                    "dario SSE frame JSON parse failed, skipping frame"
                                );
                            }
                        }
                    }
                }
                Some(Err(e)) => {
                    // 缓冲中的工具调用原样放出,不吞(见 cc::reverse)。
                    if let Some(m) = cc_reverse.as_mut() {
                        for (event, data) in m.finish() {
                            yield Ok(StreamItem::Sse(SseEvent::new(event, data)));
                        }
                    }
                    // Even on a mid-stream network error, emit the usage
                    // observed so far so per-key billing is not truncated.
                    yield Ok(StreamItem::Usage(std::mem::take(&mut acc).into_usage()));
                    yield Err(UpstreamError::network(format!("dario stream interrupted: {e}")));
                    return;
                }
                None => break,
            }
        }
        if let Some(m) = cc_reverse.as_mut() {
            for (event, data) in m.finish() {
                yield Ok(StreamItem::Sse(SseEvent::new(event, data)));
            }
        }
        // Normal end: emit final usage.
        yield Ok(StreamItem::Usage(acc.into_usage()));
    };
    Ok(Box::pin(stream))
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_from_start_and_delta() {
        let start = serde_json::json!({
            "type": "message_start",
            "message": {
                "usage": {
                    "input_tokens": 100,
                    "cache_read_input_tokens": 40,
                    "cache_creation_input_tokens": 10
                }
            }
        });
        let delta = serde_json::json!({
            "type": "message_delta",
            "usage": { "output_tokens": 25 }
        });
        let mut acc = UsageAcc::default();
        acc.observe("message_start", &start);
        acc.observe("message_delta", &delta);
        let u = acc.into_usage();
        assert_eq!(
            (u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_creation_tokens),
            (100, 25, 40, 10)
        );
        assert_eq!(u.real_cache_read_tokens, 0);
        assert_eq!(u.metering_credit, 0.0);
    }

    #[test]
    fn split_frames_and_keep_partial() {
        let (f, rest) = drain_sse_frames(
            "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: par",
        );
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].0, "message_start");
        assert_eq!(rest, "event: par");
    }

    // ── Fix1: byte-buffer SSE splitter tests ─────────────────────────────────

    #[test]
    fn bytes_split_basic_frame() {
        let (f, rest) = drain_sse_frames_bytes(
            b"event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: par",
        );
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].0, "message_start");
        assert_eq!(rest, b"event: par");
    }

    /// Fix1 core: CJK / emoji split mid-character across two chunks must not
    /// produce U+FFFD replacement characters in the decoded data.
    #[test]
    fn bytes_buffer_preserves_multibyte_unicode_across_chunk_boundary() {
        // "你好世界" = [E4 BD A0] [E5 A5 BD] [E4 B8 96] [E7 95 8C] — 12 bytes
        let json_data = r#"{"text":"你好世界"}"#;
        let frame = format!("event: test\ndata: {}\n\n", json_data);
        let frame_bytes = frame.as_bytes();

        // Find the byte offset of "你" and split *one byte into* the first CJK char.
        let text_start = frame.find("你好世界").expect("CJK text must exist in frame");
        let split_point = text_start + 1; // one byte of "你" (0xE4) in chunk1

        let chunk1 = &frame_bytes[..split_point];
        let chunk2 = &frame_bytes[split_point..];

        // Simulate the streaming loop: accumulate bytes, then split frames.
        let mut buf = Vec::new();
        buf.extend_from_slice(chunk1);
        let (frames, leftover) = drain_sse_frames_bytes(&buf);
        assert!(frames.is_empty(), "no complete frame from partial chunk");
        buf = leftover;

        buf.extend_from_slice(chunk2);
        let (frames, leftover) = drain_sse_frames_bytes(&buf);
        assert_eq!(frames.len(), 1, "exactly one frame after both chunks");
        assert!(leftover.is_empty(), "no leftover after complete frame");

        let (event, data) = &frames[0];
        assert_eq!(event, "test");
        assert!(
            !data.contains('\u{FFFD}'),
            "replacement character found — unicode was corrupted: {}",
            data
        );
        let parsed: serde_json::Value = serde_json::from_str(data).expect("must be valid JSON");
        assert_eq!(parsed["text"], "你好世界");
    }

    #[test]
    fn bytes_single_chunk_multiple_frames() {
        // Two complete frames in one chunk — both should be returned.
        let input = b"event: a\ndata: {\"n\":1}\n\nevent: b\ndata: {\"n\":2}\n\n";
        let (frames, leftover) = drain_sse_frames_bytes(input);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].0, "a");
        assert_eq!(frames[1].0, "b");
        assert!(leftover.is_empty());
    }

    #[test]
    fn windows_unicode_sse_survives_every_byte_split() {
        let args = serde_json::json!({"file_path": "C:\\Users\\用户\\项目😀\\文件.txt", "content": "第一行\r\n第二行\r\n"}).to_string();
        let data = serde_json::json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": args}});
        let frame = format!("event: content_block_delta\ndata: {data}\n\n");
        for split in 0..=frame.len() {
            let (mut frames, mut rest) = drain_sse_frames_bytes(&frame.as_bytes()[..split]);
            rest.extend_from_slice(&frame.as_bytes()[split..]);
            let (tail, rest) = drain_sse_frames_bytes(&rest);
            frames.extend(tail);
            assert!(rest.is_empty());
            assert_eq!(frames.len(), 1, "split={split}");
            assert_eq!(serde_json::from_str::<serde_json::Value>(&frames[0].1).unwrap(), data);
        }
    }

    #[test]
    fn windows_history_with_lone_utf16_surrogate_fails_on_every_replay() {
        let raw = br#"{"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"C:\\Users\\test\r\n\ud83d"}]}]}"#;
        for _ in 0..2 {
            assert!(axum::Json::<serde_json::Value>::from_bytes(raw).is_err());
        }
        let paired = br#"{"text":"\ud83d\ude00","literal":"\\ud83d"}"#;
        let parsed = axum::Json::<serde_json::Value>::from_bytes(paired).unwrap();
        assert_eq!(parsed.0["text"], "😀");
        assert_eq!(parsed.0["literal"], r"\ud83d");
    }

    // ── Fix3: classify_chat_status tests ─────────────────────────────────────

    #[test]
    fn classify_403_suspend_is_temporarily_blocked() {
        assert_eq!(
            classify_chat_status(403, "account suspended by upstream"),
            UpstreamErrorKind::TemporarilyBlocked
        );
    }

    #[test]
    fn classify_403_non_suspend_is_bad_request() {
        // 403 without "suspend" → BadRequest (model/region/permission, not a dead token).
        assert_eq!(
            classify_chat_status(403, "Forbidden: model not available in your region"),
            UpstreamErrorKind::BadRequest
        );
        assert_eq!(
            classify_chat_status(403, "permission denied"),
            UpstreamErrorKind::BadRequest
        );
    }

    #[test]
    fn classify_other_status_codes() {
        assert_eq!(classify_chat_status(400, "bad input"), UpstreamErrorKind::BadRequest);
        // 令牌由 dario 托管:401 是瞬时失败(dario 会刷新),真死号由管理器 409 判定。
        assert_eq!(classify_chat_status(401, "unauthorized"), UpstreamErrorKind::ServerError);
        assert_eq!(classify_chat_status(402, "quota"), UpstreamErrorKind::QuotaExhausted);
        assert_eq!(classify_chat_status(429, "rate limited"), UpstreamErrorKind::RateLimited);
        assert_eq!(classify_chat_status(503, "server error"), UpstreamErrorKind::Overloaded);
    }

    #[test]
    fn quota_window_parked_carries_reset_without_guessing_from_429() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "13256".parse().unwrap());
        for marker_in_header in [false, true] {
            let body = if marker_in_header {
                headers.insert("x-dario-upstream-rejection", "pool_parked".parse().unwrap());
                "{}"
            } else {
                r#"{"reason":"pool_parked","error":{"type":"rate_limit_error"}}"#
            };
            let error = chat_response_error(429, &headers, body);
            assert_eq!(error.kind, UpstreamErrorKind::QuotaExhausted);
            assert_eq!(error.quota_retry_after, Some(std::time::Duration::from_secs(13256)));
            assert_eq!(error.delivery, RequestDelivery::NotSubmitted);
            assert!(error.account_issue.is_none());
        }
        headers.remove("x-dario-upstream-rejection");
        let error = chat_response_error(429, &headers, r#"{"error":{"type":"rate_limit_error"}}"#);
        assert_eq!(error.kind, UpstreamErrorKind::RateLimited, "retry-after 长也不能单独证明额度耗尽");
        assert!(error.quota_retry_after.is_none());
    }

    #[test]
    fn quota_window_uses_only_exhausted_windows_and_longest_reset() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("anthropic-ratelimit-unified-5h-utilization", "1.02".parse().unwrap());
        headers.insert("anthropic-ratelimit-unified-5h-reset", (now + 300).to_string().parse().unwrap());
        headers.insert("anthropic-ratelimit-unified-7d-utilization", "0.25".parse().unwrap());
        headers.insert("anthropic-ratelimit-unified-7d-reset", (now + 7200).to_string().parse().unwrap());
        let error = chat_response_error(429, &headers, "{}");
        assert_eq!(error.kind, UpstreamErrorKind::QuotaExhausted);
        assert!((299..=300).contains(&error.quota_retry_after.unwrap().as_secs()));
        headers.insert("anthropic-ratelimit-unified-7d-utilization", "1".parse().unwrap());
        let error = chat_response_error(429, &headers, "{}");
        assert!((7199..=7200).contains(&error.quota_retry_after.unwrap().as_secs()));
        headers.insert("anthropic-ratelimit-unified-5h-utilization", "0.5".parse().unwrap());
        headers.insert("anthropic-ratelimit-unified-7d-utilization", "0.25".parse().unwrap());
        assert_eq!(chat_response_error(429, &headers, "{}").kind, UpstreamErrorKind::RateLimited);
        assert_eq!(chat_response_error(503, &headers, "{}").kind, UpstreamErrorKind::Overloaded);
    }

    #[tokio::test]
    async fn quota_window_sidecar_keeps_parked_headers_in_error() {
        let app = axum::Router::new().route("/v1/messages", axum::routing::post(|| async {
            (axum::http::StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", "13256"), ("x-dario-upstream-rejection", "pool_parked")],
                r#"{"error":{"type":"rate_limit_error"},"reason":"pool_parked"}"#)
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let account = Arc::new(gw_core::account::Account {
            account_id: "synthetic".into(), provider: "claude-dario".into(), max_concurrency: 1,
            disabled: false, created_at: 0, extra: Default::default(),
        });
        let ctx = CallCtx { account, session_id: "synthetic-session".into(), cache_key: String::new() };
        let outbound = Outbound { body: b"{}".to_vec(), reverse: None, client: None, anthropic_beta: None };
        let result = chat_via_sidecar(&Default::default(), &reqwest::Client::new(), Default::default(), outbound, &ctx, &url).await;
        server.abort();
        let Err(error) = result else { panic!("mock must reject") };
        assert_eq!(error.kind, UpstreamErrorKind::QuotaExhausted);
        assert_eq!(error.quota_retry_after, Some(std::time::Duration::from_secs(13256)));
        assert_eq!(error.delivery, RequestDelivery::NotSubmitted);
    }

    #[test]
    fn chat_status_error_unproven_5xx_is_unknown_and_spares_health() {
        for (code, body) in [
            (500, r#"{"type":"error","error":{"type":"api_error"}}"#),
            (502, r#"{"error":"Proxy error","message":"Failed to reach upstream API"}"#),
            (503, "Service unavailable"),
            (504, r#"{"error":"Upstream timeout","message":"Anthropic did not respond within 300s"}"#),
            (529, "overloaded_error"),
            (529, r#"{"type":"error","error":{"type":"api_error","message":"overloaded_error"}}"#),
            (529, r#"{"error":{"type":"overloaded_error"}}"#),
            (529, r#"{"type":"error","error":{"type":"overloaded_error"}"#),
            (502, r#"{"type":"error","error":{"type":"overloaded_error"}}"#),
        ] {
            let error = chat_status_error(code, body);
            assert_eq!(error.kind, UpstreamErrorKind::Overloaded, "{code}: {body}");
            assert_eq!(error.status_code, Some(code));
            assert_eq!(error.delivery, RequestDelivery::Unknown, "{code}: {body}");
            assert!(error.kind.spares_account_health());
        }
    }

    #[test]
    fn chat_status_error_explicit_529_rejection_is_not_submitted() {
        let error = chat_status_error(529,
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"},"request_id":"synthetic"}"#);
        assert_eq!(error.kind, UpstreamErrorKind::Overloaded);
        assert_eq!(error.delivery, RequestDelivery::NotSubmitted);
        assert_eq!(error.status_code, Some(529));
        assert!(error.kind.spares_account_health());
    }

    #[test]
    fn classify_dario_local_rejections() {
        // dario 本地限流(pool_parked)与上游 429 同为限流。
        assert_eq!(
            classify_chat_status(429, r#"{"error":{"type":"rate_limit_error"},"reason":"pool_parked"}"#),
            UpstreamErrorKind::RateLimited
        );
        assert_eq!(
            classify_chat_status(503, r#"{"type":"error","error":{"type":"dario_overage_guard","message":"dario halted"}}"#),
            UpstreamErrorKind::TemporarilyBlocked
        );
        assert_eq!(
            classify_chat_status(503, r#"{"error":"No accounts available in pool","message":"all accounts are rate-limited or in auth cool-down; retry shortly"}"#),
            UpstreamErrorKind::RateLimited
        );
        // 已知的本地拒绝不受普通 5xx 的送达收紧影响。
        for body in ["dario_overage_guard", "No accounts available in pool"] {
            assert_eq!(chat_status_error(503, body).delivery, RequestDelivery::Untracked);
        }
    }

    #[test]
    fn affinity_hashes_first_user_text() {
        let b = serde_json::json!({
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hello world"}]}]
        });
        let k = affinity_from_body(&b);
        assert!(k.is_some());
        // Same first-user text → same key (process-stable)
        assert_eq!(k, affinity_from_body(&b));
    }

    #[test]
    fn affinity_hashes_all_first_user_blocks_including_image_only_and_tools() {
        use serde_json::json;
        let body = |content| json!({"messages":[{"role":"user","content":content}]});
        let a = body(json!([{"type":"text","text":"same"}, {"type":"text","text":"A"}]));
        let b = body(json!([{"type":"text","text":"same"}, {"type":"text","text":"B"}]));
        assert_ne!(affinity_from_body(&a), affinity_from_body(&b));
        for kind in ["image", "tool_result"] {
            let a = body(json!([{"type":kind,"source":{"data":"A"},"content":"A"}]));
            let mut b = a.clone();
            b["messages"][0]["content"][0]["source"]["data"] = json!("B");
            assert!(affinity_from_body(&a).is_some());
            assert_ne!(affinity_from_body(&a), affinity_from_body(&b));
            let mut turn2 = a.clone();
            turn2["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":"reply"}), json!({"role":"user","content":"next"})]);
            assert_eq!(affinity_from_body(&a), affinity_from_body(&turn2));
        }
    }

    #[test]
    fn unicode_metadata_does_not_slice_inside_a_character() {
        let uid = format!("session_{}😀tail", "a".repeat(35));
        assert_eq!(extract_session_id(&uid), None);
        let body = serde_json::json!({"metadata":{"user_id":uid}, "messages":[{"role":"user","content":"fallback"}]});
        assert_eq!(affinity_key_from_body(&body), affinity_from_body(&body));
    }

    #[test]
    fn cache_breakpoints_and_later_tool_turns_do_not_change_content_session() {
        use serde_json::json;
        let body = json!({"messages":[{"role":"user","content":[
            {"type":"text","text":"same"},
            {"type":"image","source":{"type":"base64","data":"fake"}},
            {"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"result"}]}
        ]}]});
        let expected = affinity_from_body(&body);
        for index in 0..3 {
            let mut cached = body.clone();
            cached["messages"][0]["content"][index]["cache_control"] = json!({"type":"ephemeral","ttl":"1h"});
            cached["messages"][0]["content"][2]["content"][0]["cache_control"] = json!({"type":"ephemeral"});
            cached["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"Read","input":{}}]}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"new result"}]})]);
            assert_eq!(expected, affinity_from_body(&cached));
        }
        let mut tool_input = json!({"messages":[{"role":"user","content":[{"type":"tool_use","input":{"cache_control":1}}]}]});
        let before = affinity_from_body(&tool_input);
        tool_input["messages"][0]["content"][0]["input"]["cache_control"] = json!(2);
        assert_ne!(before, affinity_from_body(&tool_input), "工具 input 内同名业务字段不能被当传输标记剔除");
    }

    #[test]
    fn affinity_none_without_messages() {
        assert_eq!(affinity_from_body(&serde_json::json!({})), None);
    }

    #[test]
    fn affinity_key_prefers_session_id_from_metadata() {
        let sid = "11111111-2222-4333-8444-555555555555";
        let b = serde_json::json!({
            "metadata": {"user_id": format!("user_abc_account__session_{sid}")},
            "messages": [{"role": "user", "content": "hello"}]
        });
        // session_id 路径优先,且与首条文本无关
        assert_eq!(affinity_key_from_body(&b), Some(format!("dario-sid-{sid}")));
    }

    #[test]
    fn affinity_key_session_id_stable_across_turns_regardless_of_text() {
        let sid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let uid = serde_json::json!({"session_id": sid}).to_string();
        let turn1 = serde_json::json!({
            "metadata": {"user_id": uid},
            "messages": [{"role": "user", "content": "first question"}]
        });
        let turn2 = serde_json::json!({
            "metadata": {"user_id": uid},
            "messages": [
                {"role": "user", "content": "first question"},
                {"role": "assistant", "content": "answer"},
                {"role": "user", "content": "totally different follow-up"}
            ]
        });
        // 同会话不同轮、首条文本即便变化,session_id 键恒定 → 钉同号
        let k = affinity_key_from_body(&turn1);
        assert_eq!(k, Some(format!("dario-sid-{sid}")));
        assert_eq!(k, affinity_key_from_body(&turn2));
    }

    #[test]
    fn affinity_key_falls_back_to_text_hash_without_metadata() {
        let b = serde_json::json!({
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hello world"}]}]
        });
        // 无 metadata → 回退首条文本哈希(与 affinity_from_body 同值)
        assert_eq!(affinity_key_from_body(&b), affinity_from_body(&b));
        assert!(affinity_key_from_body(&b).unwrap().starts_with("dario-"));
    }

    #[test]
    fn affinity_key_ignores_invalid_session_id() {
        // user_id 里没有合法 UUID → 退回文本哈希,不 panic
        let b = serde_json::json!({
            "metadata": {"user_id": "user_no_session_here"},
            "messages": [{"role": "user", "content": "q"}]
        });
        assert_eq!(affinity_key_from_body(&b), affinity_from_body(&b));
    }

    #[test]
    fn extract_session_id_handles_json_and_string_forms() {
        let sid = "12345678-1234-4234-8234-123456789abc";
        assert_eq!(
            extract_session_id(&serde_json::json!({"session_id": sid}).to_string()),
            Some(sid.to_string())
        );
        assert_eq!(
            extract_session_id(&format!("anything_session_{sid}_suffix")),
            Some(sid.to_string())
        );
        assert_eq!(extract_session_id("no uuid at all"), None);
        assert_eq!(extract_session_id("session_not-a-valid-uuid"), None);
    }

    fn prepare_forwarded_body(body: serde_json::Value) -> serde_json::Value {
        serde_json::from_slice(&forwarded_body_bytes(&body)).unwrap()
    }

    /// 改造前的写法:拿到一份自有的 body 就地覆盖两个字段,再由 reqwest `.json()` 序列化。
    fn legacy_forwarded_bytes(mut body: serde_json::Value) -> Vec<u8> {
        if let serde_json::Value::Object(ref mut m) = body {
            m.insert("stream".into(), serde_json::Value::Bool(true));
            m.insert("service_tier".into(), serde_json::Value::String("standard_only".into()));
        }
        serde_json::to_vec(&body).unwrap()
    }

    #[test]
    fn forwarded_bytes_match_the_owned_rewrite_byte_for_byte() {
        for body in fixtures::sample_bodies() {
            assert_eq!(
                forwarded_body_bytes(&body),
                legacy_forwarded_bytes(body.clone()),
                "{}",
                body.to_string().chars().take(120).collect::<String>()
            );
        }
    }

    #[test]
    fn forwarded_body_forces_stream_and_blocks_fast_keeps_thinking() {
        // 客户端开了 /fast(service_tier:auto)+ 拉满思考强度 + 结构化输出。
        let body = prepare_forwarded_body(serde_json::json!({
            "model": "claude-opus-4-8",
            "messages": [],
            "stream": false,
            "service_tier": "auto",                       // fast 档
            "thinking": {"type": "enabled", "budget_tokens": 4096},
            "output_config": {"effort": "max", "format": {"type": "json_schema"}}
        }));
        // 强制流式。
        assert_eq!(body["stream"], serde_json::json!(true));
        // fast 被降级为普通档(覆盖客户端的 auto)。
        assert_eq!(body["service_tier"], serde_json::json!("standard_only"), "必须屏蔽 fast 档");
        // 思考强度 / thinking / 结构化输出 一律原样保留(只动 service_tier)。
        assert_eq!(body["output_config"]["effort"], serde_json::json!("max"), "思考强度不得被动");
        assert_eq!(body["thinking"]["type"], serde_json::json!("enabled"));
        assert_eq!(body["thinking"]["budget_tokens"], serde_json::json!(4096));
        assert_eq!(body["output_config"]["format"]["type"], serde_json::json!("json_schema"));
    }

    #[test]
    fn forwarded_body_sets_standard_tier_even_when_client_omits_it() {
        // 客户端没传 service_tier 时也强制 standard_only(防默认 auto 走优先级)。
        let body = prepare_forwarded_body(serde_json::json!({
            "model": "claude-opus-4-8", "messages": []
        }));
        assert_eq!(body["service_tier"], serde_json::json!("standard_only"));
        assert_eq!(body["stream"], serde_json::json!(true));
    }

    // ── 5h/7d 配额捕获 ────────────────────────────────────────────────────────

    use reqwest::header::{HeaderMap, HeaderValue};

    #[test]
    fn parse_ratelimit_reads_5h_7d_reset_status_and_converts_to_percent() {
        let mut h = HeaderMap::new();
        h.insert("anthropic-ratelimit-unified-5h-utilization", HeaderValue::from_static("0.37"));
        h.insert("anthropic-ratelimit-unified-7d-utilization", HeaderValue::from_static("0.12"));
        h.insert("anthropic-ratelimit-unified-reset", HeaderValue::from_static("1750000000"));
        h.insert("anthropic-ratelimit-unified-5h-reset", HeaderValue::from_static("1750000100"));
        h.insert("anthropic-ratelimit-unified-7d-reset", HeaderValue::from_static("1750500000"));
        h.insert("anthropic-ratelimit-unified-status", HeaderValue::from_static("allowed"));
        let s = parse_dario_ratelimit(&h).expect("应解析出快照");
        assert_eq!(s.util5h, Some(0.37));
        assert_eq!(s.util7d, Some(0.12));
        assert_eq!(s.reset5h, Some(1_750_000_100));
        assert_eq!(s.reset7d, Some(1_750_500_000));
        assert_eq!(s.status, "allowed");
        // 分数 → 百分比窗口
        let q = s.to_quota().expect("两窗口齐全应有 quota");
        assert_eq!(q.windows.len(), 2);
        assert_eq!(q.windows[0].label, "5h");
        assert!((q.windows[0].percent_used - 37.0).abs() < 1e-6);
        assert_eq!(q.windows[0].reset_at, Some(1_750_000_100));
        assert_eq!(q.windows[1].label, "7d");
        assert_eq!(q.windows[1].reset_at, Some(1_750_500_000));
        assert!((q.windows[1].percent_used - 12.0).abs() < 1e-6);
        assert_eq!(q.currency.as_deref(), Some("allowed"));
        // 积分字段保持 0(dario 无积分概念)
        assert_eq!(q.limit, 0.0);
    }

    #[test]
    fn parse_ratelimit_none_when_no_utilization_headers() {
        // 完全无头 → None。
        assert!(parse_dario_ratelimit(&HeaderMap::new()).is_none());
        // 只有 status、无 5h/7d → 仍 None(避免拿无用量的响应抹掉旧快照)。
        let mut h = HeaderMap::new();
        h.insert("anthropic-ratelimit-unified-status", HeaderValue::from_static("allowed"));
        assert!(parse_dario_ratelimit(&h).is_none());
    }

    #[test]
    fn parse_ratelimit_partial_5h_only_emits_only_5h_window() {
        let mut h = HeaderMap::new();
        h.insert("anthropic-ratelimit-unified-5h-utilization", HeaderValue::from_static("1.05"));
        let s = parse_dario_ratelimit(&h).expect("有 5h 即应解析");
        assert_eq!(s.util5h, Some(1.05));
        assert_eq!(s.util7d, None); // 未知,不是 0
        assert_eq!(s.reset5h, None);
        let q = s.to_quota().expect("有 5h 即应有 quota");
        // 只渲染已知窗口:不伪造 7d 0%(对抗审查 #2)。
        assert_eq!(q.windows.len(), 1);
        assert_eq!(q.windows[0].label, "5h");
        // 超额(>100%)如实体现,不 clamp。
        assert!((q.windows[0].percent_used - 105.0).abs() < 1e-6);
        assert!(q.currency.is_none()); // status 缺失 → label None。
    }

    #[test]
    fn unified_reset_does_not_invent_two_window_deadlines() {
        let mut h = HeaderMap::new();
        h.insert("anthropic-ratelimit-unified-5h-utilization", HeaderValue::from_static("0.2"));
        h.insert("anthropic-ratelimit-unified-7d-utilization", HeaderValue::from_static("0.3"));
        h.insert("anthropic-ratelimit-unified-reset", HeaderValue::from_static("1750000000"));
        let q = parse_dario_ratelimit(&h).unwrap().to_quota().unwrap();
        assert!(q.windows.iter().all(|w| w.reset_at.is_none()));
        let mut old = DarioRateLimit { util5h: Some(0.9), reset5h: Some(100), ..Default::default() };
        old.merge_present(&DarioRateLimit { util5h: Some(0.1), observed5h: 200, ..Default::default() });
        assert_eq!(old.reset5h, None, "新周期不沿用已到期的旧 reset");
    }

    #[test]
    fn merge_present_keeps_last_known_other_window() {
        // 先有 5h+7d,再来一份 5h-only:7d 应保留上次已知值,而非被抹成未知/0。
        let mut acc = DarioRateLimit {
            util5h: Some(0.30),
            util7d: Some(0.10),
            reset5h: Some(100),
            reset7d: Some(700),
            status: "allowed".into(),
            ..Default::default()
        };
        let fresh_5h_only = DarioRateLimit {
            util5h: Some(0.55),
            util7d: None,
            reset5h: Some(200),
            status: String::new(),
            ..Default::default()
        };
        acc.merge_present(&fresh_5h_only);
        assert_eq!(acc.util5h, Some(0.55), "5h 应被更新");
        assert_eq!(acc.util7d, Some(0.10), "7d 应保留上次已知值");
        assert_eq!(acc.reset5h, Some(200));
        assert_eq!(acc.reset7d, Some(700), "7d 重置时间不能被 5h 的覆盖");
        assert_eq!(acc.status, "allowed", "status 缺失则保留旧值");
        let q = acc.to_quota().expect("merge 后两窗口齐全");
        assert_eq!(q.windows.len(), 2);
    }
}

/// 发送路径字节对比用的代表性请求:工具、图片、各形态 system、thinking、fast 档、非对象。
#[cfg(test)]
pub(crate) mod fixtures {
    use serde_json::{json, Value};

    pub(crate) fn sample_bodies() -> Vec<Value> {
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let tools = json!([
            {"name": "Bash", "description": "Run a shell command", "input_schema": {"type": "object",
                "properties": {"command": {"type": "string"}, "timeout": {"type": "number"}}, "required": ["command"]}},
            {"name": "Read", "description": "读取文件 😀", "input_schema": {"type": "object", "properties": {"file_path": {"type": "string"}}},
             "cache_control": {"type": "ephemeral"}}
        ]);
        vec![
            json!({"model": "claude-opus-4-8", "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]}),
            json!({
                "model": "claude-opus-5-5", "max_tokens": 64000, "stream": false, "service_tier": "auto",
                "system": [{"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.312;"},
                           {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude.", "cache_control": {"type": "ephemeral"}}],
                "tools": tools, "tool_choice": {"type": "auto"},
                "thinking": {"type": "enabled", "budget_tokens": 31999},
                "output_config": {"effort": "max"},
                "context_management": {"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]},
                "metadata": {"user_id": "user_abc_account__session_11111111-2222-4333-8444-555555555555"},
                "messages": [
                    {"role": "user", "content": [
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": png}},
                        {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjQK"}},
                        {"type": "text", "text": "C:\\Users\\用户\\项目 \"quoted\" \u{0001} tab\t\r\n换行"}]},
                    {"role": "assistant", "content": [
                        {"type": "thinking", "thinking": "let me think", "signature": "EqQBCkYIBxgCKkA="},
                        {"type": "redacted_thinking", "data": "EmwKAhgB"},
                        {"type": "tool_use", "id": "toolu_01", "name": "Bash", "input": {"command": "ls -la", "timeout": 1.5e3}}]},
                    {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "toolu_01", "is_error": false,
                         "content": [{"type": "text", "text": "total 0"}, {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": png}}]}]}
                ]
            }),
            json!({"model": "claude-sonnet-4-6", "system": "You are helpful.", "temperature": 0.7, "top_k": 5, "stop_sequences": ["\n\nHuman:"],
                   "stream": true, "service_tier": "standard_only", "messages": [{"role": "user", "content": "OS Version: Windows 11 Home China 10.0.22631"}],
                   "thinking": {"type": "adaptive"}, "big": u64::MAX, "neg": -1, "f": 0.1, "nul": null, "empty": {}, "arr": []}),
            json!({}),
            json!([1, 2, 3]),
            json!("not an object"),
        ]
    }
}
