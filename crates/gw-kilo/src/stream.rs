//! Kilo `/api/v1/responses` SSE 响应流解析、用量提取、BYOK 护栏断言与 `NativeDiagnostics` 采集。
//!
//! 审计加固要点（C2 / C3 / C4 / H3 / H4 / M4 / M5）：
//! - `SseDecoder::buf` 硬上限 16 MiB（防缺失 `\n\n` 导致 OOM）；
//! - `ParsedSseEvent` 单次解析 JSON，且忽略空/非 JSON `event: ping` / `event: keepalive` 心跳；
//! - `DiagnosticsStore` 改用 `parking_lot::Mutex`（零 poison）并强制硬上限淘汰最老项；
//! - `completed_usage_malformed` 仅对 `response.completed`（不对 `response.incomplete`）执行，且经滑窗多号确认
//!   （单次只隔离该号/报错，绝不因单号异常锁整池）；
//! - `cost` 同时解析数值与数字字符串；`is_byok != Some(true)` 或 `cost > 0` 带代际校验即时单号隔离。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::StreamExt;
use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use gw_core::provider::{ChatUsage, NativeDiagnostics, NativeItem, NativeStream};
use parking_lot::Mutex;
use serde_json::Value;

use crate::codex_bridge::{CodexStreamAdapter, CodexToolBridge};
use crate::guard::{
    is_enkrypt_guardrail_rejection, DriftInspection, GuardEpochs, ProtocolGuard,
};
use crate::transport::{HttpResponse, TransportError};

pub type DiagnosticsStore = Arc<Mutex<HashMap<(String, String), (NativeDiagnostics, Instant)>>>;

const MAX_DIAG_ENTRIES: usize = 2048;
/// 单条 SSE 帧缓冲硬上限（16 MiB），防止恶意/损坏流缺失 `\n\n` 耗尽内存（C2 修复）。
pub const MAX_SSE_EVENT_BYTES: usize = 16 * 1024 * 1024;

/// 下行响应头严格白名单（绝不向客户端透传 `set-cookie` / `x-vercel-*` / `cf-*` / `x-kilo-*` 内部头）。
pub fn sanitize_downstream_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, val) in headers {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "content-type" | "x-request-id" | "openai-version" | "openai-processing-ms"
        ) || lower.starts_with("x-ratelimit-")
        {
            out.push((lower, val.clone()));
        }
    }
    if !out.iter().any(|(k, _)| k == "content-type") {
        out.push((
            "content-type".to_owned(),
            "text/event-stream; charset=utf-8".to_owned(),
        ));
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedSseEvent {
    pub event_type: String,
    pub json: String,
    pub value: Value,
}

impl ParsedSseEvent {
    pub fn to_wire_bytes(&self) -> Bytes {
        // 多行 data: 在出站前压回单行紧凑 JSON，防止非法未加 `data: ` 前缀的续行破坏下游与 gw-app 单行解析器
        if self.json.contains('\n') || self.json.contains('\r') {
            let compact = serde_json::to_string(&self.value)
                .unwrap_or_else(|_| self.json.replace(['\r', '\n'], " "));
            Bytes::from(format!("event: {}\ndata: {}\n\n", self.event_type, compact))
        } else {
            Bytes::from(format!("event: {}\ndata: {}\n\n", self.event_type, self.json))
        }
    }
}

#[derive(Default)]
pub struct SseDecoder {
    buf: Vec<u8>,
}

impl SseDecoder {
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<ParsedSseEvent>, String> {
        if self.buf.len().saturating_add(chunk.len()) > MAX_SSE_EVENT_BYTES {
            return Err("SSE 单帧缓冲超过 16MiB 上限".to_owned());
        }
        self.buf.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some((end, consumed)) = find_boundary(&self.buf) {
            let block = std::str::from_utf8(&self.buf[..end])
                .map_err(|e| format!("SSE 帧非 UTF-8: {e}"))?
                .to_owned();
            self.buf.drain(..consumed);
            if let Some(ev) = parse_sse_block(&block)? {
                events.push(ev);
            }
        }
        Ok(events)
    }

    pub fn finish(&mut self) -> Result<Vec<ParsedSseEvent>, String> {
        if self.buf.is_empty() {
            return Ok(Vec::new());
        }
        let raw = std::mem::take(&mut self.buf);
        let block = String::from_utf8(raw).map_err(|e| format!("SSE 尾帧非 UTF-8: {e}"))?;
        Ok(parse_sse_block(&block)?.into_iter().collect())
    }
}

fn find_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    let candidates = [
        buf.windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| (p, p + 4)),
        buf.windows(2)
            .position(|w| w == b"\n\n")
            .map(|p| (p, p + 2)),
        buf.windows(3)
            .position(|w| w == b"\r\n\n")
            .map(|p| (p, p + 3)),
        buf.windows(3)
            .position(|w| w == b"\n\r\n")
            .map(|p| (p, p + 3)),
    ];
    candidates.into_iter().flatten().min_by_key(|(pos, _)| *pos)
}

fn parse_sse_block(raw: &str) -> Result<Option<ParsedSseEvent>, String> {
    let mut ev_name: Option<String> = None;
    let mut data_lines: Vec<&str> = Vec::new();
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(v) = line.strip_prefix("event:") {
            let t = v.trim();
            if !t.is_empty() {
                ev_name = Some(t.to_owned());
            }
        } else if let Some(v) = line.strip_prefix("data:") {
            data_lines.push(v.strip_prefix(' ').unwrap_or(v));
        }
    }
    if data_lines.is_empty() {
        return Ok(None);
    }
    let json = data_lines.join("\n");
    let trimmed = json.trim();
    // 忽略空 data: 心跳帧（不论是否携带 event:）与 [DONE] 终结标记
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(None);
    }
    // 忽略非 JSON 的 ping / keepalive 心跳帧（M4 修复）
    if ev_name
        .as_deref()
        .is_some_and(|n| matches!(n, "ping" | "keepalive"))
        && !trimmed.starts_with('{')
    {
        return Ok(None);
    }
    let value: Value =
        serde_json::from_str(&json).map_err(|e| format!("SSE data JSON 解析失败: {e}"))?;
    let event_type = ev_name
        .or_else(|| {
            value
                .get("type")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .ok_or_else(|| "SSE 事件缺少 type 字段".to_owned())?;
    Ok(Some(ParsedSseEvent {
        event_type,
        json,
        value,
    }))
}

struct DiagCommitGuard {
    store: DiagnosticsStore,
    key: (String, String),
    diag: NativeDiagnostics,
    committed: bool,
}

impl DiagCommitGuard {
    fn new(
        store: DiagnosticsStore,
        request_id: String,
        account_id: String,
        effort_req: Option<String>,
    ) -> Self {
        Self {
            store,
            key: (request_id, account_id),
            diag: NativeDiagnostics {
                effort_req,
                ..NativeDiagnostics::default()
            },
            committed: false,
        }
    }

    fn commit(&mut self) {
        if self.committed {
            return;
        }
        self.committed = true;
        let mut map = self.store.lock();
        if map.len() >= MAX_DIAG_ENTRIES {
            let cutoff = Instant::now()
                .checked_sub(Duration::from_secs(300))
                .unwrap_or_else(Instant::now);
            map.retain(|_, (_, ts)| *ts >= cutoff);
            // 若 TTL 清理后仍超硬上限，按最老时间戳强制驱逐（H3 修复）
            while map.len() >= MAX_DIAG_ENTRIES {
                let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, (_, ts))| *ts)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                map.remove(&oldest);
            }
        }
        map.insert(self.key.clone(), (self.diag.clone(), Instant::now()));
    }
}

impl Drop for DiagCommitGuard {
    fn drop(&mut self) {
        self.commit();
    }
}

/// 上游 `subscription_sharing_usage_limit_exceeded` 不携带 `resets_at` 时的默认 `QuotaWindow` 探测冷却秒数（15 分钟）。
/// ChatGPT Plus/Pro 5h 滚动窗口可能在几分钟到数小时内恢复：不能按无 `resets_at` 永久禁号，也不能走毫秒级节流反复撞库，
/// 15 分钟自动转入单飞 `probation` 探测既保护号池又能自动恢复。
pub const SUBSCRIPTION_SHARING_LIMIT_FALLBACK_COOLDOWN_SECS: i64 = 900;

/// HTTP 200 SSE 建流前对纯生命周期前置事件（`response.created` / `response.in_progress` / `response.queued`）
/// 的最大预缓冲时长与最大帧数。实测 R5 `SEQ 104` 5h 额度耗尽错误在 `response.created` 后 ~216ms 到达：
/// 预缓冲可让 `chat_native()` 在向下游提交 200 响应头之前返回 `Err(QuotaExhausted, NotSubmitted)`，
/// 触发 worker 自动切换健康 Kilo 账号；同时 5s 上限确保大上下文慢首字请求不会卡住 TTFB。
const PREBUFFER_TIMEOUT: Duration = Duration::from_secs(5);
const PREBUFFER_MAX_EVENTS: usize = 8;

fn is_prebuffer_lifecycle_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "response.created" | "response.in_progress" | "response.queued"
    )
}

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 将上游 200 HTTP SSE 响应以“早段生命周期预缓冲”方式打开为 `NativeStream`。
/// 若上游在发出任何实际内容/思考/工具事件前即返回 `event: error` / `response.failed`
/// （例如 R5 实测 ChatGPT 5h 额度耗尽 `subscription_sharing_usage_limit_exceeded`），
/// 本函数直接返回 `Err(UpstreamError)`，供 worker 层在未向下游提交 HTTP 200 响应头之前透明切号。
#[allow(clippy::too_many_arguments)]
pub async fn open_native_stream(
    resp: HttpResponse,
    account_id: String,
    request_id: String,
    request_key: String,
    effort_req: Option<String>,
    enforce_byok_zero_cost: bool,
    epochs: GuardEpochs,
    guard: Arc<ProtocolGuard>,
    diagnostics: DiagnosticsStore,
) -> Result<NativeStream, UpstreamError> {
    open_native_stream_with_bridge(
        resp,
        account_id,
        request_id,
        request_key,
        effort_req,
        enforce_byok_zero_cost,
        epochs,
        guard,
        diagnostics,
        CodexToolBridge::default(),
    )
    .await
}

/// 打开 Kilo 上游 200 SSE 流并按需挂载 Codex CLI / Desktop 双向工具出站反向适配器。
#[allow(clippy::too_many_arguments)]
pub async fn open_native_stream_with_bridge(
    resp: HttpResponse,
    account_id: String,
    request_id: String,
    request_key: String,
    effort_req: Option<String>,
    enforce_byok_zero_cost: bool,
    epochs: GuardEpochs,
    guard: Arc<ProtocolGuard>,
    diagnostics: DiagnosticsStore,
    codex_bridge: CodexToolBridge,
) -> Result<NativeStream, UpstreamError> {
    open_native_stream_with_timeout(
        resp,
        account_id,
        request_id,
        request_key,
        effort_req,
        enforce_byok_zero_cost,
        epochs,
        guard,
        diagnostics,
        PREBUFFER_TIMEOUT,
        codex_bridge,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn open_native_stream_with_timeout(
    resp: HttpResponse,
    account_id: String,
    request_id: String,
    request_key: String,
    effort_req: Option<String>,
    enforce_byok_zero_cost: bool,
    epochs: GuardEpochs,
    guard: Arc<ProtocolGuard>,
    diagnostics: DiagnosticsStore,
    prebuffer_timeout: Duration,
    codex_bridge: CodexToolBridge,
) -> Result<NativeStream, UpstreamError> {
    let downstream_headers = sanitize_downstream_headers(&resp.headers);
    let mut body = resp.body;
    let started_at = Instant::now();
    let mut diag_guard =
        DiagCommitGuard::new(diagnostics, request_id, account_id.clone(), effort_req);

    let mut decoder = SseDecoder::default();
    let mut codex_adapter = CodexStreamAdapter::new(codex_bridge);
    let mut saw_terminal = false;
    let mut produced_output = false;
    let mut reasoning_items_seen: u32 = 0;
    let mut buffered_items: Vec<NativeItem> = Vec::new();
    let mut lifecycle_count: usize = 0;
    let mut stream_eof = false;
    let mut prebuffer_deadline: Option<tokio::time::Instant> = None;

    'prebuffer: loop {
        let next_chunk = if let Some(deadline) = prebuffer_deadline {
            match tokio::time::timeout_at(deadline, body.next()).await {
                Ok(item) => item,
                Err(_) => break 'prebuffer,
            }
        } else {
            body.next().await
        };

        let Some(chunk_res) = next_chunk else {
            stream_eof = true;
            break 'prebuffer;
        };
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                let err = map_stream_transport_error(e, produced_output);
                diag_guard.commit();
                return Err(err);
            }
        };
        let events = match decoder.push(&chunk) {
            Ok(evs) => evs,
            Err(msg) => {
                diag_guard.commit();
                return Err(UpstreamError::new(UpstreamErrorKind::ServerError, msg)
                    .with_delivery(RequestDelivery::Submitted));
            }
        };

        let mut commit_now = false;
        for ev in events {
            guard.record_unknown_sse(&ev.event_type);
            let is_lifecycle = is_prebuffer_lifecycle_event(&ev.event_type);
            if is_lifecycle && prebuffer_deadline.is_none() {
                prebuffer_deadline = Some(tokio::time::Instant::now() + prebuffer_timeout);
            }
            match handle_sse_event(
                &ev,
                &account_id,
                &request_key,
                enforce_byok_zero_cost,
                epochs,
                &guard,
                &mut diag_guard.diag,
                &mut produced_output,
                &mut reasoning_items_seen,
                &mut saw_terminal,
                started_at,
            ) {
                EventAction::YieldFrame => {
                    for out_ev in codex_adapter.adapt_event(ev) {
                        buffered_items.push(NativeItem::Frame(out_ev.to_wire_bytes()));
                    }
                    if is_lifecycle {
                        lifecycle_count += 1;
                        if lifecycle_count >= PREBUFFER_MAX_EVENTS {
                            commit_now = true;
                        }
                    } else {
                        commit_now = true;
                    }
                }
                EventAction::YieldFrameAndUsage(usage) => {
                    for out_ev in codex_adapter.adapt_event(ev) {
                        buffered_items.push(NativeItem::Frame(out_ev.to_wire_bytes()));
                    }
                    buffered_items.push(NativeItem::Usage(usage));
                    commit_now = true;
                }
                EventAction::Fail(err) => {
                    diag_guard.commit();
                    return Err(err);
                }
            }
        }
        if commit_now {
            break 'prebuffer;
        }
    }

    if stream_eof {
        match decoder.finish() {
            Ok(tail_events) => {
                for ev in tail_events {
                    guard.record_unknown_sse(&ev.event_type);
                    match handle_sse_event(
                        &ev,
                        &account_id,
                        &request_key,
                        enforce_byok_zero_cost,
                        epochs,
                        &guard,
                        &mut diag_guard.diag,
                        &mut produced_output,
                        &mut reasoning_items_seen,
                        &mut saw_terminal,
                        started_at,
                    ) {
                        EventAction::YieldFrame => {
                            for out_ev in codex_adapter.adapt_event(ev) {
                                buffered_items.push(NativeItem::Frame(out_ev.to_wire_bytes()));
                            }
                        }
                        EventAction::YieldFrameAndUsage(usage) => {
                            for out_ev in codex_adapter.adapt_event(ev) {
                                buffered_items.push(NativeItem::Frame(out_ev.to_wire_bytes()));
                            }
                            buffered_items.push(NativeItem::Usage(usage));
                        }
                        EventAction::Fail(err) => {
                            diag_guard.commit();
                            return Err(err);
                        }
                    }
                }
            }
            Err(msg) => {
                diag_guard.commit();
                return Err(UpstreamError::new(UpstreamErrorKind::ServerError, msg)
                    .with_delivery(RequestDelivery::Submitted));
            }
        }
        if !saw_terminal {
            diag_guard.commit();
            return Err(UpstreamError::new(
                UpstreamErrorKind::ServerError,
                "Kilo 上游 SSE 流在 response.completed 前提前断开 (UpstreamCut)",
            )
            .with_delivery(if produced_output {
                RequestDelivery::Submitted
            } else {
                RequestDelivery::Unknown
            }));
        }
    }

    Ok(Box::pin(async_stream::stream! {
        let mut diag_guard = diag_guard;
        yield Ok(NativeItem::ResponseHeaders(downstream_headers));
        for item in buffered_items {
            yield Ok(item);
        }
        if stream_eof {
            diag_guard.commit();
            return;
        }

        while let Some(chunk_res) = body.next().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    let err = map_stream_transport_error(e, produced_output);
                    yield Err(err);
                    return;
                }
            };

            let events = match decoder.push(&chunk) {
                Ok(evs) => evs,
                Err(msg) => {
                    yield Err(
                        UpstreamError::new(UpstreamErrorKind::ServerError, msg)
                            .with_delivery(RequestDelivery::Submitted),
                    );
                    return;
                }
            };

            for ev in events {
                guard.record_unknown_sse(&ev.event_type);
                match handle_sse_event(
                    &ev,
                    &account_id,
                    &request_key,
                    enforce_byok_zero_cost,
                    epochs,
                    &guard,
                    &mut diag_guard.diag,
                    &mut produced_output,
                    &mut reasoning_items_seen,
                    &mut saw_terminal,
                    started_at,
                ) {
                    EventAction::YieldFrame => {
                        for out_ev in codex_adapter.adapt_event(ev) {
                            yield Ok(NativeItem::Frame(out_ev.to_wire_bytes()));
                        }
                    }
                    EventAction::YieldFrameAndUsage(usage) => {
                        for out_ev in codex_adapter.adapt_event(ev) {
                            yield Ok(NativeItem::Frame(out_ev.to_wire_bytes()));
                        }
                        yield Ok(NativeItem::Usage(usage));
                    }
                    EventAction::Fail(err) => {
                        yield Err(err);
                        return;
                    }
                }
            }
        }

        match decoder.finish() {
            Ok(tail_events) => {
                for ev in tail_events {
                    guard.record_unknown_sse(&ev.event_type);
                    match handle_sse_event(
                        &ev,
                        &account_id,
                        &request_key,
                        enforce_byok_zero_cost,
                        epochs,
                        &guard,
                        &mut diag_guard.diag,
                        &mut produced_output,
                        &mut reasoning_items_seen,
                        &mut saw_terminal,
                        started_at,
                    ) {
                        EventAction::YieldFrame => {
                            for out_ev in codex_adapter.adapt_event(ev) {
                                yield Ok(NativeItem::Frame(out_ev.to_wire_bytes()));
                            }
                        }
                        EventAction::YieldFrameAndUsage(usage) => {
                            for out_ev in codex_adapter.adapt_event(ev) {
                                yield Ok(NativeItem::Frame(out_ev.to_wire_bytes()));
                            }
                            yield Ok(NativeItem::Usage(usage));
                        }
                        EventAction::Fail(err) => {
                            yield Err(err);
                            return;
                        }
                    }
                }
            }
            Err(msg) => {
                yield Err(
                    UpstreamError::new(UpstreamErrorKind::ServerError, msg)
                        .with_delivery(RequestDelivery::Submitted),
                );
                return;
            }
        }

        if !saw_terminal {
            yield Err(
                UpstreamError::new(
                    UpstreamErrorKind::ServerError,
                    "Kilo 上游 SSE 流在 response.completed 前提前断开 (UpstreamCut)",
                )
                .with_delivery(RequestDelivery::Submitted),
            );
            return;
        }
        diag_guard.commit();
    }))
}

/// 将上游 200 HTTP SSE 响应包装为 `NativeStream`（无预缓冲直通版，供既有流式单测复用）。
#[allow(clippy::too_many_arguments)]
pub fn into_native_stream(
    resp: HttpResponse,
    account_id: String,
    request_id: String,
    request_key: String,
    effort_req: Option<String>,
    enforce_byok_zero_cost: bool,
    epochs: GuardEpochs,
    guard: Arc<ProtocolGuard>,
    diagnostics: DiagnosticsStore,
) -> NativeStream {
    let downstream_headers = sanitize_downstream_headers(&resp.headers);
    let mut body = resp.body;
    let started_at = Instant::now();

    Box::pin(async_stream::stream! {
        let mut diag_guard = DiagCommitGuard::new(diagnostics, request_id, account_id.clone(), effort_req);
        yield Ok(NativeItem::ResponseHeaders(downstream_headers));

        let mut decoder = SseDecoder::default();
        let mut codex_adapter = CodexStreamAdapter::default();
        let mut saw_terminal = false;
        let mut produced_output = false;
        let mut reasoning_items_seen: u32 = 0;

        while let Some(chunk_res) = body.next().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    let err = map_stream_transport_error(e, produced_output);
                    yield Err(err);
                    return;
                }
            };

            let events = match decoder.push(&chunk) {
                Ok(evs) => evs,
                Err(msg) => {
                    yield Err(
                        UpstreamError::new(UpstreamErrorKind::ServerError, msg)
                            .with_delivery(RequestDelivery::Submitted),
                    );
                    return;
                }
            };

            for ev in events {
                guard.record_unknown_sse(&ev.event_type);
                match handle_sse_event(
                    &ev,
                    &account_id,
                    &request_key,
                    enforce_byok_zero_cost,
                    epochs,
                    &guard,
                    &mut diag_guard.diag,
                    &mut produced_output,
                    &mut reasoning_items_seen,
                    &mut saw_terminal,
                    started_at,
                ) {
                    EventAction::YieldFrame => {
                        for out_ev in codex_adapter.adapt_event(ev) {
                            yield Ok(NativeItem::Frame(out_ev.to_wire_bytes()));
                        }
                    }
                    EventAction::YieldFrameAndUsage(usage) => {
                        for out_ev in codex_adapter.adapt_event(ev) {
                            yield Ok(NativeItem::Frame(out_ev.to_wire_bytes()));
                        }
                        yield Ok(NativeItem::Usage(usage));
                    }
                    EventAction::Fail(err) => {
                        yield Err(err);
                        return;
                    }
                }
            }
        }

        match decoder.finish() {
            Ok(tail_events) => {
                for ev in tail_events {
                    guard.record_unknown_sse(&ev.event_type);
                    match handle_sse_event(
                        &ev,
                        &account_id,
                        &request_key,
                        enforce_byok_zero_cost,
                        epochs,
                        &guard,
                        &mut diag_guard.diag,
                        &mut produced_output,
                        &mut reasoning_items_seen,
                        &mut saw_terminal,
                        started_at,
                    ) {
                        EventAction::YieldFrame => {
                            for out_ev in codex_adapter.adapt_event(ev) {
                                yield Ok(NativeItem::Frame(out_ev.to_wire_bytes()));
                            }
                        }
                        EventAction::YieldFrameAndUsage(usage) => {
                            for out_ev in codex_adapter.adapt_event(ev) {
                                yield Ok(NativeItem::Frame(out_ev.to_wire_bytes()));
                            }
                            yield Ok(NativeItem::Usage(usage));
                        }
                        EventAction::Fail(err) => {
                            yield Err(err);
                            return;
                        }
                    }
                }
            }
            Err(msg) => {
                yield Err(
                    UpstreamError::new(UpstreamErrorKind::ServerError, msg)
                        .with_delivery(RequestDelivery::Submitted),
                );
                return;
            }
        }

        if !saw_terminal {
            yield Err(
                UpstreamError::new(
                    UpstreamErrorKind::ServerError,
                    "Kilo 上游 SSE 流在 response.completed 前提前断开 (UpstreamCut)",
                )
                .with_delivery(RequestDelivery::Submitted),
            );
            return;
        }
        diag_guard.commit();
    })
}

enum EventAction {
    YieldFrame,
    YieldFrameAndUsage(ChatUsage),
    Fail(UpstreamError),
}

fn parse_cost_f64(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_sse_event(
    ev: &ParsedSseEvent,
    account_id: &str,
    request_key: &str,
    enforce_byok_zero_cost: bool,
    epochs: GuardEpochs,
    guard: &ProtocolGuard,
    diag: &mut NativeDiagnostics,
    produced_output: &mut bool,
    reasoning_items_seen: &mut u32,
    saw_terminal: &mut bool,
    started_at: Instant,
) -> EventAction {
    let val = &ev.value;

    match ev.event_type.as_str() {
        "response.output_text.delta"
        | "response.output_text.done"
        | "response.function_call_arguments.delta"
        | "response.function_call_arguments.done" => {
            *produced_output = true;
            EventAction::YieldFrame
        }
        "response.output_item.added" | "response.output_item.done" => {
            if let Some(item) = val.get("item") {
                match item.get("type").and_then(Value::as_str) {
                    Some("reasoning") if ev.event_type == "response.output_item.done" => {
                        *reasoning_items_seen = reasoning_items_seen.saturating_add(1);
                    }
                    Some("message" | "function_call") => {
                        *produced_output = true;
                    }
                    Some("refusal") if diag.refusal_reason.is_none() => {
                        diag.refusal_reason = Some("model_refusal".to_owned());
                    }
                    _ => {}
                }
            }
            EventAction::YieldFrame
        }
        "response.refusal.delta" | "response.refusal.done" => {
            if diag.refusal_reason.is_none() {
                diag.refusal_reason = Some("model_refusal".to_owned());
            }
            EventAction::YieldFrame
        }
        "response.completed" | "response.incomplete" => {
            let is_completed = ev.event_type == "response.completed";
            *saw_terminal = true;
            diag.observed_terminal = true;

            let resp_obj = val.get("response").unwrap_or(&Value::Null);
            if let Some(st) = resp_obj.get("service_tier").and_then(Value::as_str) {
                diag.service_tier = Some(st.to_owned());
            }
            if let Some(eff) = resp_obj
                .get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str)
            {
                diag.effort_resp = Some(eff.to_owned());
            }
            if let Some(reason) = resp_obj
                .get("incomplete_details")
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str)
            {
                diag.incomplete_reason = Some(reason.to_owned());
                if reason == "content_filter" && diag.refusal_reason.is_none() {
                    diag.refusal_reason = Some("content_filter".to_owned());
                }
            }
            if diag.refusal_reason.is_none() {
                if let Some(outputs) = resp_obj.get("output").and_then(Value::as_array) {
                    for item in outputs {
                        if let Some(contents) = item.get("content").and_then(Value::as_array) {
                            if contents.iter().any(|c| {
                                c.get("type").and_then(Value::as_str) == Some("refusal")
                            }) {
                                diag.refusal_reason = Some("model_refusal".to_owned());
                                break;
                            }
                        }
                    }
                }
            }

            let usage_obj = resp_obj.get("usage").and_then(Value::as_object);
            // 仅对 response.completed 校验 usage 畸形（response.incomplete 可能合法省略 usage），
            // 且走 10 分钟滑窗多号+多请求确认，防止单号异常瞬间锁死全池（C3 修复）。
            let malformed_usage = is_completed
                && *produced_output
                && match usage_obj {
                    None => true,
                    Some(m) => m.is_empty(),
                };
            if malformed_usage {
                match guard.observe_lane_drift_if_epoch(
                    account_id,
                    request_key,
                    "completed_usage_malformed",
                    "response.usage",
                    RequestDelivery::Submitted,
                    Some(epochs),
                ) {
                    DriftInspection::Tripped(err) => return EventAction::Fail(*err),
                    DriftInspection::BelowThreshold | DriftInspection::None => {
                        let _ = guard.block_account_if_epoch(
                            account_id,
                            "completed_usage_malformed",
                            "response.usage",
                            RequestDelivery::Submitted,
                            Some(epochs),
                        );
                        return EventAction::Fail(
                            UpstreamError::new(
                                UpstreamErrorKind::ServerError,
                                "Kilo response.completed 缺失有效 usage（已隔离单号并计入滑窗）",
                            )
                            .with_delivery(RequestDelivery::Submitted),
                        );
                    }
                }
            }

            let mut chat_usage = ChatUsage::default();
            if let Some(u) = usage_obj {
                // BYOK 订阅防误扣费护栏（C4 修复）：
                // - 同时支持数值与数字字符串 `"cost": "0.12"`；
                // - 严格要求 `is_byok == Some(true)`（`false` 或 `None` 均隔离）；
                // - 带代际校验，避免迟到旧流重锁已救回账号。
                if enforce_byok_zero_cost {
                    let is_byok = u.get("is_byok").and_then(Value::as_bool);
                    let cost = parse_cost_f64(u.get("cost"));
                    let out_tokens = u
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let had_any_output =
                        *produced_output || *reasoning_items_seen > 0 || out_tokens > 0;
                    if cost.is_some_and(|c| c > 0.0) {
                        let _ = guard.block_account_if_epoch(
                            account_id,
                            "byok_nonzero_cost",
                            "usage.cost",
                            RequestDelivery::Submitted,
                            Some(epochs),
                        );
                        tracing::error!(
                            account = %account_id,
                            cost = ?cost,
                            "CRITICAL: Kilo terminal usage.cost>0 on BYOK account; account isolated immediately"
                        );
                    } else if is_byok == Some(false) {
                        // 明确返回 is_byok=false：不论 response.completed 还是 response.incomplete、不论输出形态，无条件立即隔离单号！
                        let _ = guard.block_account_if_epoch(
                            account_id,
                            "byok_not_active",
                            "usage.is_byok",
                            RequestDelivery::Submitted,
                            Some(epochs),
                        );
                        tracing::error!(
                            account = %account_id,
                            event = %ev.event_type,
                            "CRITICAL: Kilo terminal usage.is_byok=false on BYOK account; account isolated immediately"
                        );
                    } else if is_byok.is_none() && had_any_output {
                        let _ = guard.block_account_if_epoch(
                            account_id,
                            "byok_flag_missing",
                            "usage.is_byok",
                            RequestDelivery::Submitted,
                            Some(epochs),
                        );
                        tracing::error!(
                            account = %account_id,
                            event = %ev.event_type,
                            "CRITICAL: Kilo terminal usage.is_byok missing on BYOK account; account isolated immediately"
                        );
                    }
                }

                chat_usage.input_tokens = u
                    .get("input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                chat_usage.output_tokens = u
                    .get("output_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                chat_usage.cache_read_tokens = u
                    .get("input_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                // 真实缓存读取量与上游 cached_tokens 一致（防止 gw-store real_cost 按未缓存全价高估 4x-20x）。
                chat_usage.real_cache_read_tokens = chat_usage.cache_read_tokens;
                chat_usage.cache_creation_tokens = u
                    .get("input_tokens_details")
                    .and_then(|d| d.get("cache_write_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);

                let reasoning_tok = u
                    .get("output_tokens_details")
                    .and_then(|d| d.get("reasoning_tokens"))
                    .and_then(Value::as_u64);
                diag.reasoning_output_tokens = reasoning_tok;
                if diag
                    .effort_req
                    .as_deref()
                    .is_some_and(|e| matches!(e, "high" | "xhigh" | "max"))
                    && reasoning_tok == Some(0)
                    && *reasoning_items_seen == 0
                    && chat_usage.output_tokens > 0
                {
                    diag.is_zero_reasoning_collapse = true;
                }
                let elapsed = started_at.elapsed().as_secs_f64();
                if elapsed > 0.05 && chat_usage.output_tokens > 0 {
                    diag.tps = Some((chat_usage.output_tokens as f64) / elapsed);
                }
            }

            EventAction::YieldFrameAndUsage(chat_usage)
        }
        "response.failed" | "error" => {
            *saw_terminal = true;
            diag.observed_terminal = true;
            // 兼容嵌套 error / response.error 以及 OpenAI Responses 标准扁平 `{"type":"error","code":...,"message":...}`
            let err_obj = val
                .get("error")
                .filter(|v| v.is_object())
                .or_else(|| {
                    val.get("response")
                        .and_then(|r| r.get("error"))
                        .filter(|v| v.is_object())
                })
                .or_else(|| (ev.event_type == "error").then_some(val));
            let err_code_raw = err_obj
                .and_then(|e| {
                    e.get("code")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| {
                            e.get("type")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty() && *s != "error")
                        })
                })
                .unwrap_or("");
            let err_code = err_code_raw.trim().to_ascii_lowercase();
            let err_msg = err_obj
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("Kilo 上游流返回错误事件");
            let is_explicit_pre_gen_rejection = matches!(
                err_code.as_str(),
                "subscription_sharing_usage_limit_exceeded"
                    | "rate_limit_exceeded"
                    | "too_many_requests"
                    | "usage_limit_reached"
                    | "insufficient_quota"
                    | "billing_not_active"
                    | "deactivated_workspace"
                    | "authentication_error"
                    | "token_expired"
                    | "invalid_api_key"
                    | "model_not_found"
                    | "invalid_request_error"
                    | "context_length_exceeded"
                    | "invalid_image"
                    | "invalid_value"
                    | "missing_required_parameter"
                    | "content_policy_violation"
            );
            let delivery = if *produced_output {
                RequestDelivery::Submitted
            } else if is_explicit_pre_gen_rejection {
                RequestDelivery::NotSubmitted
            } else {
                RequestDelivery::Unknown
            };
            if is_enkrypt_guardrail_rejection(400, &ev.json)
                || err_code == "content_policy_violation"
            {
                diag.refusal_reason = Some("enkrypt_guardrail".to_owned());
                return EventAction::Fail(
                    UpstreamError::content_filtered("USAGE_POLICY", err_msg)
                        .with_delivery(delivery),
                );
            }
            let kind = match err_code.as_str() {
                // R5 实测（SEQ 104）：ChatGPT Plus/Pro 5h 订阅额度耗尽时，Kilo Gateway 经 HTTP 200 SSE
                // 在 response.created + response.in_progress 后发 `event: error`，
                // `error.type = "invalid_request_error"` + `error.code = "subscription_sharing_usage_limit_exceeded"`。
                // 必须按 QuotaExhausted（附带重置时刻或 15m 探测窗口）处理，触发 QuotaWindow 冷却与透明切号，绝不误判 400！
                "subscription_sharing_usage_limit_exceeded" | "usage_limit_reached" => {
                    UpstreamErrorKind::QuotaExhausted
                }
                "rate_limit_exceeded" | "too_many_requests" => UpstreamErrorKind::RateLimited,
                "server_is_overloaded" | "overloaded" | "service_unavailable_error" => {
                    UpstreamErrorKind::Overloaded
                }
                "insufficient_quota" | "billing_not_active" | "deactivated_workspace" => {
                    UpstreamErrorKind::QuotaExhausted
                }
                "authentication_error" | "token_expired" | "invalid_api_key" => {
                    UpstreamErrorKind::TokenInvalid
                }
                "model_not_found" => UpstreamErrorKind::ModelNotAvailable,
                "invalid_request_error"
                | "context_length_exceeded"
                | "invalid_image"
                | "invalid_value"
                | "missing_required_parameter" => UpstreamErrorKind::BadRequest,
                _ => UpstreamErrorKind::ServerError,
            };
            let mut err = UpstreamError::new(
                kind,
                format!("Kilo SSE 错误: code={err_code} msg={err_msg}"),
            )
            .with_delivery(delivery);
            let explicit_resets_at = err_obj
                .and_then(|e| e.get("resets_at").or_else(|| e.get("reset_at")))
                .and_then(Value::as_i64)
                .filter(|&ts| ts > 0);
            let explicit_retry_secs = err_obj
                .and_then(|e| {
                    e.get("retry_after")
                        .or_else(|| e.get("resets_in_seconds"))
                        .and_then(Value::as_f64)
                })
                .filter(|s| s.is_finite() && *s > 0.0);
            if let Some(secs) = explicit_retry_secs {
                err.quota_retry_after = Some(Duration::from_secs((secs.ceil() as u64).min(3600)));
            }
            if matches!(
                err_code.as_str(),
                "subscription_sharing_usage_limit_exceeded" | "usage_limit_reached"
            ) {
                let reset_ts = explicit_resets_at
                    .or_else(|| {
                        explicit_retry_secs.map(|s| now_unix_secs() + (s.ceil() as i64).min(86_400))
                    })
                    .unwrap_or_else(|| {
                        now_unix_secs() + SUBSCRIPTION_SHARING_LIMIT_FALLBACK_COOLDOWN_SECS
                    });
                err = err.with_quota_resets_at(reset_ts);
            }
            EventAction::Fail(err)
        }
        _ => EventAction::YieldFrame,
    }
}

fn map_stream_transport_error(err: TransportError, produced_output: bool) -> UpstreamError {
    let delivery = if produced_output {
        RequestDelivery::Submitted
    } else {
        RequestDelivery::Unknown
    };
    UpstreamError::network(format!("读取 Kilo 上游流失败: {err}")).with_delivery(delivery)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_event(event_type: &str, value: Value) -> ParsedSseEvent {
        ParsedSseEvent {
            event_type: event_type.to_owned(),
            json: value.to_string(),
            value,
        }
    }

    #[test]
    fn sanitize_downstream_headers_strips_vercel_cookies_and_internal_headers() {
        let raw = vec![
            ("Set-Cookie".to_owned(), "_vcrr_deadbeef=1; HttpOnly".to_owned()),
            ("X-Vercel-Id".to_owned(), "iad1::123".to_owned()),
            ("CF-Ray".to_owned(), "abc-FRA".to_owned()),
            ("X-Kilo-Resolved-Model".to_owned(), "openai/gpt-6.3-astra".to_owned()),
            ("Content-Type".to_owned(), "text/event-stream".to_owned()),
            ("X-Request-Id".to_owned(), "req_123".to_owned()),
        ];
        let clean = sanitize_downstream_headers(&raw);
        let keys: Vec<&str> = clean.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, vec!["content-type", "x-request-id"]);
    }

    #[test]
    fn completed_usage_extracts_tokens_and_isolates_account_on_byok_false_string_cost_or_missing_flag() {
        let guard = ProtocolGuard::new("Kilo-Code/7.9.0", false);
        let mut diag = NativeDiagnostics {
            effort_req: Some("max".to_owned()),
            ..Default::default()
        };
        let mut produced = true;
        let mut reasoning_seen = 2;
        let mut terminal = false;
        let start = Instant::now();

        let ep_ok = guard.capture_epochs("acct-ok");
        let ok_ev = mk_event(
            "response.completed",
            serde_json::json!({
                "type": "response.completed",
                "response": {
                    "model": "openai/gpt-6.3-astra",
                    "service_tier": "default",
                    "reasoning": {"effort": "max", "summary": "detailed", "mode": "standard"},
                    "usage": {
                        "input_tokens": 13393,
                        "input_tokens_details": {"cached_tokens": 13100, "cache_write_tokens": 290},
                        "output_tokens": 727,
                        "output_tokens_details": {"reasoning_tokens": 579},
                        "total_tokens": 14120,
                        "cost": 0,
                        "is_byok": true
                    }
                }
            }),
        );
        let act = handle_sse_event(
            &ok_ev,
            "acct-ok",
            "req-ok",
            true,
            ep_ok,
            &guard,
            &mut diag,
            &mut produced,
            &mut reasoning_seen,
            &mut terminal,
            start,
        );
        match act {
            EventAction::YieldFrameAndUsage(u) => {
                assert_eq!(u.input_tokens, 13393);
                assert_eq!(u.output_tokens, 727);
                assert_eq!(u.cache_read_tokens, 13100);
                assert_eq!(u.cache_creation_tokens, 290);
            }
            _ => panic!("应返回 Frame + Usage"),
        }
        assert!(!guard.is_account_blocked("acct-ok"));

        // String cost "0.12" isolates acct-str-cost
        let ep_str = guard.capture_epochs("acct-str-cost");
        let str_cost_ev = mk_event(
            "response.completed",
            serde_json::json!({
                "type": "response.completed",
                "response": {
                    "usage": {"input_tokens": 100, "output_tokens": 20, "cost": "0.12", "is_byok": true}
                }
            }),
        );
        let _ = handle_sse_event(
            &str_cost_ev,
            "acct-str-cost",
            "req-s",
            true,
            ep_str,
            &guard,
            &mut diag,
            &mut produced,
            &mut reasoning_seen,
            &mut terminal,
            start,
        );
        assert!(guard.is_account_blocked("acct-str-cost"));

        // Missing is_byok isolates acct-missing
        let ep_m = guard.capture_epochs("acct-missing");
        let missing_ev = mk_event(
            "response.completed",
            serde_json::json!({
                "type": "response.completed",
                "response": {
                    "usage": {"input_tokens": 100, "output_tokens": 20, "cost": 0}
                }
            }),
        );
        let _ = handle_sse_event(
            &missing_ev,
            "acct-missing",
            "req-m",
            true,
            ep_m,
            &guard,
            &mut diag,
            &mut produced,
            &mut reasoning_seen,
            &mut terminal,
            start,
        );
        assert!(guard.is_account_blocked("acct-missing"));
        assert!(!guard.is_tripped());
    }

    #[test]
    fn empty_completed_usage_requires_two_accounts_to_trip_lane_and_incomplete_does_not_trip() {
        let guard = ProtocolGuard::new("Kilo-Code/7.9.0", false);
        let mut diag = NativeDiagnostics::default();
        let mut produced = true;
        let mut reasoning_seen = 0;
        let mut terminal = false;

        // response.incomplete without usage does NOT trip guard
        let inc_ev = mk_event(
            "response.incomplete",
            serde_json::json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}),
        );
        let act_inc = handle_sse_event(
            &inc_ev,
            "acct-0",
            "req-0",
            true,
            guard.capture_epochs("acct-0"),
            &guard,
            &mut diag,
            &mut produced,
            &mut reasoning_seen,
            &mut terminal,
            Instant::now(),
        );
        assert!(matches!(act_inc, EventAction::YieldFrameAndUsage(_)));
        assert!(!guard.is_tripped());

        // 1st account empty usage -> isolates acct-1 ONLY, does NOT lock lane
        let bad_ev = mk_event(
            "response.completed",
            serde_json::json!({"type":"response.completed","response":{"usage":{}}}),
        );
        let act1 = handle_sse_event(
            &bad_ev,
            "acct-1",
            "req-1",
            true,
            guard.capture_epochs("acct-1"),
            &guard,
            &mut diag,
            &mut produced,
            &mut reasoning_seen,
            &mut terminal,
            Instant::now(),
        );
        assert!(matches!(act1, EventAction::Fail(e) if e.kind == UpstreamErrorKind::ServerError));
        assert!(guard.is_account_blocked("acct-1"));
        assert!(!guard.is_tripped());

        // 2nd distinct account + 2nd distinct request -> trips lane guard
        let act2 = handle_sse_event(
            &bad_ev,
            "acct-2",
            "req-2",
            true,
            guard.capture_epochs("acct-2"),
            &guard,
            &mut diag,
            &mut produced,
            &mut reasoning_seen,
            &mut terminal,
            Instant::now(),
        );
        assert!(matches!(act2, EventAction::Fail(e) if e.kind == UpstreamErrorKind::GuardBlocked));
        assert!(guard.is_tripped());
    }

    #[test]
    fn sse_decoder_ignores_non_json_ping_and_enforces_frame_cap() {
        let mut dec = SseDecoder::default();
        let evs = dec
            .push(b"event: ping\ndata: keepalive\n\nevent: keepalive\ndata: \n\nevent: response.created\ndata: {\"type\":\"response.created\"}\r\n\r\ndata: [DONE]\n\n")
            .unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].event_type, "response.created");

        let mut big = SseDecoder::default();
        let huge = vec![b'x'; MAX_SSE_EVENT_BYTES + 1];
        assert!(big.push(&huge).is_err());
    }

    #[test]
    fn sse_decoder_compacts_multiline_data_and_ignores_bare_empty_data_heartbeats() {
        let mut dec = SseDecoder::default();
        let evs = dec
            .push(b"data:\n\ndata:   \n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\ndata: \"delta\":\"ok\"}\r\n\n")
            .unwrap();
        assert_eq!(evs.len(), 1);
        let wire = String::from_utf8(evs[0].to_wire_bytes().to_vec()).unwrap();
        let data_lines: Vec<&str> = wire.lines().filter(|l| l.starts_with("data: ")).collect();
        assert_eq!(data_lines.len(), 1, "多行 data 必须压缩为单行合法 SSE 帧: {wire:?}");
        let parsed: Value = serde_json::from_str(data_lines[0].strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(parsed["delta"], "ok");
    }

    #[test]
    fn sse_error_parses_flat_and_type_only_and_byok_false_isolates_on_incomplete() {
        let guard = ProtocolGuard::new("Kilo-Code/7.9.0", false);
        let mut diag = NativeDiagnostics::default();
        let mut produced = false;
        let mut reasoning_seen = 0;
        let mut terminal = false;
        let start = Instant::now();

        // 1. response.incomplete + is_byok=false 无条件隔离单号（即使 produced=false, cost=0）
        let ep = guard.capture_epochs("acct-inc-leak");
        let inc_non_byok = mk_event(
            "response.incomplete",
            serde_json::json!({
                "type": "response.incomplete",
                "response": {
                    "usage": {"input_tokens": 100, "output_tokens": 50, "cost": 0, "is_byok": false}
                }
            }),
        );
        let _ = handle_sse_event(
            &inc_non_byok,
            "acct-inc-leak",
            "req-inc",
            true,
            ep,
            &guard,
            &mut diag,
            &mut produced,
            &mut reasoning_seen,
            &mut terminal,
            start,
        );
        assert!(guard.is_account_blocked("acct-inc-leak"));
        assert!(!guard.drain_block_notifications().is_empty());

        // 2. 扁平 OpenAI error 事件 `{"type":"error","code":"rate_limit_exceeded","message":"slow","retry_after":12}`
        let flat_err = mk_event(
            "error",
            serde_json::json!({"type": "error", "code": "rate_limit_exceeded", "message": "slow", "retry_after": 12}),
        );
        match handle_sse_event(
            &flat_err,
            "acct-2",
            "req-e1",
            true,
            guard.capture_epochs("acct-2"),
            &guard,
            &mut diag,
            &mut produced,
            &mut reasoning_seen,
            &mut terminal,
            start,
        ) {
            EventAction::Fail(e) => {
                assert_eq!(e.kind, UpstreamErrorKind::RateLimited);
                assert_eq!(e.quota_retry_after, Some(Duration::from_secs(12)));
            }
            _ => panic!("扁平 error 必须解析为 RateLimited"),
        }

        // 3. 仅含 error.type 无 code 的客户端错误（如 invalid_request_error / model_not_found）
        let type_only = mk_event(
            "response.failed",
            serde_json::json!({"type": "response.failed", "response": {"error": {"type": "invalid_request_error", "message": "bad param"}}}),
        );
        match handle_sse_event(
            &type_only,
            "acct-2",
            "req-e2",
            true,
            guard.capture_epochs("acct-2"),
            &guard,
            &mut diag,
            &mut produced,
            &mut reasoning_seen,
            &mut terminal,
            start,
        ) {
            EventAction::Fail(e) => {
                assert_eq!(e.kind, UpstreamErrorKind::BadRequest);
                assert_eq!(e.delivery, RequestDelivery::NotSubmitted);
            }
            _ => panic!("error.type=invalid_request_error 必须映射为 BadRequest"),
        }
    }

    #[tokio::test]
    async fn open_native_stream_prebuffers_live_r5_subscription_sharing_limit_and_fails_over() {
        use crate::transport::HttpResponse;
        use bytes::Bytes;

        // 严格复现 R5 实测 SEQ 104：HTTP 200 text/event-stream，先发 response.created + response.in_progress，
        // 随后发 event: error（error.type=invalid_request_error, error.code=subscription_sharing_usage_limit_exceeded）。
        let chunks: Vec<Result<Bytes, TransportError>> = vec![
            Ok(Bytes::from_static(
                b"event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"r1\",\"status\":\"in_progress\"}}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: response.in_progress\ndata: {\"type\":\"response.in_progress\",\"sequence_number\":1,\"response\":{\"id\":\"r1\",\"status\":\"in_progress\"}}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: error\ndata: {\"type\":\"error\",\"sequence_number\":2,\"error\":{\"message\":\"The ChatGPT user has reached their Subscription Sharing usage limit. Ask the user to try again after their usage limit resets or use an API key instead.\",\"type\":\"invalid_request_error\",\"param\":null,\"code\":\"subscription_sharing_usage_limit_exceeded\"}}\n\n",
            )),
        ];
        let resp = HttpResponse::from_test_parts(
            200,
            vec![("Content-Type".into(), "text/event-stream".into())],
            Box::pin(futures::stream::iter(chunks)),
        );
        let guard = Arc::new(ProtocolGuard::new("kilo/7.9.0", true));
        let diagnostics: DiagnosticsStore = Default::default();
        let epochs = guard.capture_epochs("kilo-plus-1");
        let before = now_unix_secs();
        let res = open_native_stream_with_timeout(
            resp,
            "kilo-plus-1".into(),
            "req-r5".into(),
            "key-r5".into(),
            Some("medium".into()),
            true,
            epochs,
            guard,
            diagnostics,
            Duration::from_secs(2),
            CodexToolBridge::default(),
        )
        .await;
        let err = match res {
            Ok(_) => panic!("R5 5h 限额必须在建流阶段提前返回 Err 以触发透明切号"),
            Err(e) => e,
        };
        assert_eq!(err.kind, UpstreamErrorKind::QuotaExhausted);
        assert_eq!(
            err.delivery,
            RequestDelivery::NotSubmitted,
            "前生成阶段限额拒绝必须是 NotSubmitted 才允许 worker 切号"
        );
        let reset_at = err
            .quota_resets_at
            .expect("无 resets_at 时必须附带 15m QuotaWindow 探测冷却");
        assert!(reset_at >= before + SUBSCRIPTION_SHARING_LIMIT_FALLBACK_COOLDOWN_SECS - 2);
        assert!(reset_at <= before + SUBSCRIPTION_SHARING_LIMIT_FALLBACK_COOLDOWN_SECS + 10);
    }

    #[tokio::test]
    async fn open_native_stream_preserves_buffered_lifecycle_frames_on_healthy_and_slow_streams() {
        use crate::transport::HttpResponse;
        use bytes::Bytes;

        // 1. 健康流：response.created -> response.in_progress -> output_item.added -> response.completed 逐帧按序重放
        let healthy_chunks: Vec<Result<Bytes, TransportError>> = vec![
            Ok(Bytes::from_static(
                b"event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":0}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: response.in_progress\ndata: {\"type\":\"response.in_progress\",\"sequence_number\":1}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"sequence_number\":2,\"item\":{\"type\":\"message\"}}\n\n",
            )),
            Ok(Bytes::from_static(
                b"event: response.completed\ndata: {\"type\":\"response.completed\",\"sequence_number\":3,\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":2,\"is_byok\":true,\"cost\":0}}}\n\n",
            )),
        ];
        let resp = HttpResponse::from_test_parts(
            200,
            vec![("Content-Type".into(), "text/event-stream".into())],
            Box::pin(futures::stream::iter(healthy_chunks)),
        );
        let guard = Arc::new(ProtocolGuard::new("kilo/7.9.0", true));
        let diagnostics: DiagnosticsStore = Default::default();
        let epochs = guard.capture_epochs("kilo-ok");
        let mut stream = open_native_stream_with_timeout(
            resp,
            "kilo-ok".into(),
            "req-ok".into(),
            "key-ok".into(),
            None,
            true,
            epochs,
            Arc::clone(&guard),
            Arc::clone(&diagnostics),
            Duration::from_secs(2),
            CodexToolBridge::default(),
        )
        .await
        .expect("健康流必须建流成功");

        let mut saw_headers = false;
        let mut frames = Vec::new();
        let mut saw_usage = false;
        while let Some(item) = stream.next().await {
            match item.expect("健康流无错误") {
                NativeItem::ResponseHeaders(_) => saw_headers = true,
                NativeItem::Frame(b) => frames.push(String::from_utf8(b.to_vec()).unwrap()),
                NativeItem::Usage(_) => saw_usage = true,
            }
        }
        assert!(saw_headers);
        assert!(saw_usage);
        assert_eq!(frames.len(), 4);
        assert!(frames[0].contains("response.created"));
        assert!(frames[1].contains("response.in_progress"));
        assert!(frames[2].contains("response.output_item.added"));
        assert!(frames[3].contains("response.completed"));

        // 2. 慢首字流：response.created 后超过预缓冲超时 -> 立即提交并把后续帧完整流式透出
        let slow_body = async_stream::stream! {
            yield Ok(Bytes::from_static(
                b"event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":0}\n\n",
            ));
            tokio::time::sleep(Duration::from_millis(80)).await;
            yield Ok(Bytes::from_static(
                b"event: response.completed\ndata: {\"type\":\"response.completed\",\"sequence_number\":1,\"response\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":1,\"is_byok\":true,\"cost\":0}}}\n\n",
            ));
        };
        let slow_resp = HttpResponse::from_test_parts(
            200,
            vec![("Content-Type".into(), "text/event-stream".into())],
            Box::pin(slow_body),
        );
        let mut slow_stream = open_native_stream_with_timeout(
            slow_resp,
            "kilo-slow".into(),
            "req-slow".into(),
            "key-slow".into(),
            None,
            true,
            guard.capture_epochs("kilo-slow"),
            guard,
            diagnostics,
            Duration::from_millis(20),
            CodexToolBridge::default(),
        )
        .await
        .expect("慢首字流超时预缓冲后必须放行");
        let mut slow_frames = Vec::new();
        while let Some(item) = slow_stream.next().await {
            if let NativeItem::Frame(b) = item.expect("慢流无错误") {
                slow_frames.push(String::from_utf8(b.to_vec()).unwrap());
            }
        }
        assert_eq!(slow_frames.len(), 2);
        assert!(slow_frames[0].contains("response.created"));
        assert!(slow_frames[1].contains("response.completed"));
    }
}
