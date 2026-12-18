use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures::{Stream, StreamExt};
use serde_json::Value;
use tokio::sync::OwnedMutexGuard;

use super::super::http::HttpBodyStream;
use super::super::stream::{
    rate_limits_from_event, rate_limits_from_headers, structured_error_status, usage_from_completed,
    RateLimitSnapshot, SseDecoder, SseEvent, Usage,
};
use super::super::ws::WsConnection;
use super::super::{http, TransportError};
use super::{
    build_prewarm, build_ws_request, effective_stream_idle_timeout, guard_outbound_frame,
    incremental_input, is_upgrade_required_426, prewarm_total_timeout, read_bounded_http_error,
    record_rendered_payload, refresh_ws_stream_start_ms, request_is_lite,
    sanitize_functions_namespace_event, sanitize_metadata_event, should_skip_http_fallback,
    turn_state_from_event, with_turn_state, CodexSessionManager, LastResponse, SessionKey,
    SessionOutcome, SessionRequest, SessionTransport, PREWARM_MAX_BYTES, PREWARM_MAX_FRAMES,
    TRANSIENT_HTTP_FALLBACK_TTL, UPGRADE_426_HTTP_FALLBACK_TTL,
};
use crate::rewrite::{encode_http_body, rewrite_with_options, TargetTransport};

/// HTTP 流式收到 `response.completed` 后等待压缩流自然 EOF（触发 `zstd::finish()`）的最长宽限。
const HTTP_POST_COMPLETED_EOF_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

pub struct SessionStream {
    guard: Option<OwnedMutexGuard<CodexSessionManager>>,
    key: SessionKey,
    request: SessionRequest,
    active: Option<ActiveTurn>,
    pending_events: VecDeque<SseEvent>,
    terminal_response: Option<Value>,
    /// 本轮 `response.output_item.done` 逐条收到的输出条目(带 output_index)。
    /// 上游的 `response.completed` 常常带空 `output`(2026-11-20 线上一小时 57/169),
    /// 这时靠它记住上一轮输出,否则增量判断会把「客户端原样重发」误当成连续。
    streamed_output: Vec<(u64, Value)>,
    usage: Option<Usage>,
    rate_limits: Vec<RateLimitSnapshot>,
    turn_state: Option<String>,
    response_headers: Vec<(String, String)>,
    response_headers_observed_at: Option<std::time::SystemTime>,
    transport: SessionTransport,
    upstream_status: u16,
    logical_body: Value,
    started_at: std::time::Instant,
    stream_idle_timeout: std::time::Duration,
    read_deadline: Pin<Box<tokio::time::Sleep>>,
    saw_completed: bool,
    /// HTTP 流需排空至底层 EOF 以触发 `zstd::finish()` 完整性校验；WS 恒为 `true`。
    http_body_eof: bool,
    /// HTTP 响应是否使用了压缩传输（`zstd`/`gzip`）；压缩流在 EOF 宽限到期仍未闭合时必须报错而非记为成功。
    http_compressed: bool,
    http_eof_deadline: Option<Pin<Box<tokio::time::Sleep>>>,
    finished: bool,
    outcome: Option<SessionOutcome>,
    transport_log: &'static str,
    prewarmed: bool,
    input_mode: &'static str,
    input_mode_reason: &'static str,
    has_previous_response: bool,
    /// 单次正式请求中对 `previous_response_not_found` 最多执行 1 次全量恢复（防死循环）。
    retried_previous_not_found: bool,
    /// 单次正式请求中对 `websocket_connection_limit_reached` 最多执行 1 次重连恢复（防死循环）。
    reconnected_conn_limit: bool,
}

enum ActiveTurn {
    WebSocket(Box<WsConnection>),
    Http {
        body: HttpBodyStream,
        decoder: SseDecoder,
        ready: VecDeque<SseEvent>,
    },
}

impl CodexSessionManager {
    /// 启动一轮并等到首个事件。线程锁由返回的流持有，直到完成或断开。
    pub async fn stream(
        manager: Arc<tokio::sync::Mutex<Self>>,
        request: SessionRequest,
    ) -> Result<SessionStream, TransportError> {
        let mut guard = manager.lock_owned().await;
        guard.touch();
        guard.reap_idle_connections().await;
        let key = SessionKey {
            account_id: request.account_id.clone(),
            thread_id: request.thread_id.clone(),
        };
        let force_http = guard
            .sessions
            .get(&key)
            .is_some_and(super::SessionState::is_http_fallback_active);
        if force_http {
            return SessionStream::start_http(guard, key, request).await;
        }
        if let Some(state) = guard.sessions.get_mut(&key) {
            state.clear_http_fallback();
        }

        // 一旦正式帧已写出（written=true），即使在首事件前断连也绝不静默重放（防重复推理），
        // 统一返回 RequestWritten 交由上层按送达未知处理；瞬态建连/预热失败按 `websocket_retries`
        // 重试 WS，耗尽后再回退 HTTP（426 立即回退，401/402/403/429/LocalSchema 直接返回）。
        let max_attempts = guard.config.websocket_retries.saturating_add(1);
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match SessionStream::start_websocket(guard, key.clone(), request.clone()).await {
                Ok(stream) => return Ok(stream),
                Err((_guard, error, true)) => {
                    return Err(TransportError::RequestWritten(Box::new(error)));
                }
                Err((mut g, error, false)) => {
                    if matches!(error, TransportError::LocalSchema(_)) {
                        return Err(error);
                    }
                    let state = g.sessions.entry(key.clone()).or_default();
                    if should_skip_http_fallback(&error) {
                        tracing::warn!(
                            thread = %key.thread_id,
                            "codex 上游拒绝请求或返回 401/402/403/429，直接返回不触发 HTTP 回退: {error}"
                        );
                        state.connection = None;
                        state.handshake_routing_hint = None;
                        state.last_request = None;
                        state.last_response = None;
                        return Err(error);
                    }
                    let upgrade_426 = is_upgrade_required_426(&error);
                    if !upgrade_426 {
                        state.failures += 1;
                    }
                    state.connection = None;
                    state.handshake_routing_hint = None;
                    state.last_request = None;
                    state.last_response = None;
                    if upgrade_426 {
                        tracing::warn!(
                            thread = %key.thread_id,
                            "codex WebSocket 收到 426 Upgrade Required，立即回退 HTTP: {error}"
                        );
                        state.set_http_fallback(UPGRADE_426_HTTP_FALLBACK_TTL);
                        return SessionStream::start_http(g, key, request).await;
                    }
                    if attempt < max_attempts {
                        tracing::warn!(
                            thread = %key.thread_id,
                            attempt,
                            max_attempts,
                            failures = state.failures,
                            "codex WebSocket 建立瞬态失败，准备重试 WS: {error}"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(
                            (attempt as u64 * 100).min(300),
                        ))
                        .await;
                        guard = g;
                        continue;
                    }
                    tracing::warn!(
                        thread = %key.thread_id,
                        attempt,
                        failures = state.failures,
                        "codex WebSocket 重试耗尽，切换有界 TTL HTTP 回退: {error}"
                    );
                    state.set_http_fallback(TRANSIENT_HTTP_FALLBACK_TTL);
                    return SessionStream::start_http(g, key, request).await;
                }
            }
        }
    }
}

impl SessionStream {
    async fn start_websocket(
        mut guard: OwnedMutexGuard<CodexSessionManager>,
        key: SessionKey,
        request: SessionRequest,
    ) -> Result<Self, (OwnedMutexGuard<CodexSessionManager>, TransportError, bool)> {
        let started_at = std::time::Instant::now();
        let config = guard.config.clone();
        let endpoints = guard.endpoints.clone();
        let rewrite_opts = guard.rewrite_options();
        let allow_fast_tier = guard.allow_fast_tier();
        let rendered_payload = request
            .rendered_payload
            .clone()
            .unwrap_or_else(|| guard.rendered_payload());
        let logical_body = match serde_json::from_str::<Value>(&request.body) {
            Ok(body) => body,
            Err(error) => return Err((guard, TransportError::Json(error), false)),
        };
        let desired_routing_hint = super::body_routing_hint(&logical_body);
        let state = guard.sessions.entry(key.clone()).or_default();
        if state.connection.is_some() && state.handshake_routing_hint != desired_routing_hint {
            if let Some(mut old) = state.connection.take() {
                old.close().await;
            }
            state.handshake_routing_hint = None;
            state.last_request = None;
            state.last_response = None;
        }
        let needs_connection = state
            .connection
            .as_ref()
            .is_none_or(|connection| connection.is_closed());
        let had_connection = !needs_connection;
        let mut rate_limits = Vec::new();
        let stream_idle_timeout = effective_stream_idle_timeout(config.idle_timeout, &logical_body);
        let is_lite = request_is_lite(&logical_body);

        if needs_connection {
            // 新建 WS 连接（含从 HTTP 回退恢复）：绝不复用上一轮 HTTP/旧连接算出的增量后缀。
            // 对齐官方 0.178.0 `startup_prewarm.rs:561-570`：
            // - 握手头恒携带 `request_kind: "prewarm", turn_id: ""`；
            // - `codex_exec` 非交互模式命中 `warmup_claimed` (`reason="consumer"`)，跳过推测性 `generate: false` 预热帧，直接发完整首轮；
            // - `codex-tui` / `codex_desktop` 发送 `generate: false` 预热帧，再发跳过预热前缀的正式帧。
            let skip_speculative_prewarm = request.identity.originator == "codex_exec";
            let prewarm = match build_prewarm(&request.body, &logical_body) {
                Ok(prewarm) => prewarm,
                Err(error) => return Err((guard, error, false)),
            };
            let headers = with_turn_state(&request, state);
            // P1 #7：在 WsConnection::connect 之前先构建并校验预热帧与正式帧，
            // 确保任何本地出站 schema 违规零建连、零握手元数据外发，并独立归类为 LocalSchema。
            let handshake = match rewrite_with_options(
                &prewarm,
                &headers,
                TargetTransport::WsHandshake,
                &request.identity,
                &request.account_id,
                &request.access_token,
                &rewrite_opts,
            ) {
                Ok(handshake) => handshake,
                Err(error) => return Err((guard, error.into(), false)),
            };
            let prewarm_frame = if skip_speculative_prewarm {
                None
            } else {
                let frame = match rewrite_with_options(
                    &prewarm,
                    &headers,
                    TargetTransport::WsFrame,
                    &request.identity,
                    &request.account_id,
                    &request.access_token,
                    &rewrite_opts,
                ) {
                    Ok(frame) => frame,
                    Err(error) => return Err((guard, error.into(), false)),
                };
                if let Err(error) = guard_outbound_frame(
                    &frame.body,
                    true,
                    is_lite,
                    rewrite_opts.analytics_enabled,
                    allow_fast_tier,
                ) {
                    return Err((guard, error, false));
                }
                Some(frame)
            };
            let formal_preflight_value = match build_ws_request(
                &request.body,
                &logical_body,
                None,
                None,
                !skip_speculative_prewarm,
                state.turn_state.as_deref(),
            ) {
                Ok(frame) => frame,
                Err(error) => return Err((guard, error, false)),
            };
            let formal_preflight = match rewrite_with_options(
                &formal_preflight_value,
                &headers,
                TargetTransport::WsFrame,
                &request.identity,
                &request.account_id,
                &request.access_token,
                &rewrite_opts,
            ) {
                Ok(frame) => frame,
                Err(error) => return Err((guard, error.into(), false)),
            };
            if let Err(error) = guard_outbound_frame(
                &formal_preflight.body,
                false,
                is_lite,
                rewrite_opts.analytics_enabled,
                allow_fast_tier,
            ) {
                return Err((guard, error, false));
            }
            let mut connection = match WsConnection::connect(
                &endpoints.websocket_url,
                handshake.headers,
                &config,
            )
            .await
            {
                Ok(connection) => connection,
                Err(error) => return Err((guard, error, false)),
            };
            // P2 #4：WS 握手一返回立即记录观测时间戳（早于预热），避免预热期间的新配额拒绝对撞旧握手头。
            let handshake_observed_at = std::time::SystemTime::now();
            state.turn_state = connection
                .turn_state
                .clone()
                .or_else(|| state.turn_state.clone());
            rate_limits.extend(rate_limits_from_headers(&connection.response_headers));
            log_rate_limits("响应头", &rate_limits);

            let (previous_response_id, did_prewarm, input_mode_reason) =
                if let Some(prewarm_frame) = prewarm_frame {
                    // 对齐官方 `0.178.0` 实包时序：101 握手完成后再刷新预热帧的 `x-codex-ws-stream-request-start-ms`。
                    let prewarm_body = match refresh_ws_stream_start_ms(&prewarm_frame.body) {
                        Ok(body) => body,
                        Err(error) => return Err((guard, error, false)),
                    };
                    record_rendered_payload(&rendered_payload, &prewarm_body);
                    // P2 #8：预热的发送与接收共享同一绝对截止时间（直通 WS actor 写入截止）。
                    let prewarm_deadline =
                        tokio::time::Instant::now() + prewarm_total_timeout(config.idle_timeout);
                    if let Err(error) = connection
                        .send_text_with_deadline(prewarm_body, prewarm_deadline)
                        .await
                    {
                        return Err((guard, error, false));
                    }
                    let prewarm_response = match tokio::time::timeout_at(
                        prewarm_deadline,
                        read_prewarm(&mut connection, &config, prewarm_deadline),
                    )
                    .await
                    {
                        Ok(Ok(response)) => response,
                        Ok(Err(error)) => return Err((guard, error, false)),
                        Err(_) => return Err((guard, TransportError::Timeout, false)),
                    };
                    state.turn_state = prewarm_response
                        .turn_state
                        .or_else(|| state.turn_state.clone());
                    rate_limits.extend(prewarm_response.rate_limits);
                    let prev_id = Some(prewarm_response.response_id.clone());
                    state.last_response = Some(LastResponse {
                        response_id: prewarm_response.response_id,
                        output_items: prewarm_response.output_items,
                    });
                    (prev_id, true, "预热后的首轮正式请求")
                } else {
                    state.last_response = None;
                    (None, false, "codex_exec 跳过推测预热")
                };
            state.response_headers = connection.response_headers.clone();
            state.handshake_observed_at = Some(handshake_observed_at);
            state.handshake_routing_hint = desired_routing_hint;
            state.last_request = None;
            let frame_value = match build_ws_request(
                &request.body,
                &logical_body,
                previous_response_id.clone(),
                None,
                did_prewarm,
                state.turn_state.as_deref(),
            ) {
                Ok(frame) => frame,
                Err(error) => return Err((guard, error, false)),
            };
            let headers = with_turn_state(&request, state);
            let frame = match rewrite_with_options(
                &frame_value,
                &headers,
                TargetTransport::WsFrame,
                &request.identity,
                &request.account_id,
                &request.access_token,
                &rewrite_opts,
            ) {
                Ok(frame) => frame,
                Err(error) => return Err((guard, error.into(), false)),
            };
            if let Err(error) = guard_outbound_frame(
                &frame.body,
                false,
                is_lite,
                rewrite_opts.analytics_enabled,
                allow_fast_tier,
            ) {
                return Err((guard, error, false));
            }
            record_rendered_payload(&rendered_payload, &frame.body);
            if let Err(error) = connection.send_text(frame.body, config.idle_timeout).await {
                return Err((guard, error, true));
            }
            let response_headers = connection.response_headers.clone();
            let turn_state = state.turn_state.clone();
            let mut stream = Self {
                guard: Some(guard),
                key,
                request,
                active: Some(ActiveTurn::WebSocket(Box::new(connection))),
                pending_events: VecDeque::new(),
                terminal_response: None,
                streamed_output: Vec::new(),
                usage: None,
                rate_limits,
                turn_state,
                response_headers,
                response_headers_observed_at: Some(handshake_observed_at),
                transport: SessionTransport::WebSocket,
                upstream_status: 101,
                logical_body,
                started_at,
                stream_idle_timeout,
                read_deadline: Box::pin(tokio::time::sleep(stream_idle_timeout)),
                saw_completed: false,
                http_body_eof: true,
                http_compressed: false,
                http_eof_deadline: None,
                finished: false,
                outcome: None,
                transport_log: "ws 新建",
                prewarmed: did_prewarm,
                input_mode: "full",
                input_mode_reason,
                has_previous_response: previous_response_id.is_some(),
                retried_previous_not_found: false,
                reconnected_conn_limit: false,
            };
            let prime_deadline = stream.stream_idle_timeout.saturating_mul(2);
            match tokio::time::timeout(prime_deadline, stream.prime()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    let guard = stream.abort_without_state();
                    return Err((guard, error, true));
                }
                Err(_) => {
                    let guard = stream.abort_without_state();
                    return Err((guard, TransportError::Timeout, true));
                }
            }
            stream.log_start();
            Ok(stream)
        } else {
            let previous = state.last_response.as_ref();
            let after_prewarm = state.last_request.is_none() && previous.is_some();
            let incremental = if after_prewarm {
                None
            } else {
                match (state.last_request.as_ref(), previous) {
                    (Some(previous_request), Some(previous_response)) => incremental_input(
                        previous_request,
                        &previous_response.output_items,
                        &logical_body,
                    )
                    .ok(),
                    _ => None,
                }
            };
            let previous_response_id = if after_prewarm || incremental.is_some() {
                previous.map(|response| response.response_id.clone())
            } else {
                None
            };
            let (input_mode, input_mode_reason) = if after_prewarm {
                ("full", "预热后的首轮正式请求")
            } else if incremental.is_some() {
                ("incremental", "历史前缀连续")
            } else if previous.is_none() {
                ("full", "首轮")
            } else if state.last_request.is_none() {
                ("full", "历史不连续")
            } else if previous_request_model(state, &logical_body) {
                ("full", "换模型或请求属性变化")
            } else {
                if let (Some(previous_request), Some(previous_response)) =
                    (state.last_request.as_ref(), previous)
                {
                    tracing::info!(
                        detail = %super::explain_discontinuity(previous_request, &previous_response.output_items, &logical_body),
                        "codex 本轮无法增量,改发全量"
                    );
                }
                ("full", "历史不连续")
            };
            let frame_value = match build_ws_request(
                &request.body,
                &logical_body,
                previous_response_id.clone(),
                incremental,
                after_prewarm,
                state.turn_state.as_deref(),
            ) {
                Ok(frame) => frame,
                Err(error) => return Err((guard, error, false)),
            };
            let headers = with_turn_state(&request, state);
            let frame = match rewrite_with_options(
                &frame_value,
                &headers,
                TargetTransport::WsFrame,
                &request.identity,
                &request.account_id,
                &request.access_token,
                &rewrite_opts,
            ) {
                Ok(frame) => frame,
                Err(error) => return Err((guard, error.into(), false)),
            };
            if let Err(error) = guard_outbound_frame(
                &frame.body,
                false,
                is_lite,
                rewrite_opts.analytics_enabled,
                allow_fast_tier,
            ) {
                return Err((guard, error, false));
            }
            let mut connection = state.connection.take().expect("已检查连接存在");
            state.last_request = None;
            state.last_response = None;
            record_rendered_payload(&rendered_payload, &frame.body);
            if let Err(error) = connection.send_text(frame.body, config.idle_timeout).await {
                return Err((guard, error, true));
            }
            // R1 P2：复用 WS 连接不再重复暴露首次握手时的陈旧响应头，避免用旧额度覆盖新冷却。
            let turn_state = state.turn_state.clone();
            let mut stream = Self {
                guard: Some(guard),
                key,
                request,
                active: Some(ActiveTurn::WebSocket(Box::new(connection))),
                pending_events: VecDeque::new(),
                terminal_response: None,
                streamed_output: Vec::new(),
                usage: None,
                rate_limits,
                turn_state,
                response_headers: Vec::new(),
                response_headers_observed_at: None,
                transport: SessionTransport::WebSocket,
                upstream_status: 101,
                logical_body,
                started_at,
                stream_idle_timeout,
                read_deadline: Box::pin(tokio::time::sleep(stream_idle_timeout)),
                saw_completed: false,
                http_body_eof: true,
                http_compressed: false,
                http_eof_deadline: None,
                finished: false,
                outcome: None,
                transport_log: if had_connection { "ws 复用" } else { "ws 新建" },
                prewarmed: false,
                input_mode,
                input_mode_reason,
                has_previous_response: previous_response_id.is_some(),
                retried_previous_not_found: false,
                reconnected_conn_limit: false,
            };
            let prime_deadline = stream.stream_idle_timeout.saturating_mul(2);
            match tokio::time::timeout(prime_deadline, stream.prime()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    let guard = stream.abort_without_state();
                    return Err((guard, error, true));
                }
                Err(_) => {
                    let guard = stream.abort_without_state();
                    return Err((guard, TransportError::Timeout, true));
                }
            }
            stream.log_start();
            Ok(stream)
        }
    }

    async fn start_http(
        mut guard: OwnedMutexGuard<CodexSessionManager>,
        key: SessionKey,
        request: SessionRequest,
    ) -> Result<Self, TransportError> {
        let started_at = std::time::Instant::now();
        let config = guard.config.clone();
        let endpoints = guard.endpoints.clone();
        let rewrite_opts = guard.rewrite_options();
        let allow_fast_tier = guard.allow_fast_tier();
        let rendered_payload = request
            .rendered_payload
            .clone()
            .unwrap_or_else(|| guard.rendered_payload());
        let state = guard.sessions.entry(key.clone()).or_default();
        let logical_body: Value = serde_json::from_str(&request.body)?;
        let stream_idle_timeout = effective_stream_idle_timeout(config.idle_timeout, &logical_body);
        let mut headers = with_turn_state(&request, state);
        let is_lite = request_is_lite(&logical_body);
        if is_lite
            && !headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("x-openai-internal-codex-responses-lite"))
        {
            headers.push((
                "x-openai-internal-codex-responses-lite".to_owned(),
                "true".to_owned(),
            ));
        }
        let http_body = super::render_http_body(&request.body)?;
        let rewritten = rewrite_with_options(
            &http_body,
            &headers,
            TargetTransport::Http,
            &request.identity,
            &request.account_id,
            &request.access_token,
            &rewrite_opts,
        )?;
        guard_outbound_frame(
            &rewritten.body,
            false,
            is_lite,
            rewrite_opts.analytics_enabled,
            allow_fast_tier,
        )?;
        record_rendered_payload(&rendered_payload, &rewritten.body);
        let compressed = encode_http_body(rewritten.body.as_bytes());
        let response = http::post(&endpoints.http_url, rewritten.headers, compressed, &config).await?;
        let status = response.status;
        let turn_state = response.turn_state().map(ToOwned::to_owned);
        let response_headers = response.headers.clone();
        let headers_observed_at = std::time::SystemTime::now();
        let http_compressed = response.header("content-encoding").is_some_and(|enc| {
            let lower = enc.to_ascii_lowercase();
            lower.contains("zstd") || lower.contains("gzip")
        });
        let mut rate_limits = rate_limits_from_headers(&response.headers);
        log_rate_limits("响应头", &rate_limits);
        if !(200..300).contains(&status) {
            let cf_mitigated = response.cf_mitigated().map(ToOwned::to_owned);
            let message = read_bounded_http_error(
                response,
                config.body_read_timeout,
                cf_mitigated.as_deref(),
            )
            .await;
            super::release_http_pin_on_request_error(state, status);
            return Err(TransportError::UpstreamStatus { status, message });
        }
        let body = response.body;
        let mut stream = Self {
            guard: Some(guard),
            key,
            request,
            active: Some(ActiveTurn::Http {
                body,
                decoder: SseDecoder::default(),
                ready: VecDeque::new(),
            }),
            pending_events: VecDeque::new(),
            terminal_response: None,
            streamed_output: Vec::new(),
            usage: None,
            rate_limits: std::mem::take(&mut rate_limits),
            turn_state,
            response_headers,
            response_headers_observed_at: Some(headers_observed_at),
            transport: SessionTransport::Http,
            upstream_status: status,
            logical_body,
            started_at,
            stream_idle_timeout,
            read_deadline: Box::pin(tokio::time::sleep(stream_idle_timeout)),
            saw_completed: false,
            http_body_eof: false,
            http_compressed,
            http_eof_deadline: None,
            finished: false,
            outcome: None,
            transport_log: "http 回退",
            prewarmed: false,
            input_mode: "full",
            input_mode_reason: "HTTP 回退始终发完整请求",
            has_previous_response: false,
            retried_previous_not_found: false,
            reconnected_conn_limit: false,
        };
        match tokio::time::timeout(stream.stream_idle_timeout, stream.prime()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let _guard = stream.abort_without_state();
                // New P1 #5：HTTP 200 SSE 首事件即返回显式上游拒绝（如 401 过期、429 限流、400 校验错），
                // 属于确定性的生成前拒绝，原样返回以保留 401 刷新与配额切号；模糊传输异常仍包 RequestWritten。
                if is_explicit_pre_generation_rejection(&error) {
                    return Err(error);
                }
                return Err(TransportError::RequestWritten(Box::new(error)));
            }
            Err(_) => {
                let _guard = stream.abort_without_state();
                return Err(TransportError::RequestWritten(Box::new(
                    TransportError::Timeout,
                )));
            }
        }
        stream.log_start();
        Ok(stream)
    }

    fn log_start(&self) {
        tracing::info!(
            account = %short_id(&self.request.account_id),
            thread = %short_id(&self.request.thread_id),
            turn = %short_id(&self.request.turn_id),
            transport = self.transport_log,
            prewarmed = self.prewarmed,
            input_mode = self.input_mode,
            reason = self.input_mode_reason,
            has_previous_response = self.has_previous_response,
            upstream_status = self.upstream_status,
            first_event_ms = self.started_at.elapsed().as_millis() as u64,
            "codex 请求收到首个上游事件"
        );
    }

    /// 读到第一个「正式」事件为止(之前的 `codex.rate_limits` 一并缓存)。
    ///
    /// 上游常先推 `codex.rate_limits`,再对 response.create 报 previous_response_not_found /
    /// websocket_connection_limit_reached。这两种要换连接或重发全量,只能在这里(整段 await、
    /// 不会被中途丢弃)做;放到 `poll_next` 里做,重连 await 一挂起 future 就被丢掉、连接已被取走,
    /// 下次读就 panic(2026-11-20 线上 streaming.rs:529)。
    async fn prime(&mut self) -> Result<(), TransportError> {
        loop {
            let event = self.read_event(true).await?;
            let more = event.event_type == "codex.rate_limits";
            self.pending_events.push_back(event);
            if !more {
                return Ok(());
            }
        }
    }

    pub fn response_headers(&self) -> &[(String, String)] {
        &self.response_headers
    }

    /// 仅当本轮响应头来自本次新建 WS 握手或本次 HTTP 响应时返回观测时间；复用 WS 返回 `None`。
    pub fn response_headers_observed_at(&self) -> Option<std::time::SystemTime> {
        self.response_headers_observed_at
    }

    pub fn take_outcome(&mut self) -> Option<SessionOutcome> {
        self.outcome.take()
    }

    /// `recover`:遇到 previous_response_not_found / 连接到龄时是否就地重发或换连接。
    /// 只有被完整 await 的调用方([`Self::prime`])可以传 true;`poll_next` 每次轮询都新建本 future,
    /// 挂起即丢弃,在那里做重连会把连接弄丢,所以传 false、按普通错误交回。
    async fn read_event(&mut self, recover: bool) -> Result<SseEvent, TransportError> {
        let Some(active) = self.active.as_mut() else {
            return Err(TransportError::Protocol("codex 流的上游连接已不存在".to_owned()));
        };
        match active {
            ActiveTurn::WebSocket(_) => {
                let idle_timeout = self.stream_idle_timeout;
                loop {
                    let next = {
                        let Some(ActiveTurn::WebSocket(connection)) = self.active.as_mut() else {
                            return Err(TransportError::Protocol("WS 连接已关闭".to_owned()));
                        };
                        connection.next_text(idle_timeout).await
                    };
                    let Some(text) = next? else {
                        return Err(TransportError::Protocol(
                            WS_CLOSED_BEFORE_COMPLETED.to_owned(),
                        ));
                    };
                    if text.is_empty() {
                        continue;
                    }
                    let mut event = SseEvent::from_json(&text)?;
                    if let Some(ts) = sanitize_metadata_event(&mut event) {
                        self.turn_state = Some(ts);
                    }
                    if !self.request.wrapped_lite_function_names.is_empty() {
                        sanitize_functions_namespace_event(
                            &mut event,
                            &self.request.wrapped_lite_function_names,
                        );
                    }
                    match self.observe_event(&event) {
                        Ok(()) => return Ok(event),
                        Err(TransportError::PreviousResponseNotFound)
                            if recover && !self.retried_previous_not_found =>
                        {
                            self.retried_previous_not_found = true;
                            self.retry_full_on_websocket().await?;
                        }
                        Err(TransportError::WebSocketConnectionLimitReached)
                            if recover && !self.reconnected_conn_limit =>
                        {
                            self.reconnected_conn_limit = true;
                            self.reconnect_websocket().await?;
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            ActiveTurn::Http { body, decoder, ready } => {
                loop {
                    if let Some(mut event) = ready.pop_front() {
                        if let Some(ts) = sanitize_metadata_event(&mut event) {
                            self.turn_state = Some(ts);
                        }
                        if !self.request.wrapped_lite_function_names.is_empty() {
                            sanitize_functions_namespace_event(
                                &mut event,
                                &self.request.wrapped_lite_function_names,
                            );
                        }
                        self.observe_event(&event)?;
                        return Ok(event);
                    }
                    let Some(chunk) = body.next().await else {
                        self.http_body_eof = true;
                        ready.extend(decoder.finish()?);
                        if let Some(mut event) = ready.pop_front() {
                            if let Some(ts) = sanitize_metadata_event(&mut event) {
                                self.turn_state = Some(ts);
                            }
                            if !self.request.wrapped_lite_function_names.is_empty() {
                                sanitize_functions_namespace_event(
                                    &mut event,
                                    &self.request.wrapped_lite_function_names,
                                );
                            }
                            self.observe_event(&event)?;
                            return Ok(event);
                        }
                        return Err(TransportError::Protocol(
                            "HTTP SSE 在 response.completed 前结束".to_owned(),
                        ));
                    };
                    ready.extend(decoder.push(&chunk?)?);
                }
            }
        }
    }

    async fn retry_full_on_websocket(&mut self) -> Result<(), TransportError> {
        let (rewrite_opts, allow_fast_tier) = {
            let guard = self.guard.as_ref().expect("线程锁存在");
            (guard.rewrite_options(), guard.allow_fast_tier())
        };
        let frame_value = build_ws_request(&self.request.body, &self.logical_body, None, None, false, self.turn_state.as_deref())?;
        let retry_state = super::SessionState {
            turn_state: self.turn_state.clone(),
            ..Default::default()
        };
        let headers = with_turn_state(&self.request, &retry_state);
        let frame = rewrite_with_options(
            &frame_value,
            &headers,
            TargetTransport::WsFrame,
            &self.request.identity,
            &self.request.account_id,
            &self.request.access_token,
            &rewrite_opts,
        )?;
        let is_lite = request_is_lite(&self.logical_body);
        guard_outbound_frame(
            &frame.body,
            false,
            is_lite,
            rewrite_opts.analytics_enabled,
            allow_fast_tier,
        )?;
        let rendered_payload = self.request.rendered_payload.clone().unwrap_or_else(|| {
            self.guard
                .as_ref()
                .expect("线程锁存在")
                .rendered_payload()
        });
        record_rendered_payload(&rendered_payload, &frame.body);
        let idle_timeout = self.guard.as_ref().expect("线程锁存在").config.idle_timeout;
        let Some(ActiveTurn::WebSocket(connection)) = self.active.as_mut() else {
            return Err(TransportError::Protocol("重试时 WS 连接不存在".to_owned()));
        };
        connection.send_text(frame.body, idle_timeout).await?;
        self.input_mode = "full";
        self.input_mode_reason = "previous_response_not_found，重发全量";
        self.has_previous_response = false;
        if let Some(guard) = self.guard.as_mut() {
            let state = guard.sessions.entry(self.key.clone()).or_default();
            state.last_request = None;
            state.last_response = None;
        }
        Ok(())
    }

    async fn reconnect_websocket(&mut self) -> Result<(), TransportError> {
        if let Some(ActiveTurn::WebSocket(mut connection)) = self.active.take() {
            connection.close().await;
        }
        let (config, endpoints, rendered_payload, rewrite_opts, allow_fast_tier) = {
            let guard = self.guard.as_ref().expect("线程锁存在");
            (
                guard.config.clone(),
                guard.endpoints.clone(),
                self.request
                    .rendered_payload
                    .clone()
                    .unwrap_or_else(|| guard.rendered_payload()),
                guard.rewrite_options(),
                guard.allow_fast_tier(),
            )
        };
        if let Some(guard) = self.guard.as_mut() {
            let state = guard.sessions.entry(self.key.clone()).or_default();
            state.connection = None;
            state.handshake_routing_hint = None;
            state.last_request = None;
            state.last_response = None;
        }
        let skip_speculative_prewarm = self.request.identity.originator == "codex_exec";
        let prewarm = build_prewarm(&self.request.body, &self.logical_body)?;
        let is_lite = request_is_lite(&self.logical_body);
        let reconnect_state = super::SessionState {
            turn_state: self.turn_state.clone(),
            response_headers: self.response_headers.clone(),
            ..Default::default()
        };
        let headers = with_turn_state(&self.request, &reconnect_state);
        // P1 #7：重连建连前同样先构建并校验预热帧与正式帧。
        let handshake = rewrite_with_options(
            &prewarm,
            &headers,
            TargetTransport::WsHandshake,
            &self.request.identity,
            &self.request.account_id,
            &self.request.access_token,
            &rewrite_opts,
        )?;
        let prewarm_frame = if skip_speculative_prewarm {
            None
        } else {
            let frame = rewrite_with_options(
                &prewarm,
                &headers,
                TargetTransport::WsFrame,
                &self.request.identity,
                &self.request.account_id,
                &self.request.access_token,
                &rewrite_opts,
            )?;
            guard_outbound_frame(
                &frame.body,
                true,
                is_lite,
                rewrite_opts.analytics_enabled,
                allow_fast_tier,
            )?;
            Some(frame)
        };
        let formal_preflight_value = build_ws_request(
            &self.request.body,
            &self.logical_body,
            None,
            None,
            !skip_speculative_prewarm,
            self.turn_state.as_deref(),
        )?;
        let formal_preflight = rewrite_with_options(
            &formal_preflight_value,
            &headers,
            TargetTransport::WsFrame,
            &self.request.identity,
            &self.request.account_id,
            &self.request.access_token,
            &rewrite_opts,
        )?;
        guard_outbound_frame(
            &formal_preflight.body,
            false,
            is_lite,
            rewrite_opts.analytics_enabled,
            allow_fast_tier,
        )?;
        let mut connection =
            WsConnection::connect(&endpoints.websocket_url, handshake.headers, &config).await?;
        let reconnect_observed_at = std::time::SystemTime::now();
        self.turn_state = connection.turn_state.clone().or_else(|| self.turn_state.clone());
        let header_limits = rate_limits_from_headers(&connection.response_headers);
        log_rate_limits("响应头", &header_limits);
        self.rate_limits.extend(header_limits);
        let (previous_response_id, did_prewarm) = if let Some(prewarm_frame) = prewarm_frame {
            let prewarm_body = refresh_ws_stream_start_ms(&prewarm_frame.body)?;
            record_rendered_payload(&rendered_payload, &prewarm_body);
            let prewarm_deadline =
                tokio::time::Instant::now() + prewarm_total_timeout(config.idle_timeout);
            connection
                .send_text_with_deadline(prewarm_body, prewarm_deadline)
                .await?;
            let prewarm_response = tokio::time::timeout_at(
                prewarm_deadline,
                read_prewarm(&mut connection, &config, prewarm_deadline),
            )
            .await
            .map_err(|_| TransportError::Timeout)??;
            self.turn_state = prewarm_response
                .turn_state
                .or_else(|| self.turn_state.clone());
            self.rate_limits.extend(prewarm_response.rate_limits);
            (Some(prewarm_response.response_id), true)
        } else {
            (None, false)
        };
        let frame_value = build_ws_request(
            &self.request.body,
            &self.logical_body,
            previous_response_id.clone(),
            None,
            did_prewarm,
            self.turn_state.as_deref(),
        )?;
        let frame = rewrite_with_options(
            &frame_value,
            &headers,
            TargetTransport::WsFrame,
            &self.request.identity,
            &self.request.account_id,
            &self.request.access_token,
            &rewrite_opts,
        )?;
        guard_outbound_frame(
            &frame.body,
            false,
            is_lite,
            rewrite_opts.analytics_enabled,
            allow_fast_tier,
        )?;
        record_rendered_payload(&rendered_payload, &frame.body);
        connection.send_text(frame.body, config.idle_timeout).await?;
        self.response_headers = connection.response_headers.clone();
        self.response_headers_observed_at = Some(reconnect_observed_at);
        if let Some(guard) = self.guard.as_mut() {
            let state = guard.sessions.entry(self.key.clone()).or_default();
            state.response_headers = self.response_headers.clone();
            state.handshake_observed_at = Some(reconnect_observed_at);
            state.handshake_routing_hint = super::body_routing_hint(&self.logical_body);
        }
        self.active = Some(ActiveTurn::WebSocket(Box::new(connection)));
        self.transport_log = "ws 新建";
        self.prewarmed = did_prewarm;
        self.input_mode = "full";
        self.input_mode_reason = "WS 连接达到时限，新连接发全量";
        self.has_previous_response = previous_response_id.is_some();
        Ok(())
    }

    fn observe_event(&mut self, event: &SseEvent) -> Result<(), TransportError> {
        if let Some(ts) = turn_state_from_event(&event.json) {
            self.turn_state = Some(ts);
        }
        if event.event_type == "codex.rate_limits" {
            if let Some(limits) = rate_limits_from_event(&event.json) {
                log_rate_limits("codex.rate_limits", std::slice::from_ref(&limits));
                self.rate_limits.push(limits);
            }
        }
        if event.event_type == "response.failed" || event.event_type == "error" {
            let code = serde_json::from_str::<Value>(&event.json)
                .ok()
                .and_then(|value| {
                    value
                        .pointer("/error/code")
                        .or_else(|| value.pointer("/response/error/code"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                });
            if code.as_deref() == Some("previous_response_not_found") {
                return Err(TransportError::PreviousResponseNotFound);
            }
            if code.as_deref() == Some("websocket_connection_limit_reached") {
                return Err(TransportError::WebSocketConnectionLimitReached);
            }
            return Err(TransportError::UpstreamEvent {
                status: structured_error_status(&event.json),
                body: event.json.clone(),
            });
        }
        if event.event_type == "response.output_item.done" {
            if let Ok(value) = serde_json::from_str::<Value>(&event.json) {
                if let Some(item) = value.get("item").filter(|item| item.is_object()) {
                    let index = value["output_index"].as_u64().unwrap_or(self.streamed_output.len() as u64);
                    self.streamed_output.push((index, item.clone()));
                }
            }
        }
        if matches!(
            event.event_type.as_str(),
            "response.completed" | "response.incomplete"
        ) {
            self.usage = usage_from_completed(&event.json)?;
            self.terminal_response = serde_json::from_str::<Value>(&event.json)?
                .get("response")
                .cloned();
            self.saw_completed = true;
        }
        Ok(())
    }

    fn finish_success(&mut self) {
        if self.finished {
            return;
        }
        let active = self.active.take();
        let Some(guard) = self.guard.as_mut() else {
            return;
        };
        guard.touch();
        let state = guard.sessions.entry(self.key.clone()).or_default();
        if let Some(ActiveTurn::WebSocket(connection)) = active {
            state.connection = Some(*connection);
        }
        if let Some(response) = self.terminal_response.take() {
            let streamed = std::mem::take(&mut self.streamed_output);
            state.last_response = Some(LastResponse {
                response_id: response["id"].as_str().unwrap_or_default().to_owned(),
                output_items: final_output_items(&response, streamed),
            });
            state.last_request = Some(self.logical_body.clone());
        }
        state.turn_state = self.turn_state.clone().or_else(|| state.turn_state.clone());
        state.response_headers = self.response_headers.clone();
        state.failures = 0;
        self.outcome = Some(SessionOutcome {
            transport: self.transport,
            events: Vec::new(),
            usage: self.usage.clone(),
            rate_limits: self.rate_limits.clone(),
            turn_state: self.turn_state.clone(),
            response_headers: self.response_headers.clone(),
        });
        self.finished = true;
        tracing::info!(
            account = %short_id(&self.request.account_id),
            thread = %short_id(&self.request.thread_id),
            turn = %short_id(&self.request.turn_id),
            transport = self.transport_log,
            total_ms = self.started_at.elapsed().as_millis() as u64,
            input_tokens = self.usage.as_ref().map_or(0, |usage| usage.input_tokens),
            cached_input_tokens = self.usage.as_ref().map_or(0, |usage| usage.cached_input_tokens),
            output_tokens = self.usage.as_ref().map_or(0, |usage| usage.output_tokens),
            "codex 请求流式完成"
        );
    }

    fn abort_without_state(mut self) -> OwnedMutexGuard<CodexSessionManager> {
        self.active.take();
        self.finished = true;
        self.guard.take().expect("启动失败时线程锁存在")
    }
}

impl Stream for SessionStream {
    type Item = Result<SseEvent, TransportError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.finished {
            return Poll::Ready(None);
        }
        if self.saw_completed && self.pending_events.is_empty() {
            // R1 P2：HTTP 流在 response.completed 后须排空至 EOF，触发 zstd::finish() 捕获截断帧尾。
            if !self.http_body_eof {
                loop {
                    let next_chunk = match self.active.as_mut() {
                        Some(ActiveTurn::Http { body, .. }) => body.poll_next_unpin(cx),
                        _ => {
                            self.http_body_eof = true;
                            break;
                        }
                    };
                    match next_chunk {
                        Poll::Ready(Some(Ok(_))) => continue,
                        Poll::Ready(Some(Err(error))) => {
                            self.finished = true;
                            self.active.take();
                            return Poll::Ready(Some(Err(error)));
                        }
                        Poll::Ready(None) => {
                            self.http_body_eof = true;
                            break;
                        }
                        Poll::Pending => {
                            let deadline = self.http_eof_deadline.get_or_insert_with(|| {
                                Box::pin(tokio::time::sleep(HTTP_POST_COMPLETED_EOF_GRACE))
                            });
                            if deadline.as_mut().poll(cx).is_ready() {
                                // P2 #3：压缩响应流在宽限超时后仍未到达 EOF 完成帧校验，必须报错而非当作干净成功。
                                if self.http_compressed {
                                    self.finished = true;
                                    self.active.take();
                                    return Poll::Ready(Some(Err(TransportError::Http(
                                        "compressed response stream truncated before EOF".to_owned(),
                                    ))));
                                }
                                self.http_body_eof = true;
                                break;
                            }
                            return Poll::Pending;
                        }
                    }
                }
            }
            self.finish_success();
            return Poll::Ready(None);
        }
        if let Some(event) = self.pending_events.pop_front() {
            return Poll::Ready(Some(Ok(event)));
        }
        let mut result = {
            let future = self.read_event(false);
            tokio::pin!(future);
            future.as_mut().poll(cx)
        };
        if result.is_pending() && self.read_deadline.as_mut().poll(cx).is_ready() {
            result = Poll::Ready(Err(TransportError::Timeout));
        }
        if matches!(result, Poll::Ready(Ok(_))) {
            let idle_timeout = self.stream_idle_timeout;
            self.read_deadline
                .as_mut()
                .reset(tokio::time::Instant::now() + idle_timeout);
        }
        match result {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(event)) => Poll::Ready(Some(Ok(event))),
            Poll::Ready(Err(error)) => {
                tracing::warn!(
                    account = %short_id(&self.request.account_id),
                    thread = %short_id(&self.request.thread_id),
                    turn = %short_id(&self.request.turn_id),
                    transport = self.transport_log,
                    total_ms = self.started_at.elapsed().as_millis() as u64,
                    "codex 上游流在首事件后出错"
                );
                self.finished = true;
                self.active.take();
                let key = self.key.clone();
                if let Some(guard) = self.guard.as_mut() {
                    let state = guard.sessions.entry(key).or_default();
                    state.connection = None;
                    state.handshake_routing_hint = None;
                    state.last_request = None;
                    state.last_response = None;
                }
                Poll::Ready(Some(Err(error)))
            }
        }
    }
}

impl Drop for SessionStream {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let active = self.active.take();
        if let Some(guard) = self.guard.as_mut() {
            guard.touch();
            let state = guard.sessions.entry(self.key.clone()).or_default();
            state.connection = None;
            state.handshake_routing_hint = None;
            state.last_request = None;
            state.last_response = None;
        }
        if let Some(ActiveTurn::WebSocket(mut connection)) = active {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    connection.close().await;
                });
            }
        }
        tracing::info!(
            account = %short_id(&self.request.account_id),
            thread = %short_id(&self.request.thread_id),
            turn = %short_id(&self.request.turn_id),
            total_ms = self.started_at.elapsed().as_millis() as u64,
            "codex 客户端断开，关闭上游并使增量状态失效"
        );
    }
}

async fn read_prewarm(
    connection: &mut WsConnection,
    config: &super::super::TransportConfig,
    deadline: tokio::time::Instant,
) -> Result<super::ReadResponse, TransportError> {
    let mut rate_limits = Vec::new();
    let mut turn_state = connection.turn_state.clone();
    let mut frames_seen = 0usize;
    let mut bytes_seen = 0usize;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(TransportError::Timeout);
        }
        let Some(text) = connection
            .next_text(remaining.min(config.idle_timeout))
            .await?
        else {
            return Err(TransportError::Protocol(
                "WebSocket 预热在 response.completed 前关闭".to_owned(),
            ));
        };
        if text.is_empty() {
            continue;
        }
        frames_seen += 1;
        bytes_seen = bytes_seen.saturating_add(text.len());
        if frames_seen > PREWARM_MAX_FRAMES || bytes_seen > PREWARM_MAX_BYTES {
            return Err(TransportError::Protocol(
                "WebSocket 预热响应超过最大帧数或体积限制".to_owned(),
            ));
        }
        let event = SseEvent::from_json(&text)?;
        if let Some(ts) = turn_state_from_event(&text) {
            turn_state = Some(ts);
        }
        if event.event_type == "codex.rate_limits" {
            if let Some(limits) = rate_limits_from_event(&text) {
                log_rate_limits("codex.rate_limits", std::slice::from_ref(&limits));
                rate_limits.push(limits);
            }
        }
        if event.event_type == "response.completed" {
            let usage = usage_from_completed(&text)?;
            let value: Value = serde_json::from_str(&text)?;
            let response_id = value["response"]["id"]
                .as_str()
                .ok_or_else(|| TransportError::Protocol("预热完成事件缺少 response.id".to_owned()))?
                .to_owned();
            let output_items = value["response"]["output"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            return Ok(super::ReadResponse {
                events: Vec::new(),
                usage,
                rate_limits,
                turn_state,
                response_id,
                output_items,
            });
        }
        if event.event_type == "response.incomplete" {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                let reason = value
                    .pointer("/response/incomplete_details/reason")
                    .or_else(|| value.pointer("/incomplete_details/reason"))
                    .and_then(Value::as_str);
                if reason.is_some_and(|r| r.eq_ignore_ascii_case("content_filter")) {
                    return Err(TransportError::UpstreamEvent {
                        status: None,
                        body: text,
                    });
                }
            }
        }
        if event.event_type == "response.failed" || event.event_type == "error" {
            return Err(TransportError::UpstreamEvent {
                status: structured_error_status(&text),
                body: text,
            });
        }
    }
}

/// 判断 HTTP 200 SSE `prime()` 阶段的首事件错误是否为上游显式生成前拒绝（非模糊传输故障）。
fn is_explicit_pre_generation_rejection(error: &TransportError) -> bool {
    matches!(
        error,
        TransportError::UpstreamEvent { .. } | TransportError::UpstreamStatus { .. }
    )
}

fn previous_request_model(state: &super::SessionState, current: &Value) -> bool {
    state
        .last_request
        .as_ref()
        .is_some_and(|previous| previous["model"] != current["model"])
}

fn log_rate_limits(source: &'static str, snapshots: &[RateLimitSnapshot]) {
    for snapshot in snapshots {
        for (kind, window) in [("primary", &snapshot.primary), ("secondary", &snapshot.secondary)] {
            if let Some(window) = window {
                tracing::debug!(
                    source,
                    limit = %snapshot.limit_id,
                    window = kind,
                    percent_used = window.used_percent,
                    "codex 推理额度快照"
                );
            }
        }
    }
}

/// 读到 `response.completed` 之前上游就关了 WebSocket。
const WS_CLOSED_BEFORE_COMPLETED: &str = "WebSocket 在 response.completed 前关闭";

fn short_id(value: &str) -> String {
    value.chars().take(12).collect()
}

/// 上一轮的输出条目:`response.completed` 里的 `output` 非空就用它(原行为),
/// 为空时退回流式收到的 `output_item.done` 条目(按 output_index 排序)。
fn final_output_items(response: &Value, mut streamed: Vec<(u64, Value)>) -> Vec<Value> {
    match response["output"].as_array() {
        Some(output) if !output.is_empty() => output.clone(),
        _ => {
            streamed.sort_by_key(|(index, _)| *index);
            streamed.into_iter().map(|(_, item)| item).collect()
        }
    }
}
