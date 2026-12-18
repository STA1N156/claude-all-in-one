//! Google Interactions SSE → Anthropic SSE 流式解析、`continuation_token` 断点续流与计费映射。
//!
//! 关键计费契约（已交叉核验 OpenCode v2.5.1 与 Pi 源码）：
//! - 上游 `total_input_tokens` **包含** `total_cached_tokens`；
//! - 上游 `total_output_tokens` **不包含** `total_thought_tokens`；
//! - 发生 `continuation_token` 多跳续流时：`input/cached` 取第 0 跳，`output + thought` 跨跳累加（饱和加法）；
//! - 吐给 CAIO 内部的 `StreamItem::Usage(ChatUsage)`：`input_tokens` 含缓存、`output_tokens = output + thought`；
//! - 吐给下游 `new-api` 的 Anthropic SSE `message_delta.usage`：`input_tokens = total_input - total_cached`（防重复计费）。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_stream::try_stream;
use futures::StreamExt;
use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use gw_core::provider::{ChatStream, ChatUsage, SseEvent, StreamItem};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::{
    classify_http_error_for_request, classify_stream_error, jitter_duration_25pct,
};
use crate::guard::{ProtocolGuard, SilentEmptyContext};
use crate::sig::{self, CachedCallSig, CallSigCache, CallSigScope, ThinkingDigest};
use crate::translate::inject_continuation_token;

const MAX_CONTINUATION_NO_PROGRESS: u32 = 3;
const MAX_CONTINUATION_HOPS: u32 = 32;
const MAX_RAW_BUF_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 256 * 1024;
const MAX_TOOL_CALL_ID_LEN: usize = 64;

fn random_hex_16() -> String {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("OS CSPRNG unavailable");
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// 校验并清洗上游 `step["id"]` 为 Anthropic / Dario 1P 兼容的 `[a-zA-Z0-9_-]{1,64}` 字符集（M6.2 / M9）：
/// - 原本即合法且长度 `<= 64` 时原样保留；
/// - 只要发生任意字符替换或截断，一律附加原始字符串的确定性 12 位 SHA-256 十六进制后缀，
///   彻底杜绝 `fc:a` / `fc/a` / `fc_a` 之间碰撞。
pub(crate) fn sanitize_tool_call_id(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return format!("toolu_{}", random_hex_16());
    };
    let valid_charset = s
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if valid_charset && s.len() <= MAX_TOOL_CALL_ID_LEN {
        return s.to_string();
    }
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let digest = Sha256::digest(s.as_bytes());
    let suffix = format!(
        "_{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    );
    let max_prefix = MAX_TOOL_CALL_ID_LEN - suffix.len();
    let mut prefix = if cleaned.trim_matches('_').is_empty() {
        "toolu".to_string()
    } else {
        cleaned
    };
    if prefix.len() > max_prefix {
        prefix.truncate(max_prefix);
    }
    prefix.push_str(&suffix);
    prefix
}

/// 保证同一流内发出的所有 `tool_use.id` 严格唯一（长度仍受 64 字节上限约束，M9）。
fn ensure_unique_call_id(base: String, used: &mut HashSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    for seq in 2u32.. {
        let suffix = format!("_{seq}");
        let max_prefix = MAX_TOOL_CALL_ID_LEN.saturating_sub(suffix.len());
        let mut candidate = base.clone();
        if candidate.len() > max_prefix {
            candidate.truncate(max_prefix);
        }
        candidate.push_str(&suffix);
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("u32 counter exhausted")
}

/// 追加一条 SSE `data:` 行到单缓冲 `data_buf`，在写入前严格校验总字节数上限 `max_bytes`。
fn push_sse_data_line(
    data_buf: &mut String,
    has_data_line: &mut bool,
    piece: &str,
    max_bytes: usize,
) -> Result<(), ()> {
    let sep = usize::from(*has_data_line);
    let next_len = data_buf
        .len()
        .saturating_add(sep)
        .saturating_add(piece.len());
    if next_len > max_bytes {
        return Err(());
    }
    if *has_data_line {
        data_buf.push('\n');
    }
    data_buf.push_str(piece);
    *has_data_line = true;
    Ok(())
}

/// 流式请求参数。
pub struct StreamParams {
    pub http: reqwest::Client,
    pub endpoint: String,
    pub access_token: String,
    pub user_agent: String,
    pub account_id: String,
    pub request_key: String,
    pub upstream_model: String,
    pub request_model: String,
    pub body: Value,
    /// 预序列化的保序 JSON 请求体（若为 `Some` 则原样发送，避免 `BTreeMap` 字典序重排）。
    pub body_json: Option<String>,
    pub emit_thinking: bool,
    pub sig_key: [u8; 32],
    pub tool_name_reverse: HashMap<String, String>,
    pub guard: Option<Arc<ProtocolGuard>>,
    pub call_sig_cache: Option<Arc<CallSigCache>>,
    pub call_sig_scope: Option<CallSigScope>,
    pub has_stop_sequences: bool,
    pub low_max_tokens: bool,
    pub request_timeout: Option<Duration>,
}

#[derive(Debug, Default, Clone)]
struct HopUsage {
    total_input: Option<u64>,
    total_cached: Option<u64>,
    total_output: Option<u64>,
    total_thought: Option<u64>,
}

impl HopUsage {
    fn from_value(v: &Value) -> Self {
        Self {
            total_input: v.get("total_input_tokens").and_then(Value::as_u64),
            total_cached: v.get("total_cached_tokens").and_then(Value::as_u64),
            total_output: v.get("total_output_tokens").and_then(Value::as_u64),
            total_thought: v.get("total_thought_tokens").and_then(Value::as_u64),
        }
    }

    fn merge_from(&mut self, newer: &Self) {
        if let Some(v) = newer.total_input {
            if v > 0 || self.total_input.is_none() {
                self.total_input = Some(v);
            }
        }
        if let Some(v) = newer.total_cached {
            if v > 0 || self.total_cached.is_none() {
                self.total_cached = Some(v);
            }
        }
        if let Some(v) = newer.total_output {
            if v > 0 || self.total_output.is_none() {
                self.total_output = Some(v);
            }
        }
        if let Some(v) = newer.total_thought {
            if v > 0 || self.total_thought.is_none() {
                self.total_thought = Some(v);
            }
        }
    }

    fn effective_input(&self) -> u64 {
        match (self.total_input, self.total_cached) {
            (Some(inp), _) if inp > 0 => inp,
            (_, Some(cached)) if cached > 0 => cached,
            (Some(inp), _) => inp,
            _ => 0,
        }
    }

    fn effective_cached(&self) -> u64 {
        let inp = self.effective_input();
        self.total_cached.unwrap_or(0).min(inp)
    }

    fn total_output_u64(&self) -> u64 {
        self.total_output.unwrap_or(0)
    }

    fn total_thought_u64(&self) -> u64 {
        self.total_thought.unwrap_or(0)
    }

    fn has_any(&self) -> bool {
        self.total_input.unwrap_or(0) > 0
            || self.total_cached.unwrap_or(0) > 0
            || self.total_output.unwrap_or(0) > 0
            || self.total_thought.unwrap_or(0) > 0
    }
}

/// 聚合多跳用量：input/cached 取首个有效输入 `> 0` 的跳（无则取首跳），
/// 并将 `total_cached` 夹紧到 `<= effective_input`；output + thought 跨跳使用饱和加法累加（L1）。
fn aggregate_usage_totals(hop_usages: &[HopUsage]) -> (u64, u64, u64) {
    let input_hop = hop_usages
        .iter()
        .find(|u| u.effective_input() > 0)
        .or_else(|| hop_usages.first());
    let total_input = input_hop.map(HopUsage::effective_input).unwrap_or(0);
    let total_cached = input_hop.map(HopUsage::effective_cached).unwrap_or(0);
    let total_output: u64 = hop_usages
        .iter()
        .map(|u| u.total_output_u64().saturating_add(u.total_thought_u64()))
        .fold(0u64, u64::saturating_add);
    (total_input, total_cached, total_output)
}

fn aggregate_chat_usage_if_any(hop_usages: &[HopUsage]) -> Option<ChatUsage> {
    if !hop_usages.iter().any(HopUsage::has_any) {
        return None;
    }
    let (total_input, total_cached, total_output) = aggregate_usage_totals(hop_usages);
    Some(ChatUsage {
        input_tokens: total_input,
        output_tokens: total_output,
        cache_read_tokens: total_cached,
        cache_creation_tokens: 0,
        real_cache_read_tokens: total_cached,
        metering_credit: 0.0,
    })
}

enum ActiveStepKind {
    Thought {
        block_index: Option<usize>,
        signature: Option<Arc<str>>,
        thinking_digest: ThinkingDigest,
    },
    ModelOutput {
        block_index: usize,
    },
    FunctionCall {
        block_index: usize,
        call_id: String,
        tool_name: String,
        signature: Option<Arc<str>>,
    },
}

fn drain_active_step_events(
    active_steps: &mut HashMap<i64, ActiveStepKind>,
    sig_key: &[u8; 32],
    call_sig_scope: &CallSigScope,
    call_sig_cache: Option<&CallSigCache>,
    last_thought_sig: &mut Option<Arc<str>>,
) -> Vec<StreamItem> {
    let mut leftover: Vec<(i64, ActiveStepKind)> = active_steps.drain().collect();
    leftover.sort_by_key(|(idx, _)| *idx);
    let mut out = Vec::new();
    for (_, step_kind) in leftover {
        out.extend(close_step_events(
            step_kind,
            sig_key,
            call_sig_scope,
            call_sig_cache,
            last_thought_sig,
        ));
    }
    out
}

/// 发起请求并返回一个把 Interactions SSE 转为 Anthropic SSE + `ChatUsage` 的 `ChatStream`。
pub async fn open_interactions_stream(params: StreamParams) -> Result<ChatStream, UpstreamError> {
    if let Some(g) = &params.guard {
        g.check_before_send()?;
    }
    let base_body_json = params
        .body_json
        .clone()
        .unwrap_or_else(|| serde_json::to_string(&params.body).unwrap_or_else(|_| "{}".into()));
    let effective_sig_scope = params.call_sig_scope.clone().unwrap_or_else(|| CallSigScope {
        account_id: params.account_id.clone(),
        upstream_model: params.upstream_model.clone(),
        ..Default::default()
    });

    let first_resp = send_with_transient_retry(
        &params.http,
        &params.endpoint,
        &params.access_token,
        &params.user_agent,
        &params.account_id,
        &params.request_key,
        &base_body_json,
        params.request_timeout,
        RequestDelivery::NotSubmitted,
        params.guard.as_deref(),
    )
    .await?;

    let stream = try_stream! {
        let mut current_resp = Some(first_resp);
        let mut message_started = false;
        let mut message_id = format!("msg_{}", random_hex_16());
        let mut next_block_idx: usize = 0;
        let mut emitted_content = false;
        let mut emitted_answer_content = false;
        let mut saw_thought_step = false;
        let mut saw_unknown_output_delta = false;
        let mut any_tool_use = false;
        let mut stop_reason = "end_turn".to_string();
        let mut last_thought_sig: Option<Arc<str>> = None;
        let mut used_call_ids: HashSet<String> = HashSet::new();

        let mut hop_usages: Vec<HopUsage> = Vec::new();
        let mut continuation_token: Option<String> = None;
        let mut reconnects_without_progress: u32 = 0;
        let mut total_hops: u32 = 0;

        loop {
            let resp = match current_resp.take() {
                Some(r) => r,
                None => {
                    let cont_json = match continuation_token.as_deref() {
                        Some(tok) => inject_continuation_token(&base_body_json, tok),
                        None => base_body_json.clone(),
                    };
                    match send_with_transient_retry(
                        &params.http,
                        &params.endpoint,
                        &params.access_token,
                        &params.user_agent,
                        &params.account_id,
                        &params.request_key,
                        &cont_json,
                        params.request_timeout,
                        RequestDelivery::Submitted,
                        params.guard.as_deref(),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                yield StreamItem::Usage(u);
                            }
                            Err(e)?;
                            unreachable!();
                        }
                    }
                }
            };

            // M1:reqwest 不再自动解压,按 content-encoding 手动增量解压后再进 SSE 解析。
            let mut byte_stream = crate::compression::decoded_bytes_stream(resp);
            let mut raw_buf: Vec<u8> = Vec::new();
            let mut raw_pos: usize = 0;
            // L2: 独立记录未闭合行已扫描到的偏移，防止按极小 chunk 分片到达的超长行重复回扫退化为 O(N^2)
            let mut scan_pos: usize = 0;
            let mut data_buf = String::new();
            let mut has_data_line = false;
            let mut first_line = true;

            let mut active_steps: HashMap<i64, ActiveStepKind> = HashMap::new();
            let mut open_tool_calls: HashSet<i64> = HashSet::new();
            let mut hop_usage = HopUsage::default();
            let mut hop_completed = false;
            let mut hop_status: Option<String> = None;
            let mut hop_progress = false;
            let mut hop_emitted_content = false;
            let mut token_changed_in_hop = false;
            let mut transport_err: Option<String> = None;

            let ensure_message_start = |started: &mut bool, msg_id: &str, model: &str| -> Option<StreamItem> {
                if *started {
                    return None;
                }
                *started = true;
                Some(StreamItem::Sse(SseEvent {
                    event: "message_start".into(),
                    data: json!({
                        "type": "message_start",
                        "message": {
                            "id": msg_id,
                            "type": "message",
                            "role": "assistant",
                            "content": [],
                            "model": model,
                            "stop_reason": null,
                            "stop_sequence": null,
                            "usage": {
                                "input_tokens": 0,
                                "output_tokens": 0,
                                "cache_creation_input_tokens": 0,
                                "cache_read_input_tokens": 0
                            }
                        }
                    }),
                }))
            };

            let mut eof = false;
            loop {
                if !eof {
                    match byte_stream.next().await {
                        Some(Ok(chunk)) => {
                            let pending_len = raw_buf.len().saturating_sub(raw_pos);
                            if pending_len.saturating_add(chunk.len()) > MAX_RAW_BUF_BYTES {
                                for ev_item in drain_active_step_events(
                                    &mut active_steps,
                                    &params.sig_key,
                                    &effective_sig_scope,
                                    params.call_sig_cache.as_deref(),
                                    &mut last_thought_sig,
                                ) {
                                    yield ev_item;
                                }
                                if hop_usage.has_any() {
                                    hop_usages.push(std::mem::take(&mut hop_usage));
                                }
                                if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                    yield StreamItem::Usage(u);
                                }
                                if next_block_idx > 0 {
                                    yield StreamItem::UpstreamCut;
                                }
                                Err(UpstreamError::new(
                                    UpstreamErrorKind::ServerError,
                                    "google-plan SSE 缓冲区超过 16 MiB 上限",
                                )
                                .with_delivery(RequestDelivery::Submitted))?;
                            }
                            raw_buf.extend_from_slice(&chunk);
                        }
                        Some(Err(e)) => {
                            transport_err = Some(e.to_string());
                            break;
                        }
                        None => {
                            eof = true;
                            if raw_pos < raw_buf.len() {
                                raw_buf.push(b'\n');
                            }
                        }
                    }
                }

                // 严格 O(N) 游标扫描行（L1 + L2）：仅搜索 scan_pos 之后新到达的字节
                while let Some(rel_nl) = raw_buf[scan_pos..].iter().position(|&b| b == b'\n') {
                    let nl_idx = scan_pos + rel_nl;
                    let line_start = raw_pos;
                    let mut line_end = nl_idx;
                    raw_pos = nl_idx + 1;
                    scan_pos = raw_pos;
                    if line_end > line_start && raw_buf[line_end - 1] == b'\r' {
                        line_end -= 1;
                    }
                    let line_str = match std::str::from_utf8(&raw_buf[line_start..line_end]) {
                        Ok(s) => s,
                        Err(e) => {
                            for ev_item in drain_active_step_events(
                                &mut active_steps,
                                &params.sig_key,
                                &effective_sig_scope,
                                params.call_sig_cache.as_deref(),
                                &mut last_thought_sig,
                            ) {
                                yield ev_item;
                            }
                            if hop_usage.has_any() {
                                hop_usages.push(std::mem::take(&mut hop_usage));
                            }
                            if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                yield StreamItem::Usage(u);
                            }
                            if emitted_content || next_block_idx > 0 {
                                yield StreamItem::UpstreamCut;
                            }
                            Err(UpstreamError::new(
                                UpstreamErrorKind::ServerError,
                                format!("google-plan SSE 非法 UTF-8 字节: {e}"),
                            )
                            .with_delivery(RequestDelivery::Submitted))?;
                            unreachable!();
                        }
                    };
                    let line = if first_line {
                        first_line = false;
                        line_str.strip_prefix('\u{feff}').unwrap_or(line_str)
                    } else {
                        line_str
                    };

                    if line.is_empty() {
                        if !has_data_line {
                            continue;
                        }
                        let payload_str = std::mem::take(&mut data_buf);
                        has_data_line = false;
                        let trimmed = payload_str.trim();
                        if trimmed.is_empty() || trimmed == "null" || trimmed == "[DONE]" || trimmed == ": keepalive" {
                            continue;
                        }

                        let ev: Value = match serde_json::from_str(trimmed) {
                            Ok(v) => v,
                            Err(e) => {
                                for ev_item in drain_active_step_events(
                                    &mut active_steps,
                                    &params.sig_key,
                                    &effective_sig_scope,
                                    params.call_sig_cache.as_deref(),
                                    &mut last_thought_sig,
                                ) {
                                    yield ev_item;
                                }
                                if hop_usage.has_any() {
                                    hop_usages.push(std::mem::take(&mut hop_usage));
                                }
                                if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                    yield StreamItem::Usage(u);
                                }
                                if emitted_content || next_block_idx > 0 {
                                    yield StreamItem::UpstreamCut;
                                }
                                Err(UpstreamError::new(
                                    UpstreamErrorKind::ServerError,
                                    format!("google-plan SSE JSON 解析失败: {e}"),
                                )
                                .with_delivery(RequestDelivery::Submitted))?;
                                unreachable!();
                            }
                        };
                        let ev_type = ev.get("event_type").and_then(Value::as_str).unwrap_or("");
                        if let Some(g) = &params.guard {
                            if let Err(e) = g.inspect_sse_event_type(ev_type) {
                                for ev_item in drain_active_step_events(
                                    &mut active_steps,
                                    &params.sig_key,
                                    &effective_sig_scope,
                                    params.call_sig_cache.as_deref(),
                                    &mut last_thought_sig,
                                ) {
                                    yield ev_item;
                                }
                                if hop_usage.has_any() {
                                    hop_usages.push(std::mem::take(&mut hop_usage));
                                }
                                if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                    yield StreamItem::Usage(u);
                                }
                                Err(e)?;
                            }
                        }
                        match ev_type {
                            "interaction.created" => {
                                if let Some(id) = ev.pointer("/interaction/id").and_then(Value::as_str) {
                                    if !message_started && !id.is_empty() {
                                        message_id = format!("msg_{id}");
                                    }
                                }
                            }

                            "step.start" => {
                                let idx = ev.get("index").and_then(Value::as_i64).unwrap_or(0);
                                let step = ev.get("step").unwrap_or(&Value::Null);
                                let step_type = step.get("type").and_then(Value::as_str).unwrap_or("");
                                if let Some(g) = &params.guard {
                                    if let Err(e) = g.inspect_step_type(step_type) {
                                        for ev_item in drain_active_step_events(
                                            &mut active_steps,
                                            &params.sig_key,
                                            &effective_sig_scope,
                                            params.call_sig_cache.as_deref(),
                                            &mut last_thought_sig,
                                        ) {
                                            yield ev_item;
                                        }
                                        if hop_usage.has_any() {
                                            hop_usages.push(std::mem::take(&mut hop_usage));
                                        }
                                        if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                            yield StreamItem::Usage(u);
                                        }
                                        Err(e)?;
                                    }
                                }
                                let init_sig: Option<Arc<str>> = step
                                    .get("signature")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .map(Arc::<str>::from);

                                if matches!(step_type, "thought" | "model_output" | "function_call") {
                                    if let Some(prev) = active_steps.remove(&idx) {
                                        open_tool_calls.remove(&idx);
                                        for ev_item in close_step_events(
                                            prev,
                                            &params.sig_key,
                                            &effective_sig_scope,
                                            params.call_sig_cache.as_deref(),
                                            &mut last_thought_sig,
                                        ) {
                                            yield ev_item;
                                        }
                                    }
                                }

                                match step_type {
                                    "thought" => {
                                        saw_thought_step = true;
                                        let mut bidx = None;
                                        let mut thinking_digest = ThinkingDigest::new();
                                        if params.emit_thinking {
                                            if let Some(item) = ensure_message_start(
                                                &mut message_started,
                                                &message_id,
                                                &params.request_model,
                                            ) {
                                                yield item;
                                            }
                                            let i = next_block_idx;
                                            next_block_idx += 1;
                                            bidx = Some(i);
                                            // M6.2: thinking content_block_start 补齐 "signature": "" 对齐 Anthropic 规范
                                            yield StreamItem::Sse(SseEvent {
                                                event: "content_block_start".into(),
                                                data: json!({
                                                    "type": "content_block_start",
                                                    "index": i,
                                                    "content_block": {
                                                        "type": "thinking",
                                                        "thinking": "",
                                                        "signature": ""
                                                    }
                                                }),
                                            });
                                            if let Some(summaries) = step.get("summary").and_then(Value::as_array) {
                                                for s in summaries {
                                                    if let Some(t) = s.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                                                        thinking_digest.push_str(t);
                                                        hop_progress = true;
                                                        emitted_content = true;
                                                        hop_emitted_content = true;
                                                        yield StreamItem::Sse(SseEvent {
                                                            event: "content_block_delta".into(),
                                                            data: json!({
                                                                "type": "content_block_delta",
                                                                "index": i,
                                                                "delta": { "type": "thinking_delta", "thinking": t }
                                                            }),
                                                        });
                                                    }
                                                }
                                            }
                                        }
                                        if let Some(ref s) = init_sig {
                                            hop_progress = true;
                                            last_thought_sig = Some(Arc::clone(s));
                                        }
                                        active_steps.insert(idx, ActiveStepKind::Thought {
                                            block_index: bidx,
                                            signature: init_sig,
                                            thinking_digest,
                                        });
                                    }

                                    "model_output" => {
                                        if let Some(item) = ensure_message_start(
                                            &mut message_started,
                                            &message_id,
                                            &params.request_model,
                                        ) {
                                            yield item;
                                        }
                                        let i = next_block_idx;
                                        next_block_idx += 1;
                                        yield StreamItem::Sse(SseEvent {
                                            event: "content_block_start".into(),
                                            data: json!({
                                                "type": "content_block_start",
                                                "index": i,
                                                "content_block": { "type": "text", "text": "" }
                                            }),
                                        });
                                        if let Some(contents) = step.get("content").and_then(Value::as_array) {
                                            for c in contents {
                                                if let Some(t) = c.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                                                    hop_progress = true;
                                                    emitted_content = true;
                                                    emitted_answer_content = true;
                                                    hop_emitted_content = true;
                                                    yield StreamItem::Sse(SseEvent {
                                                        event: "content_block_delta".into(),
                                                        data: json!({
                                                            "type": "content_block_delta",
                                                            "index": i,
                                                            "delta": { "type": "text_delta", "text": t }
                                                        }),
                                                    });
                                                }
                                            }
                                        }
                                        active_steps.insert(idx, ActiveStepKind::ModelOutput { block_index: i });
                                    }

                                    "function_call" => {
                                        if let Some(item) = ensure_message_start(
                                            &mut message_started,
                                            &message_id,
                                            &params.request_model,
                                        ) {
                                            yield item;
                                        }
                                        any_tool_use = true;
                                        hop_progress = true;
                                        emitted_content = true;
                                        emitted_answer_content = true;
                                        hop_emitted_content = true;
                                        open_tool_calls.insert(idx);
                                        let i = next_block_idx;
                                        next_block_idx += 1;
                                        let call_id = ensure_unique_call_id(
                                            sanitize_tool_call_id(
                                                step.get("id").and_then(Value::as_str),
                                            ),
                                            &mut used_call_ids,
                                        );
                                        let upstream_name = step.get("name").and_then(Value::as_str).unwrap_or("tool");
                                        let client_name = params
                                            .tool_name_reverse
                                            .get(upstream_name)
                                            .map(String::as_str)
                                            .unwrap_or(upstream_name);

                                        yield StreamItem::Sse(SseEvent {
                                            event: "content_block_start".into(),
                                            data: json!({
                                                "type": "content_block_start",
                                                "index": i,
                                                "content_block": {
                                                    "type": "tool_use",
                                                    "id": call_id,
                                                    "name": client_name,
                                                    "input": {}
                                                }
                                            }),
                                        });
                                        let init_partial = match step.get("arguments") {
                                            Some(Value::Object(args)) if !args.is_empty() => {
                                                serde_json::to_string(args).ok().filter(|s| !s.is_empty())
                                            }
                                            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                                            _ => None,
                                        };
                                        if let Some(partial) = init_partial {
                                            yield StreamItem::Sse(SseEvent {
                                                event: "content_block_delta".into(),
                                                data: json!({
                                                    "type": "content_block_delta",
                                                    "index": i,
                                                    "delta": { "type": "input_json_delta", "partial_json": partial }
                                                }),
                                            });
                                        }
                                        active_steps.insert(idx, ActiveStepKind::FunctionCall {
                                            block_index: i,
                                            call_id,
                                            tool_name: upstream_name.to_string(),
                                            signature: init_sig,
                                        });
                                    }

                                    _ => {}
                                }
                            }

                            "step.delta" => {
                                let idx = ev.get("index").and_then(Value::as_i64).unwrap_or(0);
                                let delta = ev.get("delta").unwrap_or(&Value::Null);
                                let dtype = delta.get("type").and_then(Value::as_str).unwrap_or("");
                                if let Some(g) = &params.guard {
                                    if let Err(e) = g.inspect_delta_type(dtype) {
                                        for ev_item in drain_active_step_events(
                                            &mut active_steps,
                                            &params.sig_key,
                                            &effective_sig_scope,
                                            params.call_sig_cache.as_deref(),
                                            &mut last_thought_sig,
                                        ) {
                                            yield ev_item;
                                        }
                                        if hop_usage.has_any() {
                                            hop_usages.push(std::mem::take(&mut hop_usage));
                                        }
                                        if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                            yield StreamItem::Usage(u);
                                        }
                                        Err(e)?;
                                    }
                                }
                                hop_progress = true;

                                match (active_steps.get_mut(&idx), dtype) {
                                    (Some(ActiveStepKind::ModelOutput { block_index }), "text") => {
                                        if let Some(t) = delta.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                            let i = *block_index;
                                            emitted_content = true;
                                            emitted_answer_content = true;
                                            hop_emitted_content = true;
                                            yield StreamItem::Sse(SseEvent {
                                                event: "content_block_delta".into(),
                                                data: json!({
                                                    "type": "content_block_delta",
                                                    "index": i,
                                                    "delta": { "type": "text_delta", "text": t }
                                                }),
                                            });
                                        }
                                    }
                                    (Some(ActiveStepKind::ModelOutput { .. }), other) if !other.is_empty() => {
                                        saw_unknown_output_delta = true;
                                    }
                                    (Some(ActiveStepKind::Thought { block_index, thinking_digest, .. }), "thought_summary") => {
                                        if let Some(i) = *block_index {
                                            let text = delta
                                                .pointer("/content/text")
                                                .and_then(Value::as_str)
                                                .or_else(|| delta.get("text").and_then(Value::as_str));
                                            if let Some(t) = text.filter(|s| !s.is_empty()) {
                                                thinking_digest.push_str(t);
                                                emitted_content = true;
                                                hop_emitted_content = true;
                                                yield StreamItem::Sse(SseEvent {
                                                    event: "content_block_delta".into(),
                                                    data: json!({
                                                        "type": "content_block_delta",
                                                        "index": i,
                                                        "delta": { "type": "thinking_delta", "thinking": t }
                                                    }),
                                                });
                                            }
                                        }
                                    }
                                    (Some(ActiveStepKind::Thought { signature, .. }), "thought_signature") => {
                                        if let Some(s) = delta.get("signature").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                            let shared: Arc<str> = Arc::from(s);
                                            *signature = Some(Arc::clone(&shared));
                                            last_thought_sig = Some(shared);
                                        }
                                    }
                                    (Some(ActiveStepKind::FunctionCall { signature, .. }), "thought_signature") => {
                                        if let Some(s) = delta.get("signature").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                            *signature = Some(Arc::from(s));
                                        }
                                    }
                                    (Some(ActiveStepKind::FunctionCall { block_index, .. }), "arguments_delta") => {
                                        if let Some(partial) = delta.get("arguments").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                            let i = *block_index;
                                            emitted_content = true;
                                            emitted_answer_content = true;
                                            hop_emitted_content = true;
                                            yield StreamItem::Sse(SseEvent {
                                                event: "content_block_delta".into(),
                                                data: json!({
                                                    "type": "content_block_delta",
                                                    "index": i,
                                                    "delta": { "type": "input_json_delta", "partial_json": partial }
                                                }),
                                            });
                                        }
                                    }
                                    (None, other) if !other.is_empty() => {
                                        saw_unknown_output_delta = true;
                                    }
                                    _ => {}
                                }
                            }

                            "step.stop" => {
                                let idx = ev.get("index").and_then(Value::as_i64).unwrap_or(0);
                                open_tool_calls.remove(&idx);
                                if let Some(step_kind) = active_steps.remove(&idx) {
                                    for ev_item in close_step_events(
                                        step_kind,
                                        &params.sig_key,
                                        &effective_sig_scope,
                                        params.call_sig_cache.as_deref(),
                                        &mut last_thought_sig,
                                    ) {
                                        yield ev_item;
                                    }
                                }
                            }

                            "interaction.status_update" => {
                                let inter = ev.get("interaction");
                                if let Some(st) = ev
                                    .get("status")
                                    .and_then(Value::as_str)
                                    .or_else(|| inter.and_then(|i| i.get("status")).and_then(Value::as_str))
                                {
                                    if let Some(g) = &params.guard {
                                        if let Err(e) = g.inspect_interaction_status(st) {
                                            for ev_item in drain_active_step_events(
                                                &mut active_steps,
                                                &params.sig_key,
                                                &effective_sig_scope,
                                                params.call_sig_cache.as_deref(),
                                                &mut last_thought_sig,
                                            ) {
                                                yield ev_item;
                                            }
                                            if hop_usage.has_any() {
                                                hop_usages.push(std::mem::take(&mut hop_usage));
                                            }
                                            if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                                yield StreamItem::Usage(u);
                                            }
                                            Err(e)?;
                                        }
                                    }
                                    hop_status = Some(st.to_string());
                                }
                                if let Some(tok) = ev
                                    .get("continuation_token")
                                    .and_then(Value::as_str)
                                    .or_else(|| {
                                        inter
                                            .and_then(|i| i.get("continuation_token"))
                                            .and_then(Value::as_str)
                                    })
                                    .filter(|s| !s.is_empty())
                                {
                                    if continuation_token.as_deref() != Some(tok) {
                                        continuation_token = Some(tok.to_string());
                                        token_changed_in_hop = true;
                                        hop_progress = false;
                                    }
                                }
                                if let Some(u) = ev.get("usage").or_else(|| inter.and_then(|i| i.get("usage"))) {
                                    let parsed = HopUsage::from_value(u);
                                    hop_usage.merge_from(&parsed);
                                }
                                if matches!(hop_status.as_deref(), Some("failed") | Some("cancelled")) {
                                    let first_err = ev
                                        .get("errors")
                                        .and_then(Value::as_array)
                                        .and_then(|a| a.first())
                                        .or_else(|| {
                                            inter
                                                .and_then(|i| i.get("errors"))
                                                .and_then(Value::as_array)
                                                .and_then(|a| a.first())
                                        })
                                        .or_else(|| ev.get("error"))
                                        .or_else(|| inter.and_then(|i| i.get("error")));
                                    let code = first_err
                                        .and_then(|e| e.get("code").and_then(Value::as_str))
                                        .or_else(|| {
                                            first_err.and_then(|e| e.get("error_type").and_then(Value::as_str))
                                        });
                                    let msg = first_err
                                        .and_then(|e| e.get("message").and_then(Value::as_str))
                                        .unwrap_or(if hop_status.as_deref() == Some("cancelled") {
                                            "interaction cancelled"
                                        } else {
                                            "interaction failed"
                                        });
                                    for ev_item in drain_active_step_events(
                                        &mut active_steps,
                                        &params.sig_key,
                                        &effective_sig_scope,
                                        params.call_sig_cache.as_deref(),
                                        &mut last_thought_sig,
                                    ) {
                                        yield ev_item;
                                    }
                                    if hop_usage.has_any() {
                                        hop_usages.push(std::mem::take(&mut hop_usage));
                                    }
                                    if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                        yield StreamItem::Usage(u);
                                    }
                                    Err(classify_stream_error(code, msg))?;
                                }
                            }

                            "interaction.completed" => {
                                hop_completed = true;
                                let inter = ev.get("interaction").unwrap_or(&Value::Null);
                                if let Some(st) = inter.get("status").and_then(Value::as_str) {
                                    if let Some(g) = &params.guard {
                                        if let Err(e) = g.inspect_interaction_status(st) {
                                            for ev_item in drain_active_step_events(
                                                &mut active_steps,
                                                &params.sig_key,
                                                &effective_sig_scope,
                                                params.call_sig_cache.as_deref(),
                                                &mut last_thought_sig,
                                            ) {
                                                yield ev_item;
                                            }
                                            if hop_usage.has_any() {
                                                hop_usages.push(std::mem::take(&mut hop_usage));
                                            }
                                            if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                                yield StreamItem::Usage(u);
                                            }
                                            Err(e)?;
                                        }
                                    }
                                    hop_status = Some(st.to_string());
                                }
                                if let Some(tok) = inter.get("continuation_token").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                    if continuation_token.as_deref() != Some(tok) {
                                        continuation_token = Some(tok.to_string());
                                        token_changed_in_hop = true;
                                        hop_progress = false;
                                    }
                                }
                                if let Some(u) = inter.get("usage") {
                                    let parsed = HopUsage::from_value(u);
                                    hop_usage.merge_from(&parsed);
                                }
                                if !matches!(hop_status.as_deref(), Some("failed" | "cancelled")) {
                                    if let Some(g) = &params.guard {
                                        let has_prior_usage =
                                            hop_usages.iter().any(HopUsage::has_any);
                                        let check_content = hop_emitted_content
                                            || (emitted_content && !has_prior_usage);
                                        if let Err(e) = g.inspect_completed_usage(
                                            inter,
                                            hop_usage.effective_input(),
                                            hop_usage.effective_cached(),
                                            hop_usage.total_output_u64(),
                                            hop_usage.total_thought_u64(),
                                            has_prior_usage,
                                            check_content,
                                        ) {
                                            for ev_item in drain_active_step_events(
                                                &mut active_steps,
                                                &params.sig_key,
                                                &effective_sig_scope,
                                                params.call_sig_cache.as_deref(),
                                                &mut last_thought_sig,
                                            ) {
                                                yield ev_item;
                                            }
                                            if hop_usage.has_any() {
                                                hop_usages.push(std::mem::take(&mut hop_usage));
                                            }
                                            if let Some(u) =
                                                aggregate_chat_usage_if_any(&hop_usages)
                                            {
                                                yield StreamItem::Usage(u);
                                            }
                                            Err(e)?;
                                        }
                                    }
                                }
                                if hop_status.as_deref() == Some("completed")
                                    && !emitted_answer_content
                                {
                                    let total_billed_output = hop_usages
                                        .iter()
                                        .map(HopUsage::total_output_u64)
                                        .fold(hop_usage.total_output_u64(), u64::saturating_add);
                                    let thinking_only_output =
                                        saw_thought_step && !saw_unknown_output_delta;
                                    let skip_empty_check = params.has_stop_sequences
                                        || params.low_max_tokens
                                        || thinking_only_output;
                                    if total_billed_output > 0 && !skip_empty_check {
                                        for ev_item in drain_active_step_events(
                                            &mut active_steps,
                                            &params.sig_key,
                                            &effective_sig_scope,
                                            params.call_sig_cache.as_deref(),
                                            &mut last_thought_sig,
                                        ) {
                                            yield ev_item;
                                        }
                                        if hop_usage.has_any() {
                                            hop_usages.push(std::mem::take(&mut hop_usage));
                                        }
                                        if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                            yield StreamItem::Usage(u);
                                        }
                                        if let Some(g) = &params.guard {
                                            if let Err(e) = g.inspect_silent_empty_output(
                                                SilentEmptyContext {
                                                    account_id: &params.account_id,
                                                    request_key: &params.request_key,
                                                    status: hop_status.as_deref(),
                                                    total_output_tokens: total_billed_output,
                                                    emitted_answer_content,
                                                    thinking_only_output,
                                                    has_stop_sequences: params.has_stop_sequences,
                                                    low_max_tokens: params.low_max_tokens,
                                                },
                                            ) {
                                                Err(e)?;
                                            }
                                        } else {
                                            tracing::error!(
                                                total_output_tokens = total_billed_output,
                                                "google-plan interaction.completed reported output tokens without answer content"
                                            );
                                            Err(UpstreamError::new(
                                                UpstreamErrorKind::EmptyResponse,
                                                "google-plan interaction.completed 报告 total_output_tokens > 0 但未解析出任何输出内容块",
                                            )
                                            .with_delivery(RequestDelivery::Submitted))?;
                                        }
                                    }
                                }
                                match hop_status.as_deref() {
                                    Some("failed") | Some("cancelled") => {
                                        let first_err = inter
                                            .get("errors")
                                            .and_then(Value::as_array)
                                            .and_then(|a| a.first())
                                            .or_else(|| inter.get("error"));
                                        let code = first_err
                                            .and_then(|e| e.get("code").and_then(Value::as_str))
                                            .or_else(|| {
                                                first_err.and_then(|e| e.get("error_type").and_then(Value::as_str))
                                            });
                                        let msg = first_err
                                            .and_then(|e| e.get("message").and_then(Value::as_str))
                                            .unwrap_or(if hop_status.as_deref() == Some("cancelled") {
                                                "interaction cancelled"
                                            } else {
                                                "interaction failed"
                                            });
                                        for ev_item in drain_active_step_events(
                                            &mut active_steps,
                                            &params.sig_key,
                                            &effective_sig_scope,
                                            params.call_sig_cache.as_deref(),
                                            &mut last_thought_sig,
                                        ) {
                                            yield ev_item;
                                        }
                                        if hop_usage.has_any() {
                                            hop_usages.push(std::mem::take(&mut hop_usage));
                                        }
                                        if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                            yield StreamItem::Usage(u);
                                        }
                                        Err(classify_stream_error(code, msg))?;
                                    }
                                    Some(st @ ("completed" | "requires_action" | "incomplete")) => {
                                        stop_reason = match st {
                                            "incomplete" => "max_tokens",
                                            "requires_action" => "tool_use",
                                            _ => {
                                                if any_tool_use {
                                                    "tool_use"
                                                } else {
                                                    "end_turn"
                                                }
                                            }
                                        }
                                        .to_string();
                                    }
                                    _ => {}
                                }
                            }

                            "error" => {
                                let err_obj = ev.get("error").unwrap_or(&Value::Null);
                                let code = err_obj
                                    .get("code")
                                    .and_then(Value::as_str)
                                    .or_else(|| err_obj.get("error_type").and_then(Value::as_str));
                                let msg = err_obj
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown stream error");
                                for ev_item in drain_active_step_events(
                                    &mut active_steps,
                                    &params.sig_key,
                                    &effective_sig_scope,
                                    params.call_sig_cache.as_deref(),
                                    &mut last_thought_sig,
                                ) {
                                    yield ev_item;
                                }
                                if hop_usage.has_any() {
                                    hop_usages.push(std::mem::take(&mut hop_usage));
                                }
                                if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                    yield StreamItem::Usage(u);
                                }
                                Err(classify_stream_error(code, msg))?;
                            }

                            "ping" | "keepalive" => {
                                yield StreamItem::UpstreamKeepAlive;
                            }

                            _ => {}
                        }
                    } else if line.starts_with(':') {
                        yield StreamItem::UpstreamKeepAlive;
                    } else if let Some(d) = line.strip_prefix("data:") {
                        let piece = d.strip_prefix(' ').unwrap_or(d);
                        if push_sse_data_line(
                            &mut data_buf,
                            &mut has_data_line,
                            piece,
                            MAX_RAW_BUF_BYTES,
                        )
                        .is_err()
                        {
                            for ev_item in drain_active_step_events(
                                &mut active_steps,
                                &params.sig_key,
                                &effective_sig_scope,
                                params.call_sig_cache.as_deref(),
                                &mut last_thought_sig,
                            ) {
                                yield ev_item;
                            }
                            if hop_usage.has_any() {
                                hop_usages.push(std::mem::take(&mut hop_usage));
                            }
                            if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                yield StreamItem::Usage(u);
                            }
                            if emitted_content || next_block_idx > 0 {
                                yield StreamItem::UpstreamCut;
                            }
                            Err(UpstreamError::new(
                                UpstreamErrorKind::ServerError,
                                "google-plan SSE 事件体超过 16 MiB 上限",
                            )
                            .with_delivery(RequestDelivery::Submitted))?;
                        }
                    }
                }

                // L2: 未找到换行符，记住当前已扫描末尾；下个 chunk 仅扫新追加字节
                scan_pos = raw_buf.len();

                // 每 chunk 最多压缩一次已消费前缀，保持整体严格 O(N)
                if raw_pos == raw_buf.len() {
                    raw_buf.clear();
                    raw_pos = 0;
                    scan_pos = 0;
                } else if raw_pos > 0 {
                    raw_buf.drain(..raw_pos);
                    scan_pos = scan_pos.saturating_sub(raw_pos);
                    raw_pos = 0;
                }

                if eof {
                    if has_data_line {
                        raw_buf.push(b'\n');
                        continue;
                    }
                    break;
                }
            }

            let raw_requires_cont = hop_completed && hop_status.as_deref() == Some("requires_continuation");
            // M12: requires_continuation 携带未闭合的 function_call 时严禁提前闭合该 block 再丢弃后续参数；
            // 直接带 UpstreamCut 报错中止，防止向客户端输出截断的半截工具调用 JSON。
            if raw_requires_cont && !open_tool_calls.is_empty() {
                if hop_usage.has_any() {
                    hop_usages.push(std::mem::take(&mut hop_usage));
                }
                if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                    yield StreamItem::Usage(u);
                }
                if emitted_content || next_block_idx > 0 {
                    yield StreamItem::UpstreamCut;
                }
                Err(UpstreamError::new(
                    UpstreamErrorKind::ServerError,
                    "google-plan requires_continuation 携带未闭合的 function_call 步骤",
                )
                .with_delivery(RequestDelivery::Submitted))?;
            }

            // 闭合本跳仍未关闭的非工具 block
            for ev_item in drain_active_step_events(
                &mut active_steps,
                &params.sig_key,
                &effective_sig_scope,
                params.call_sig_cache.as_deref(),
                &mut last_thought_sig,
            ) {
                yield ev_item;
            }

            if hop_usage.has_any() {
                hop_usages.push(hop_usage);
            }

            let is_requires_cont = raw_requires_cont && open_tool_calls.is_empty();
            let can_reconnect_on_drop = transport_err.is_some()
                && !hop_completed
                && matches!(hop_status.as_deref(), None | Some("in_progress"))
                && open_tool_calls.is_empty();

            if is_requires_cont || can_reconnect_on_drop {
                let has_tok = continuation_token.is_some();
                let allowed = has_tok
                    && if is_requires_cont {
                        token_changed_in_hop
                    } else {
                        !hop_progress
                    };
                if allowed {
                    if token_changed_in_hop {
                        reconnects_without_progress = 0;
                    } else {
                        reconnects_without_progress += 1;
                    }
                    if reconnects_without_progress <= MAX_CONTINUATION_NO_PROGRESS {
                        if total_hops >= MAX_CONTINUATION_HOPS {
                            if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                                yield StreamItem::Usage(u);
                            }
                            if emitted_content || next_block_idx > 0 {
                                yield StreamItem::UpstreamCut;
                            }
                            Err(UpstreamError::new(
                                UpstreamErrorKind::ServerError,
                                format!(
                                    "google-plan continuation 续流跳数超过上限 ({MAX_CONTINUATION_HOPS})"
                                ),
                            )
                            .with_delivery(RequestDelivery::Submitted))?;
                        }
                        if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                            yield StreamItem::Usage(u);
                        }
                        // Phase 3.3: 断流重连引入带 ±25% 抖动的退避，消除 0ms 瞬时 3 连发机器特征
                        if can_reconnect_on_drop {
                            let base_ms: u64 = if cfg!(test) {
                                15u64.saturating_mul(1u64 << reconnects_without_progress.saturating_sub(1).min(3))
                            } else {
                                600u64.saturating_mul(1u64 << reconnects_without_progress.saturating_sub(1).min(3))
                            };
                            let backoff = jitter_duration_25pct(Duration::from_millis(base_ms));
                            tokio::time::sleep(backoff).await;
                        }
                        total_hops += 1;
                        continue;
                    }
                }
                if is_requires_cont {
                    if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                        yield StreamItem::Usage(u);
                    }
                    Err(UpstreamError::new(
                        UpstreamErrorKind::ServerError,
                        "google-plan requires_continuation 缺少有效 continuation_token 或续流次数耗尽",
                    ).with_delivery(RequestDelivery::Submitted))?;
                }
            }

            if let Some(e) = transport_err {
                if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                    yield StreamItem::Usage(u);
                }
                if emitted_content || next_block_idx > 0 {
                    yield StreamItem::UpstreamCut;
                }
                Err(UpstreamError::new(
                    UpstreamErrorKind::Network,
                    format!("google-plan SSE 流中断: {e}"),
                ).with_delivery(RequestDelivery::Submitted))?;
            }

            if !hop_completed {
                if let Some(u) = aggregate_chat_usage_if_any(&hop_usages) {
                    yield StreamItem::Usage(u);
                }
                if next_block_idx == 0 {
                    Err(UpstreamError::new(
                        UpstreamErrorKind::EmptyResponse,
                        "google-plan 上游 SSE 流空结束，未收到 interaction.completed",
                    )
                    .with_delivery(RequestDelivery::Submitted))?;
                } else {
                    yield StreamItem::UpstreamCut;
                    Err(UpstreamError::new(
                        UpstreamErrorKind::Network,
                        "google-plan 上游 SSE 流中途 EOF，未收到 interaction.completed",
                    )
                    .with_delivery(RequestDelivery::Submitted))?;
                }
            }

            break;
        }

        if !message_started {
            yield StreamItem::Sse(SseEvent {
                event: "message_start".into(),
                data: json!({
                    "type": "message_start",
                    "message": {
                        "id": message_id,
                        "type": "message",
                        "role": "assistant",
                        "content": [],
                        "model": params.request_model,
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": {
                            "input_tokens": 0,
                            "output_tokens": 0,
                            "cache_creation_input_tokens": 0,
                            "cache_read_input_tokens": 0
                        }
                    }
                }),
            });
        }

        let (total_input, total_cached, total_output) = aggregate_usage_totals(&hop_usages);

        yield StreamItem::Usage(ChatUsage {
            input_tokens: total_input,
            output_tokens: total_output,
            cache_read_tokens: total_cached,
            cache_creation_tokens: 0,
            real_cache_read_tokens: total_cached,
            metering_credit: 0.0,
        });

        if any_tool_use && stop_reason == "end_turn" {
            stop_reason = "tool_use".to_string();
        }
        let uncached_input = total_input.saturating_sub(total_cached);
        yield StreamItem::Sse(SseEvent {
            event: "message_delta".into(),
            data: json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": stop_reason,
                    "stop_sequence": null
                },
                "usage": {
                    "input_tokens": uncached_input,
                    "output_tokens": total_output,
                    "cache_read_input_tokens": total_cached,
                    "cache_creation_input_tokens": 0
                }
            }),
        });
        yield StreamItem::Sse(SseEvent {
            event: "message_stop".into(),
            data: json!({ "type": "message_stop" }),
        });
    };

    Ok(Box::pin(stream))
}

fn close_step_events(
    step: ActiveStepKind,
    sig_key: &[u8; 32],
    call_sig_scope: &CallSigScope,
    call_sig_cache: Option<&CallSigCache>,
    last_thought_sig: &mut Option<Arc<str>>,
) -> Vec<StreamItem> {
    let mut out = Vec::new();
    match step {
        ActiveStepKind::Thought {
            block_index,
            signature,
            thinking_digest,
        } => {
            if let Some(raw_sig) = signature.as_ref().filter(|s| !s.is_empty()) {
                *last_thought_sig = Some(Arc::clone(raw_sig));
            }
            if let Some(i) = block_index {
                if let Some(raw_sig) = signature.filter(|s| !s.is_empty()) {
                    if let Some(digest) = thinking_digest.finalize() {
                        let wrapped = sig::wrap_with_thinking_digest(
                            sig_key,
                            &digest,
                            &sig::Payload {
                                sig: raw_sig.to_string(),
                                call_sigs: BTreeMap::new(),
                            },
                        );
                        out.push(StreamItem::Sse(SseEvent {
                            event: "content_block_delta".into(),
                            data: json!({
                                "type": "content_block_delta",
                                "index": i,
                                "delta": { "type": "signature_delta", "signature": wrapped }
                            }),
                        }));
                    }
                }
                out.push(StreamItem::Sse(SseEvent {
                    event: "content_block_stop".into(),
                    data: json!({ "type": "content_block_stop", "index": i }),
                }));
            }
        }
        ActiveStepKind::ModelOutput { block_index } => {
            out.push(StreamItem::Sse(SseEvent {
                event: "content_block_stop".into(),
                data: json!({ "type": "content_block_stop", "index": block_index }),
            }));
        }
        ActiveStepKind::FunctionCall {
            block_index,
            call_id,
            tool_name,
            signature,
        } => {
            out.push(StreamItem::Sse(SseEvent {
                event: "content_block_stop".into(),
                data: json!({ "type": "content_block_stop", "index": block_index }),
            }));
            // S5 + M6.2 + M8 + M10: 不再向客户端注入虚假空 thinking 块！
            // 通过 Arc<str> 零拷贝共享前序 thought 签名及 function_call 自身签名，按完整隔离域写入短 TTL 缓存。
            let call_sig = signature.filter(|s| !s.is_empty());
            let thought_sig = last_thought_sig.clone();
            if call_sig.is_some() || thought_sig.is_some() {
                if let Some(cache) = call_sig_cache {
                    cache.put_scoped(
                        call_sig_scope,
                        &tool_name,
                        &call_id,
                        CachedCallSig {
                            thought_sig,
                            call_sig,
                        },
                    );
                }
            }
        }
    }
    out
}

/// 有界读取非 2xx 错误响应体（上限 256 KiB，防恶意超大响应体 OOM，M4.3）。
async fn read_bounded_error_body(mut resp: reqwest::Response) -> String {
    // 按 content-encoding 增量解压(M1);未知编码/解压失败只影响错误文案,按已解出的前缀返回。
    let mut decoder = crate::compression::BodyDecoder::from_headers(resp.headers()).ok();
    let mut buf = Vec::new();
    let push_bounded = |buf: &mut Vec<u8>, plain: &[u8]| -> bool {
        let remain = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
        let take = plain.len().min(remain);
        buf.extend_from_slice(&plain[..take]);
        take < plain.len() || remain == 0
    };
    let mut full = false;
    while let Ok(Some(chunk)) = resp.chunk().await {
        let plain = match decoder.as_mut() {
            Some(d) => match d.push(&chunk) {
                Ok(p) => p,
                Err(_) => {
                    decoder = None;
                    break;
                }
            },
            None => break,
        };
        if push_bounded(&mut buf, &plain) {
            full = true;
            break;
        }
    }
    if !full {
        if let Some(rest) = decoder.and_then(|d| d.finish().ok()) {
            push_bounded(&mut buf, &rest);
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[allow(clippy::too_many_arguments)]
async fn send_with_transient_retry(
    http: &reqwest::Client,
    endpoint: &str,
    access_token: &str,
    user_agent: &str,
    account_id: &str,
    request_key: &str,
    body_json: &str,
    request_timeout: Option<Duration>,
    delivery: RequestDelivery,
    guard: Option<&ProtocolGuard>,
) -> Result<reqwest::Response, UpstreamError> {
    if let Some(g) = guard {
        g.check_before_send()?;
    }
    let mut req = http
        .post(endpoint)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .header("User-Agent", user_agent)
        .header(
            reqwest::header::ACCEPT_ENCODING,
            crate::compression::ACCEPT_ENCODING_VALUE,
        )
        .body(body_json.to_string());
    if let Some(timeout) = request_timeout {
        req = req.timeout(timeout);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| {
            let err_delivery = match delivery {
                RequestDelivery::NotSubmitted => {
                    if e.is_connect() {
                        RequestDelivery::NotSubmitted
                    } else {
                        RequestDelivery::Unknown
                    }
                }
                other => other,
            };
            UpstreamError::new(
                UpstreamErrorKind::Network,
                format!("google-plan 请求网络失败: {e}"),
            )
            .with_delivery(err_delivery)
        })?;

    let status = resp.status().as_u16();
    let resp_delivery = if matches!(status, 502 | 504) && delivery == RequestDelivery::NotSubmitted {
        RequestDelivery::Unknown
    } else {
        delivery
    };
    if let Some(g) = guard {
        g.inspect_inference_headers(status, resp.headers(), resp_delivery)?;
    }
    if (200..300).contains(&status) {
        return Ok(resp);
    }

    let headers = resp.headers().clone();
    let text = read_bounded_error_body(resp).await;
    Err(classify_http_error_for_request(
        status,
        &headers,
        &text,
        resp_delivery,
        guard,
        account_id,
        request_key,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::Router;

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    async fn spawn(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}/interactions")
    }

    fn params_for(endpoint: String) -> StreamParams {
        StreamParams {
            http: test_client(),
            endpoint,
            access_token: "at-1".into(),
            user_agent: "opencode/2.5.1".into(),
            account_id: "acc-test-1".into(),
            request_key: String::new(),
            upstream_model: "gemini-4-carbon".into(),
            request_model: "gemini-4-carbon".into(),
            body: json!({"model": "gemini-4-carbon", "stream": true, "input": []}),
            body_json: None,
            emit_thinking: true,
            sig_key: sig::key_for_account_model("acc-test-1", "gemini-4-carbon"),
            tool_name_reverse: HashMap::new(),
            guard: None,
            call_sig_cache: None,
            call_sig_scope: None,
            has_stop_sequences: false,
            low_max_tokens: false,
            request_timeout: None,
        }
    }

    #[test]
    fn sanitize_tool_call_id_enforces_anthropic_charset_and_length() {
        assert_eq!(sanitize_tool_call_id(Some("call_12345")), "call_12345");
        assert_eq!(sanitize_tool_call_id(Some("fc_valid-1")), "fc_valid-1");
        let s1 = sanitize_tool_call_id(Some("fc:bad/id.1"));
        let s2 = sanitize_tool_call_id(Some("fc/bad:id.1"));
        let s3 = sanitize_tool_call_id(Some("fc_bad_id_1"));
        assert_ne!(s1, s2, "distinct invalid IDs must NOT collide after sanitization");
        assert_ne!(s1, s3, "sanitized invalid ID must NOT collide with clean fc_bad_id_1");
        assert!(s1.starts_with("fc_bad_id_1_"));
        assert!(s1.len() <= MAX_TOOL_CALL_ID_LEN);
        assert!(s1.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
        let long = "a".repeat(100);
        let sanitized = sanitize_tool_call_id(Some(&long));
        assert!(sanitized.len() <= MAX_TOOL_CALL_ID_LEN);
        assert!(sanitized.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
        let empty_fb = sanitize_tool_call_id(Some("   "));
        assert!(empty_fb.starts_with("toolu_"));
    }

    #[test]
    fn aggregate_usage_totals_uses_saturating_addition() {
        let hops = vec![
            HopUsage {
                total_input: Some(100),
                total_cached: Some(10),
                total_output: Some(u64::MAX - 5),
                total_thought: Some(10),
            },
            HopUsage {
                total_input: Some(100),
                total_cached: Some(10),
                total_output: Some(50),
                total_thought: Some(20),
            },
        ];
        let (_, _, total_out) = aggregate_usage_totals(&hops);
        assert_eq!(total_out, u64::MAX);
    }

    #[tokio::test]
    async fn thinking_start_has_signature_field_no_empty_thinking_after_tool_use_and_caches_call_sigs() {
        let app = Router::new().route(
            "/interactions",
            post(|| async {
                let body = concat!(
                    "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"thought\"}}\n\n",
                    "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_summary\",\"content\":{\"type\":\"text\",\"text\":\"step one\"}}}\n\n",
                    "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_signature\",\"signature\":\"google-thought-sig\"}}\n\n",
                    "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                    "data: {\"event_type\":\"step.start\",\"index\":1,\"step\":{\"type\":\"function_call\",\"id\":\"fc:bad/1\",\"name\":\"ls\",\"signature\":\"google-fc-sig\"}}\n\n",
                    "data: {\"event_type\":\"step.stop\",\"index\":1}\n\n",
                    "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"requires_action\",\"usage\":{\"total_input_tokens\":50,\"total_output_tokens\":10}}}\n\n"
                );
                (StatusCode::OK, [("content-type", "text/event-stream")], body)
            }),
        );
        let ep = spawn(app).await;

        // 1) emit_thinking = true: thinking start has "signature": "", no bogus empty thinking block after tool_use, call_sig cached
        let cache = Arc::new(CallSigCache::default());
        let mut p = params_for(ep.clone());
        p.call_sig_cache = Some(Arc::clone(&cache));
        let mut s = open_interactions_stream(p).await.unwrap();
        let mut block_starts = Vec::new();
        let mut sig_deltas = Vec::new();
        while let Some(item) = s.next().await {
            if let StreamItem::Sse(ev) = item.expect("stream ok") {
                if ev.event == "content_block_start" {
                    block_starts.push(ev.data["content_block"].clone());
                } else if ev.event == "content_block_delta"
                    && ev.data["delta"]["type"] == "signature_delta"
                {
                    sig_deltas.push(ev.data["delta"]["signature"].as_str().unwrap().to_string());
                }
            }
        }
        assert_eq!(block_starts.len(), 2, "must NOT inject empty thinking block after tool_use");
        assert_eq!(block_starts[0]["type"], "thinking");
        assert_eq!(block_starts[0]["signature"], "");
        assert_eq!(block_starts[1]["type"], "tool_use");
        let emitted_id = block_starts[1]["id"].as_str().expect("tool_use id");
        assert!(
            emitted_id.starts_with("fc_bad_1_") && emitted_id.len() <= MAX_TOOL_CALL_ID_LEN,
            "call_id sanitized with collision-free hash suffix: {emitted_id}"
        );
        assert_eq!(sig_deltas.len(), 1);
        let key = sig::key_for_account_model("acc-test-1", "gemini-4-carbon");
        let unpacked = sig::unwrap_with_thinking(&key, "step one", &sig_deltas[0])
            .expect("signature bound to thinking text");
        assert_eq!(unpacked.sig, "google-thought-sig");
        let scope = CallSigScope {
            account_id: "acc-test-1".into(),
            upstream_model: "gemini-4-carbon".into(),
            ..Default::default()
        };
        let cached = cache
            .get_scoped(&scope, "ls", emitted_id)
            .expect("function_call signature cached");
        assert_eq!(cached.call_sig.as_deref(), Some("google-fc-sig"));

        // 2) emit_thinking = false: thought_sig AND call_sig both cached for next tool turn (S5!)
        let cache2 = Arc::new(CallSigCache::default());
        let mut p2 = params_for(ep);
        p2.emit_thinking = false;
        p2.call_sig_cache = Some(Arc::clone(&cache2));
        let mut s2 = open_interactions_stream(p2).await.unwrap();
        while let Some(item) = s2.next().await {
            item.expect("stream ok");
        }
        let cached2 = cache2
            .get_scoped(&scope, "ls", emitted_id)
            .expect("thought_sig cached when emit_thinking=false");
        assert_eq!(cached2.thought_sig.as_deref(), Some("google-thought-sig"));
        assert_eq!(cached2.call_sig.as_deref(), Some("google-fc-sig"));
    }

    #[tokio::test]
    async fn eof_flushes_trailing_completed_event_without_newlines() {
        let app = Router::new().route(
            "/interactions",
            post(|| async {
                let body = concat!(
                    "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"model_output\"}}\n\n",
                    "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
                    "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                    "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"completed\",\"usage\":{\"total_input_tokens\":100,\"total_cached_tokens\":20,\"total_output_tokens\":5,\"total_thought_tokens\":0}}}"
                );
                (StatusCode::OK, [("content-type", "text/event-stream")], body)
            }),
        );
        let endpoint = spawn(app).await;
        let mut s = open_interactions_stream(params_for(endpoint)).await.unwrap();
        let mut saw_stop = false;
        let mut usage = None;
        while let Some(item) = s.next().await {
            match item.expect("stream must succeed") {
                StreamItem::Usage(u) => usage = Some(u),
                StreamItem::Sse(ev) if ev.event == "message_stop" => saw_stop = true,
                _ => {}
            }
        }
        assert!(saw_stop);
        let u = usage.expect("usage emitted");
        assert_eq!(u.input_tokens, 100);
        assert_eq!(u.cache_read_tokens, 20);
        assert_eq!(u.output_tokens, 5);
    }

    #[tokio::test]
    async fn midstream_error_closes_open_active_steps_before_yielding_error() {
        let app = Router::new().route(
            "/interactions",
            post(|| async {
                let sse = concat!(
                    "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"model_output\"}}\n\n",
                    "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"partial\"}}\n\n",
                    "data: {\"event_type\":\"error\",\"error\":{\"code\":\"OVERLOADED\",\"message\":\"busy\"}}\n\n"
                );
                (StatusCode::OK, [("content-type", "text/event-stream")], sse)
            }),
        );
        let ep = spawn(app).await;
        let mut s = open_interactions_stream(params_for(ep)).await.unwrap();
        let mut closed = Vec::new();
        let mut got_err = None;
        while let Some(item) = s.next().await {
            match item {
                Ok(StreamItem::Sse(ev)) if ev.event == "content_block_stop" => {
                    closed.push(ev.data["index"].as_u64().unwrap());
                }
                Err(e) => {
                    got_err = Some(e);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(closed, vec![0], "open step 0 must be closed before stream error");
        assert_eq!(got_err.unwrap().kind, UpstreamErrorKind::Overloaded);
    }

    #[tokio::test]
    async fn silent_empty_output_respects_stop_sequences_thinking_only_and_multi_account_guard() {
        let app = Router::new()
            .route(
                "/silent-empty",
                post(|| async {
                    let sse = concat!(
                        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"future_output\"}}\n\n",
                        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"content\",\"text\":\"hidden\"}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"completed\",\"usage\":{\"total_input_tokens\":120,\"total_output_tokens\":42}}}\n\n"
                    );
                    (StatusCode::OK, [("content-type", "text/event-stream")], sse)
                }),
            )
            .route(
                "/thought-only-nonzero-output",
                post(|| async {
                    let sse = concat!(
                        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"thought\"}}\n\n",
                        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"thought_summary\",\"content\":{\"type\":\"text\",\"text\":\"deep thought\"}}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"completed\",\"usage\":{\"total_input_tokens\":100,\"total_output_tokens\":4,\"total_thought_tokens\":30}}}\n\n"
                    );
                    (StatusCode::OK, [("content-type", "text/event-stream")], sse)
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let g = Arc::new(ProtocolGuard::new("opencode/2.5.1", false));

        // 1) stop_sequences -> ignored cleanly, never trips
        let mut p_stop = params_for(format!("http://{addr}/silent-empty"));
        p_stop.has_stop_sequences = true;
        p_stop.guard = Some(Arc::clone(&g));
        let mut s_stop = open_interactions_stream(p_stop).await.unwrap();
        while let Some(item) = s_stop.next().await {
            item.expect("stop_sequences empty output must complete cleanly");
        }
        assert!(!g.is_tripped());

        // 2) thinking-only output -> ignored cleanly, never trips
        let mut p_think = params_for(format!("http://{addr}/thought-only-nonzero-output"));
        p_think.guard = Some(Arc::clone(&g));
        let mut s_think = open_interactions_stream(p_think).await.unwrap();
        while let Some(item) = s_think.next().await {
            item.expect("thinking-only output must complete cleanly");
        }
        assert!(!g.is_tripped());

        // 3) Genuine suspect silent empty output: 1st account returns EmptyResponse without bricking pool
        let mut p1 = params_for(format!("http://{addr}/silent-empty"));
        p1.account_id = "acc-1".into();
        p1.guard = Some(Arc::clone(&g));
        let mut s1 = open_interactions_stream(p1).await.unwrap();
        let mut err1 = None;
        while let Some(item) = s1.next().await {
            if let Err(e) = item {
                err1 = Some(e);
                break;
            }
        }
        assert_eq!(err1.unwrap().kind, UpstreamErrorKind::EmptyResponse);
        assert!(!g.is_tripped());

        // 4) 2nd distinct account hitting silent empty output latches global guard!
        let mut p2 = params_for(format!("http://{addr}/silent-empty"));
        p2.account_id = "acc-2".into();
        p2.guard = Some(Arc::clone(&g));
        let mut s2 = open_interactions_stream(p2).await.unwrap();
        let mut err2 = None;
        while let Some(item) = s2.next().await {
            if let Err(e) = item {
                err2 = Some(e);
                break;
            }
        }
        let e2 = err2.expect("2nd distinct account must trip guard");
        assert_eq!(e2.kind, UpstreamErrorKind::GuardBlocked);
        assert!(e2.message.contains("code=empty_output_schema_drift"));
        assert!(g.is_tripped());
    }

    #[tokio::test]
    async fn status_update_token_before_delta_continues_cleanly_and_preserves_ordered_body_json() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen_raw_bodies = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let app = Router::new()
            .route(
                "/interactions",
                post({
                    let calls = Arc::clone(&calls);
                    let seen = Arc::clone(&seen_raw_bodies);
                    move |raw: String| {
                        let calls = Arc::clone(&calls);
                        let seen = Arc::clone(&seen);
                        async move {
                            seen.lock().push(raw.clone());
                            let body: Value = serde_json::from_str(&raw).unwrap();
                            let n = calls.fetch_add(1, Ordering::SeqCst);
                            let sse = if n == 0 {
                                concat!(
                                    "data: {\"event_type\":\"interaction.status_update\",\"interaction\":{\"status\":\"in_progress\",\"continuation_token\":\"tok-early\"}}\n\n",
                                    "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"model_output\"}}\n\n",
                                    "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"part1\"}}\n\n",
                                    "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                                    "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"requires_continuation\",\"continuation_token\":\"tok-early\",\"usage\":{\"total_input_tokens\":0,\"total_cached_tokens\":0,\"total_output_tokens\":10,\"total_thought_tokens\":0}}}\n\n"
                                )
                            } else {
                                assert_eq!(body["continuation_token"], "tok-early");
                                concat!(
                                    "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"function_call\",\"id\":\"fc_str\",\"name\":\"my_fn\",\"arguments\":\"{\\\"k\\\":1}\"}}\n\n",
                                    "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                                    "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"completed\",\"usage\":{\"total_input_tokens\":50,\"total_cached_tokens\":80,\"total_output_tokens\":15,\"total_thought_tokens\":5}}}\n\n"
                                )
                            };
                            (StatusCode::OK, [("content-type", "text/event-stream")], sse)
                        }
                    }
                }),
            );

        let ep = spawn(app).await;
        let mut p = params_for(ep);
        p.body_json = Some(r#"{"model":"gemini-4-carbon","input":[],"stream":true,"store":false}"#.into());
        let mut s = open_interactions_stream(p).await.unwrap();
        let mut usage = None;
        while let Some(item) = s.next().await {
            if let StreamItem::Usage(u) = item.expect("continuation must succeed") {
                usage = Some(u);
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let bodies = seen_raw_bodies.lock();
        assert!(bodies[0].starts_with(r#"{"model":"gemini-4-carbon","input""#));
        assert!(bodies[1].starts_with(r#"{"model":"gemini-4-carbon","input""#));
        assert!(bodies[1].ends_with(r#","continuation_token":"tok-early"}"#));
        let u = usage.expect("usage");
        assert_eq!(u.input_tokens, 50);
        assert_eq!(u.cache_read_tokens, 50);
        assert_eq!(u.output_tokens, 30);
    }

    #[tokio::test]
    async fn hop0_503_502_and_timeout_delivery_semantics() {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/s503",
                post(|State(calls): State<Arc<AtomicUsize>>| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::SERVICE_UNAVAILABLE, "{\"error\":{\"code\":503,\"message\":\"overloaded\"}}").into_response()
                }),
            )
            .route(
                "/s502",
                post(|State(calls): State<Arc<AtomicUsize>>| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::BAD_GATEWAY, "{\"error\":{\"code\":502,\"message\":\"bad gateway\"}}").into_response()
                }),
            )
            .route(
                "/slow",
                post(|| async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    StatusCode::OK
                }),
            )
            .with_state(calls.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let e503 = open_interactions_stream(params_for(format!("http://{addr}/s503")))
            .await
            .err()
            .expect("503 err");
        assert_eq!(e503.kind, UpstreamErrorKind::Overloaded);
        assert_eq!(e503.delivery, RequestDelivery::NotSubmitted);

        let e502 = open_interactions_stream(params_for(format!("http://{addr}/s502")))
            .await
            .err()
            .expect("502 err");
        assert_eq!(e502.kind, UpstreamErrorKind::ServerError);
        assert_eq!(e502.delivery, RequestDelivery::Unknown);

        let mut p_slow = params_for(format!("http://{addr}/slow"));
        p_slow.request_timeout = Some(Duration::from_millis(80));
        let e_to = open_interactions_stream(p_slow).await.err().expect("timeout");
        assert_eq!(e_to.kind, UpstreamErrorKind::Network);
        assert_eq!(e_to.delivery, RequestDelivery::Unknown);
    }

    #[test]
    fn empty_sse_data_lines_count_toward_buffer_limit() {
        let mut buf = String::new();
        let mut has_data = false;
        assert!(push_sse_data_line(&mut buf, &mut has_data, "", 3).is_ok());
        for expected_len in 1..=3 {
            assert!(push_sse_data_line(&mut buf, &mut has_data, "", 3).is_ok());
            assert_eq!(buf.len(), expected_len);
        }
        assert!(push_sse_data_line(&mut buf, &mut has_data, "", 3).is_err());
    }

    #[tokio::test]
    async fn transient_drop_reconnect_uses_jittered_backoff_and_resumes_continuation() {
        use axum::body::Body;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Instant;

        let calls = Arc::new(AtomicUsize::new(0));
        let drop_time = Arc::new(parking_lot::Mutex::new(Option::<Instant>::None));
        let resume_time = Arc::new(parking_lot::Mutex::new(Option::<Instant>::None));
        let app = Router::new()
            .route(
                "/drop",
                post({
                    let calls = Arc::clone(&calls);
                    let drop_time = Arc::clone(&drop_time);
                    let resume_time = Arc::clone(&resume_time);
                    move |body: String| {
                        let calls = Arc::clone(&calls);
                        let drop_time = Arc::clone(&drop_time);
                        let resume_time = Arc::clone(&resume_time);
                        async move {
                            let n = calls.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                // Emit continuation_token via status_update (no content progress yet), then drop stream mid-body
                                let drop_time_inner = Arc::clone(&drop_time);
                                let s = async_stream::stream! {
                                    yield Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from_static(
                                        b"data: {\"event_type\":\"interaction.status_update\",\"status\":\"in_progress\",\"continuation_token\":\"tok-resume-1\"}\n\n",
                                    ));
                                    tokio::time::sleep(Duration::from_millis(10)).await;
                                    *drop_time_inner.lock() = Some(Instant::now());
                                    yield Err(std::io::Error::new(
                                        std::io::ErrorKind::ConnectionReset,
                                        "simulated drop",
                                    ));
                                };
                                (
                                    StatusCode::OK,
                                    [("content-type", "text/event-stream")],
                                    Body::from_stream(s),
                                )
                                    .into_response()
                            } else {
                                *resume_time.lock() = Some(Instant::now());
                                assert!(
                                    body.contains("\"continuation_token\":\"tok-resume-1\""),
                                    "reconnect hop must carry continuation_token: {body}"
                                );
                                let sse = concat!(
                                    "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"model_output\"}}\n\n",
                                    "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"resumed!\"}}\n\n",
                                    "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                                    "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"completed\",\"usage\":{\"total_input_tokens\":5,\"total_output_tokens\":2}}}\n\n"
                                );
                                (
                                    StatusCode::OK,
                                    [("content-type", "text/event-stream")],
                                    sse,
                                )
                                    .into_response()
                            }
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut s = open_interactions_stream(StreamParams {
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            endpoint: format!("http://{addr}/drop"),
            access_token: "at".into(),
            user_agent: "opencode/2.5.1".into(),
            account_id: "acc-drop".into(),
            request_key: String::new(),
            upstream_model: "gemini-4-hydrogen".into(),
            request_model: "gemini-4-hydrogen".into(),
            body: json!({"model": "gemini-4-hydrogen", "input": []}),
            body_json: Some("{\"model\":\"gemini-4-hydrogen\",\"input\":[]}".into()),
            emit_thinking: false,
            sig_key: [3u8; 32],
            tool_name_reverse: HashMap::new(),
            guard: None,
            call_sig_cache: None,
            call_sig_scope: None,
            has_stop_sequences: false,
            low_max_tokens: false,
            request_timeout: Some(Duration::from_secs(5)),
        })
        .await
        .expect("stream open");

        let mut saw_text = String::new();
        while let Some(item) = s.next().await {
            if let StreamItem::Sse(ev) = item.expect("resumed stream succeeds") {
                if ev.event == "content_block_delta" {
                    if let Some(t) = ev.data.pointer("/delta/text").and_then(Value::as_str) {
                        saw_text.push_str(t);
                    }
                }
            }
        }
        assert_eq!(saw_text, "resumed!");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let t_drop = drop_time.lock().expect("drop timestamp recorded");
        let t_resume = resume_time.lock().expect("resume timestamp recorded");
        // Phase 3.3: backoff in test mode is jitter_duration_25pct(15ms) -> 11..=19ms (never 0ms!)
        let gap = t_resume.saturating_duration_since(t_drop);
        assert!(
            gap >= Duration::from_millis(10),
            "expected non-zero jittered reconnect backoff after drop, got {gap:?}"
        );
    }

    #[tokio::test]
    async fn parallel_colliding_tool_ids_stay_unique_and_open_tool_continuation_aborts_and_fragmented_sse_parses() {
        use axum::body::Body;

        let app = Router::new()
            .route(
                "/parallel-ids",
                post(|| async {
                    // M9: fc:a, fc/a, fc_a AND duplicate fc_dup must all emit strictly distinct IDs!
                    let sse = concat!(
                        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"function_call\",\"id\":\"fc:a\",\"name\":\"t1\",\"signature\":\"sig1\"}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":0}\n\n",
                        "data: {\"event_type\":\"step.start\",\"index\":1,\"step\":{\"type\":\"function_call\",\"id\":\"fc/a\",\"name\":\"t1\",\"signature\":\"sig2\"}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":1}\n\n",
                        "data: {\"event_type\":\"step.start\",\"index\":2,\"step\":{\"type\":\"function_call\",\"id\":\"fc_a\",\"name\":\"t1\",\"signature\":\"sig3\"}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":2}\n\n",
                        "data: {\"event_type\":\"step.start\",\"index\":3,\"step\":{\"type\":\"function_call\",\"id\":\"fc_dup\",\"name\":\"t1\",\"signature\":\"sig4\"}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":3}\n\n",
                        "data: {\"event_type\":\"step.start\",\"index\":4,\"step\":{\"type\":\"function_call\",\"id\":\"fc_dup\",\"name\":\"t1\",\"signature\":\"sig5\"}}\n\n",
                        "data: {\"event_type\":\"step.stop\",\"index\":4}\n\n",
                        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"requires_action\",\"usage\":{\"total_input_tokens\":10,\"total_output_tokens\":5}}}\n\n"
                    );
                    // L2: Feed 1 byte per chunk to stress incremental scan_pos newline scanning
                    let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = sse
                        .as_bytes()
                        .chunks(1)
                        .map(|b| Ok(bytes::Bytes::copy_from_slice(b)))
                        .collect();
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        Body::from_stream(futures::stream::iter(chunks)),
                    )
                }),
            )
            .route(
                "/open-fc-cont",
                post(|| async {
                    // M12: function_call started with partial args, NOT stopped before requires_continuation!
                    let sse = concat!(
                        "data: {\"event_type\":\"step.start\",\"index\":0,\"step\":{\"type\":\"function_call\",\"id\":\"fc_open\",\"name\":\"bash\"}}\n\n",
                        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"arguments_delta\",\"arguments\":\"{\\\"cmd\\\":\"}}\n\n",
                        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"requires_continuation\",\"continuation_token\":\"tok-bad\",\"usage\":{\"total_input_tokens\":10,\"total_output_tokens\":5}}}\n\n"
                    );
                    (StatusCode::OK, [("content-type", "text/event-stream")], sse)
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // 1) M9 + L2: 5 distinct tool_use IDs and 5 distinct cached signatures
        let cache = Arc::new(CallSigCache::default());
        let mut p1 = params_for(format!("http://{addr}/parallel-ids"));
        p1.call_sig_cache = Some(Arc::clone(&cache));
        let mut s1 = open_interactions_stream(p1).await.unwrap();
        let mut ids = Vec::new();
        while let Some(item) = s1.next().await {
            if let StreamItem::Sse(ev) = item.expect("fragmented stream ok") {
                if ev.event == "content_block_start" && ev.data["content_block"]["type"] == "tool_use" {
                    ids.push(ev.data["content_block"]["id"].as_str().unwrap().to_string());
                }
            }
        }
        assert_eq!(ids.len(), 5);
        let unique: HashSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), 5, "all emitted tool_use IDs must be strictly unique: {ids:?}");
        assert_eq!(cache.len(), 5, "all 5 distinct tool call signatures must be preserved");

        // 2) M12: requires_continuation with an open function_call aborts with UpstreamCut + ServerError (no bogus stop!)
        let mut s2 = open_interactions_stream(params_for(format!("http://{addr}/open-fc-cont")))
            .await
            .unwrap();
        let mut saw_block_stop = false;
        let mut saw_cut = false;
        let mut err = None;
        while let Some(item) = s2.next().await {
            match item {
                Ok(StreamItem::Sse(ev)) if ev.event == "content_block_stop" => saw_block_stop = true,
                Ok(StreamItem::UpstreamCut) => saw_cut = true,
                Err(e) => {
                    err = Some(e);
                    break;
                }
                _ => {}
            }
        }
        assert!(!saw_block_stop, "incomplete tool_use must NOT receive bogus content_block_stop");
        assert!(saw_cut, "incomplete tool_use continuation abort must signal UpstreamCut");
        let e = err.expect("must fail with ServerError");
        assert_eq!(e.kind, UpstreamErrorKind::ServerError);
    }
}
