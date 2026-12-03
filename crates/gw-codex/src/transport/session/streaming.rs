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
    build_prewarm, build_ws_request, incremental_input, request_is_lite, rewrite, with_turn_state,
    record_rendered_payload, CodexSessionManager, LastResponse, SessionKey, SessionOutcome,
    SessionRequest, SessionTransport,
};
use crate::rewrite::{encode_http_body, TargetTransport};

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
    transport: SessionTransport,
    upstream_status: u16,
    logical_body: Value,
    started_at: std::time::Instant,
    read_deadline: Pin<Box<tokio::time::Sleep>>,
    saw_completed: bool,
    finished: bool,
    outcome: Option<SessionOutcome>,
    transport_log: &'static str,
    prewarmed: bool,
    input_mode: &'static str,
    input_mode_reason: &'static str,
    has_previous_response: bool,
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
        let had_connection = guard
            .sessions
            .get(&key)
            .and_then(|state| state.connection.as_ref())
            .is_some_and(|connection| !connection.is_closed());
        let force_http = guard
            .sessions
            .get(&key)
            .is_some_and(|state| state.force_http);
        if force_http {
            return SessionStream::start_http(guard, key, request).await;
        }

        let mut stale_retried = false;
        loop {
            match SessionStream::start_websocket(guard, key.clone(), request.clone()).await {
                Ok(stream) => return Ok(stream),
                Err((mut stale_guard, error, true))
                    if had_connection && !stale_retried && is_stale_connection_error(&error) =>
                {
                    // 复用的长连接在收到任何事件之前就断了:上游早把这条空闲连接关了,请求没被处理。
                    // 新建连接重发一次(真 Codex 遇到断流也是自动重试)。2026-11-20 线上:两条请求 2ms 就
                    // 502 给了客户端,客户端自己重试时走新建连接立刻成功。
                    stale_retried = true;
                    tracing::warn!(
                        thread = %key.thread_id,
                        "codex 复用的 WebSocket 已被上游关闭(未收到任何事件),新建连接重发: {error}"
                    );
                    stale_guard.sessions.entry(key.clone()).or_default().connection = None;
                    guard = stale_guard;
                }
                Err((guard, error, false)) => {
                    return Self::fallback_after_websocket_failure(guard, key, request, had_connection, error)
                        .await;
                }
                Err((_guard, error, true)) => return Err(TransportError::RequestWritten(Box::new(error))),
            }
        }
    }

    /// WebSocket 没建起来(请求没写出):记一次失败,首次就失败或失败过多时整个线程改走 HTTP。
    async fn fallback_after_websocket_failure(
        mut guard: OwnedMutexGuard<CodexSessionManager>,
        key: SessionKey,
        request: SessionRequest,
        had_connection: bool,
        error: TransportError,
    ) -> Result<SessionStream, TransportError> {
        let config = guard.config.clone();
        let state = guard.sessions.entry(key.clone()).or_default();
        if super::is_request_rejected(&error) {
            tracing::warn!(thread = %key.thread_id, "codex 上游判定请求无效,直接回给客户端(不退回 HTTP): {error}");
            state.connection = None;
            state.last_request = None;
            state.last_response = None;
            return Err(error);
        }
        state.failures += 1;
        // 退回 HTTP 是会持续整个线程的大事,原因必须留痕(以前这里静默,联调时查不出为何走了 HTTP)。
        tracing::warn!(
            thread = %key.thread_id,
            had_connection,
            failures = state.failures,
            "codex WebSocket 建立失败: {error}"
        );
        state.connection = None;
        state.last_request = None;
        state.last_response = None;
        if !had_connection || state.failures > config.websocket_retries {
            state.force_http = true;
            SessionStream::start_http(guard, key, request).await
        } else {
            Err(error)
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
        let rendered_payload = guard.rendered_payload();
        let state = guard.sessions.entry(key.clone()).or_default();
        let needs_connection = state
            .connection
            .as_ref()
            .is_none_or(|connection| connection.is_closed());
        let had_connection = !needs_connection;
        let mut rate_limits = Vec::new();
        let logical_body = match serde_json::from_str::<Value>(&request.body) {
            Ok(body) => body,
            Err(error) => return Err((guard, TransportError::Json(error), false)),
        };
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
            if let (Some(previous_request), Some(previous_response)) = (state.last_request.as_ref(), previous) {
                tracing::info!(
                    detail = %super::explain_discontinuity(previous_request, &previous_response.output_items, &logical_body),
                    "codex 本轮无法增量,改发全量"
                );
            }
            ("full", "历史不连续")
        };

        if needs_connection {
            let prewarm = match build_prewarm(&request.body, &logical_body) {
                Ok(prewarm) => prewarm,
                Err(error) => return Err((guard, error, false)),
            };
            let headers = with_turn_state(&request, state);
            let handshake = match rewrite(
                &prewarm,
                &headers,
                TargetTransport::WsHandshake,
                &request.identity,
                &request.account_id,
                &request.access_token,
            ) {
                Ok(handshake) => handshake,
                Err(error) => return Err((guard, error.into(), false)),
            };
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
            state.turn_state = connection
                .turn_state
                .clone()
                .or_else(|| state.turn_state.clone());
            rate_limits.extend(rate_limits_from_headers(&connection.response_headers));
            log_rate_limits("响应头", &rate_limits);
            let frame = match rewrite(
                &prewarm,
                &headers,
                TargetTransport::WsFrame,
                &request.identity,
                &request.account_id,
                &request.access_token,
            ) {
                Ok(frame) => frame,
                Err(error) => return Err((guard, error.into(), false)),
            };
            record_rendered_payload(&rendered_payload, &frame.body);
            if let Err(error) = connection.send_text(frame.body, config.idle_timeout).await {
                return Err((guard, error, false));
            }
            let prewarm_response = match read_prewarm(&mut connection, &config).await {
                Ok(response) => response,
                Err(error) => return Err((guard, error, false)),
            };
            state.turn_state = prewarm_response
                .turn_state
                .or_else(|| state.turn_state.clone());
            rate_limits.extend(prewarm_response.rate_limits);
            let previous_response_id = Some(prewarm_response.response_id.clone());
            state.last_response = Some(LastResponse {
                response_id: prewarm_response.response_id,
                output_items: prewarm_response.output_items,
            });
            state.response_headers = connection.response_headers.clone();
            state.last_request = None;
            let frame_value = match build_ws_request(
                &request.body,
                &logical_body,
                previous_response_id.clone(),
                incremental,
                true,
                state.turn_state.as_deref(),
            ) {
                Ok(frame) => frame,
                Err(error) => return Err((guard, error, false)),
            };
            let headers = with_turn_state(&request, state);
            let frame = match rewrite(
                &frame_value,
                &headers,
                TargetTransport::WsFrame,
                &request.identity,
                &request.account_id,
                &request.access_token,
            ) {
                Ok(frame) => frame,
                Err(error) => return Err((guard, error.into(), false)),
            };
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
                transport: SessionTransport::WebSocket,
                upstream_status: 101,
                logical_body,
                started_at,
                read_deadline: Box::pin(tokio::time::sleep(config.idle_timeout)),
                saw_completed: false,
                finished: false,
                outcome: None,
                transport_log: "ws 新建",
                prewarmed: true,
                input_mode,
                input_mode_reason,
                has_previous_response: previous_response_id.is_some(),
            };
            if let Err(error) = stream.prime().await {
                let guard = stream.abort_without_state();
                return Err((guard, error, true));
            }
            stream.log_start();
            Ok(stream)
        } else {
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
            let frame = match rewrite(
                &frame_value,
                &headers,
                TargetTransport::WsFrame,
                &request.identity,
                &request.account_id,
                &request.access_token,
            ) {
                Ok(frame) => frame,
                Err(error) => return Err((guard, error.into(), false)),
            };
            let mut connection = state.connection.take().expect("已检查连接存在");
            state.last_request = None;
            state.last_response = None;
            record_rendered_payload(&rendered_payload, &frame.body);
            if let Err(error) = connection.send_text(frame.body, config.idle_timeout).await {
                return Err((guard, error, true));
            }
            let response_headers = connection.response_headers.clone();
            let turn_state = state.turn_state.clone();
            let response_headers = if response_headers.is_empty() {
                state.response_headers.clone()
            } else {
                response_headers
            };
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
                transport: SessionTransport::WebSocket,
                upstream_status: 101,
                logical_body,
                started_at,
                read_deadline: Box::pin(tokio::time::sleep(config.idle_timeout)),
                saw_completed: false,
                finished: false,
                outcome: None,
                transport_log: if had_connection { "ws 复用" } else { "ws 新建" },
                prewarmed: false,
                input_mode,
                input_mode_reason,
                has_previous_response: previous_response_id.is_some(),
            };
            if let Err(error) = stream.prime().await {
                let guard = stream.abort_without_state();
                return Err((guard, error, true));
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
        let rendered_payload = guard.rendered_payload();
        let state = guard.sessions.entry(key.clone()).or_default();
        let logical_body: Value = serde_json::from_str(&request.body)?;
        let mut headers = with_turn_state(&request, state);
        if request_is_lite(&logical_body)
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
        let rewritten = rewrite(
            &http_body,
            &headers,
            TargetTransport::Http,
            &request.identity,
            &request.account_id,
            &request.access_token,
        )?;
        record_rendered_payload(&rendered_payload, &rewritten.body);
        let compressed = encode_http_body(rewritten.body.as_bytes());
        let response = http::post(&endpoints.http_url, rewritten.headers, compressed, &config).await?;
        let status = response.status;
        let turn_state = response.turn_state().map(ToOwned::to_owned);
        let response_headers = response.headers.clone();
        let mut rate_limits = rate_limits_from_headers(&response.headers);
        log_rate_limits("响应头", &rate_limits);
        let mut body = response.body;
        if !(200..300).contains(&status) {
            let bytes = body
                .by_ref()
                .fold(Vec::new(), |mut output, chunk| async move {
                    if let Ok(chunk) = chunk {
                        output.extend_from_slice(&chunk);
                    }
                    output
                })
                .await;
            super::release_http_pin_on_request_error(state, status);
            return Err(TransportError::UpstreamStatus {
                status,
                message: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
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
            transport: SessionTransport::Http,
            upstream_status: status,
            logical_body,
            started_at,
            read_deadline: Box::pin(tokio::time::sleep(config.idle_timeout)),
            saw_completed: false,
            finished: false,
            outcome: None,
            transport_log: "http 回退",
            prewarmed: false,
            input_mode: "full",
            input_mode_reason: "HTTP 回退始终发完整请求",
            has_previous_response: false,
        };
        if let Err(error) = stream.prime().await {
            let _guard = stream.abort_without_state();
            return Err(error);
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
                let config = self
                    .guard
                    .as_ref()
                    .expect("线程锁存在")
                    .config
                    .idle_timeout;
                loop {
                    let next = {
                        let Some(ActiveTurn::WebSocket(connection)) = self.active.as_mut() else {
                            return Err(TransportError::Protocol("WS 连接已关闭".to_owned()));
                        };
                        connection.next_text(config).await
                    };
                    let Some(text) = next? else {
                        return Err(TransportError::Protocol(
                            WS_CLOSED_BEFORE_COMPLETED.to_owned(),
                        ));
                    };
                    if text.is_empty() {
                        continue;
                    }
                    let event = SseEvent::from_json(&text)?;
                    match self.observe_event(&event) {
                        Ok(()) => return Ok(event),
                        Err(TransportError::PreviousResponseNotFound) if recover => {
                            self.retry_full_on_websocket().await?;
                        }
                        Err(TransportError::WebSocketConnectionLimitReached) if recover => {
                            self.reconnect_websocket().await?;
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            ActiveTurn::Http { body, decoder, ready } => {
                loop {
                    if let Some(event) = ready.pop_front() {
                        self.observe_event(&event)?;
                        return Ok(event);
                    }
                    let Some(chunk) = body.next().await else {
                        ready.extend(decoder.finish()?);
                        if let Some(event) = ready.pop_front() {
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
        let frame_value = build_ws_request(&self.request.body, &self.logical_body, None, None, false, self.turn_state.as_deref())?;
        let frame = rewrite(
            &frame_value,
            &self.request.client_headers,
            TargetTransport::WsFrame,
            &self.request.identity,
            &self.request.account_id,
            &self.request.access_token,
        )?;
        let rendered_payload = self
            .guard
            .as_ref()
            .expect("线程锁存在")
            .rendered_payload();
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
        let (config, endpoints, rendered_payload) = {
            let guard = self.guard.as_ref().expect("线程锁存在");
            (guard.config.clone(), guard.endpoints.clone(), guard.rendered_payload())
        };
        if let Some(guard) = self.guard.as_mut() {
            let state = guard.sessions.entry(self.key.clone()).or_default();
            state.connection = None;
            state.last_request = None;
            state.last_response = None;
        }
        let prewarm = build_prewarm(&self.request.body, &self.logical_body)?;
        let reconnect_state = super::SessionState {
            turn_state: self.turn_state.clone(),
            response_headers: self.response_headers.clone(),
            ..Default::default()
        };
        let headers = with_turn_state(&self.request, &reconnect_state);
        let handshake = rewrite(
            &prewarm,
            &headers,
            TargetTransport::WsHandshake,
            &self.request.identity,
            &self.request.account_id,
            &self.request.access_token,
        )?;
        let mut connection =
            WsConnection::connect(&endpoints.websocket_url, handshake.headers, &config).await?;
        self.turn_state = connection.turn_state.clone().or_else(|| self.turn_state.clone());
        let header_limits = rate_limits_from_headers(&connection.response_headers);
        log_rate_limits("响应头", &header_limits);
        self.rate_limits.extend(header_limits);
        let frame = rewrite(
            &prewarm,
            &headers,
            TargetTransport::WsFrame,
            &self.request.identity,
            &self.request.account_id,
            &self.request.access_token,
        )?;
        record_rendered_payload(&rendered_payload, &frame.body);
        connection.send_text(frame.body, config.idle_timeout).await?;
        let prewarm_response = read_prewarm(&mut connection, &config).await?;
        self.turn_state = prewarm_response
            .turn_state
            .or_else(|| self.turn_state.clone());
        self.rate_limits.extend(prewarm_response.rate_limits);
        let frame_value = build_ws_request(
            &self.request.body,
            &self.logical_body,
            Some(prewarm_response.response_id),
            None,
            true,
            self.turn_state.as_deref(),
        )?;
        let frame = rewrite(
            &frame_value,
            &headers,
            TargetTransport::WsFrame,
            &self.request.identity,
            &self.request.account_id,
            &self.request.access_token,
        )?;
        record_rendered_payload(&rendered_payload, &frame.body);
        connection.send_text(frame.body, config.idle_timeout).await?;
        self.response_headers = connection.response_headers.clone();
        self.active = Some(ActiveTurn::WebSocket(Box::new(connection)));
        self.transport_log = "ws 新建";
        self.prewarmed = true;
        self.input_mode = "full";
        self.input_mode_reason = "WS 连接达到时限，新连接发全量";
        self.has_previous_response = true;
        Ok(())
    }

    fn observe_event(&mut self, event: &SseEvent) -> Result<(), TransportError> {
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
            let idle_timeout = self.guard.as_ref().expect("线程锁存在").config.idle_timeout;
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
) -> Result<super::ReadResponse, TransportError> {
    let mut events = Vec::new();
    let mut rate_limits = Vec::new();
    loop {
        let Some(text) = connection.next_text(config.idle_timeout).await? else {
            return Err(TransportError::Protocol(
                "WebSocket 预热在 response.completed 前关闭".to_owned(),
            ));
        };
        if text.is_empty() {
            continue;
        }
        let event = SseEvent::from_json(&text)?;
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
            events.push(event);
            return Ok(super::ReadResponse {
                events,
                usage,
                rate_limits,
                turn_state: connection.turn_state.clone(),
                response_id,
                output_items,
            });
        }
        if event.event_type == "response.failed" || event.event_type == "error" {
            return Err(TransportError::UpstreamEvent {
                status: structured_error_status(&text),
                body: text,
            });
        }
        events.push(event);
    }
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

/// 复用的长连接一个事件都没收到就失败了:发送失败、底层 I/O 错,或者读到的第一个东西就是关闭。
/// 只在「刚发出请求、还没读到任何事件」的启动阶段用,这时这些错误只说明连接早已死掉。
fn is_stale_connection_error(error: &TransportError) -> bool {
    match error {
        TransportError::WebSocket(_) | TransportError::Io(_) => true,
        TransportError::Protocol(message) => message == WS_CLOSED_BEFORE_COMPLETED,
        _ => false,
    }
}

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
