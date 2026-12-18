// 来源：openai/codex core/src/client.rs（ModelClientSession、prewarm、增量判定、needs_new、回退），tag rust-v0.170.0。
// 已修改：输入改为客户端完整 Responses JSON，缓存键显式包含账号和 thread，会话配置不依赖全局状态。

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::identity::CodexIdentity;
use crate::rewrite::{encode_http_body, rewrite_with_options, RewriteOptions, TargetTransport};
use crate::transport::stream::{
    extract_turn_state_from_json, rate_limits_from_event, rate_limits_from_headers,
    usage_from_completed, RateLimitSnapshot, SseDecoder, SseEvent, Usage,
};
pub use crate::translator::SessionAccountTracker;

use super::http;
use super::stream::structured_error_status;
use super::ws::WsConnection;
use super::{TransportConfig, TransportError};

mod frame;
mod streaming;
use frame::{build_prewarm, build_ws_request, refresh_ws_stream_start_ms, render_http_body};
pub use streaming::SessionStream;

/// 上游明确返回 `426 Upgrade Required` 时回退 HTTP 的有界 TTL（不永久钉死）。
pub(super) const UPGRADE_426_HTTP_FALLBACK_TTL: Duration = Duration::from_secs(600);
/// 瞬态 WS 网络 / 5xx 错误触发 HTTP 回退的有界 TTL（到期自动恢复 WS 优先）。
pub(super) const TRANSIENT_HTTP_FALLBACK_TTL: Duration = Duration::from_secs(120);

#[derive(Clone, Debug)]
pub struct SessionEndpoints {
    pub websocket_url: String,
    pub http_url: String,
}

#[derive(Clone, Debug)]
pub struct SessionRequest {
    pub account_id: String,
    pub thread_id: String,
    pub turn_id: String,
    pub identity: CodexIdentity,
    pub access_token: String,
    pub client_headers: Vec<(String, String)>,
    pub body: String,
    /// B 线 Lite 包装进 `additional_tools` (`namespace: "functions"`) 的精确工具名列表；
    /// 非空时仅清洗命中该列表且无无关显式命名空间的 `function_call` / `function_call_arguments.done`。
    pub wrapped_lite_function_names: Vec<String>,
    /// 单次请求独立的 rendered payload 落盘槽位（避免共享 manager 槽位并发串写）。
    pub rendered_payload: Option<std::sync::Arc<std::sync::Mutex<Option<String>>>>,
}

/// P2-7：在 `companion::begin_request()` 与任何网络建连之前，对翻译后的 `SessionRequest`
/// 执行本地 preflight 出站白名单守卫校验（覆盖预热帧与正式帧），确保违规报文零外发。
pub fn preflight_validate_session_request(
    request: &SessionRequest,
    analytics_enabled: bool,
) -> Result<(), TransportError> {
    preflight_validate_session_request_with_options(request, analytics_enabled, false)
}

/// P2-7：在 `companion::begin_request()` 与任何网络建连之前，对翻译后的 `SessionRequest`
/// 执行本地 preflight 出站白名单守卫校验（覆盖预热帧、正式帧与 `allow_fast_tier` 开关），确保违规报文零外发。
pub fn preflight_validate_session_request_with_options(
    request: &SessionRequest,
    analytics_enabled: bool,
    allow_fast_tier: bool,
) -> Result<(), TransportError> {
    let logical_body: Value = serde_json::from_str(&request.body)?;
    let is_lite = request_is_lite(&logical_body);
    let empty_state = SessionState::default();
    let headers = with_turn_state(request, &empty_state);
    let rewrite_opts = RewriteOptions { analytics_enabled };

    let prewarm = build_prewarm(&request.body, &logical_body)?;
    let prewarm_frame = rewrite_with_options(
        &prewarm,
        &headers,
        TargetTransport::WsFrame,
        &request.identity,
        &request.account_id,
        &request.access_token,
        &rewrite_opts,
    )?;
    guard_outbound_frame(
        &prewarm_frame.body,
        true,
        is_lite,
        analytics_enabled,
        allow_fast_tier,
    )?;

    let formal_value = build_ws_request(&request.body, &logical_body, None, None, true, None)?;
    let formal_frame = rewrite_with_options(
        &formal_value,
        &headers,
        TargetTransport::WsFrame,
        &request.identity,
        &request.account_id,
        &request.access_token,
        &rewrite_opts,
    )?;
    guard_outbound_frame(
        &formal_frame.body,
        false,
        is_lite,
        analytics_enabled,
        allow_fast_tier,
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionTransport {
    WebSocket,
    Http,
}

#[derive(Debug)]
pub struct SessionOutcome {
    pub transport: SessionTransport,
    pub events: Vec<SseEvent>,
    pub usage: Option<Usage>,
    pub rate_limits: Vec<RateLimitSnapshot>,
    pub turn_state: Option<String>,
    pub response_headers: Vec<(String, String)>,
}

#[derive(Hash, Clone, Debug, Eq, PartialEq)]
struct SessionKey {
    account_id: String,
    thread_id: String,
}

#[derive(Default)]
struct SessionState {
    connection: Option<WsConnection>,
    last_request: Option<Value>,
    last_response: Option<LastResponse>,
    /// 有界 HTTP 回退到期时间；过期后自动恢复 WS 优先（绝不永久钉死 HTTP）。
    http_fallback_until: Option<Instant>,
    failures: usize,
    turn_state: Option<String>,
    response_headers: Vec<(String, String)>,
    handshake_observed_at: Option<SystemTime>,
    /// 当前 WS 握手使用的 `x-codex-routing-hint`（`model=<m>` 或 `model=<m>;tier=<t>`）；
    /// 当模型或 `service_tier` 变化时按官方 `0.178.0` `client.rs:2122` 重建 WS 连接。
    handshake_routing_hint: Option<String>,
}

impl SessionState {
    fn is_http_fallback_active(&self) -> bool {
        self.http_fallback_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn set_http_fallback(&mut self, ttl: Duration) {
        self.http_fallback_until = Some(Instant::now() + ttl);
    }

    fn clear_http_fallback(&mut self) {
        self.http_fallback_until = None;
    }
}

struct LastResponse {
    response_id: String,
    output_items: Vec<Value>,
}

pub struct CodexSessionManager {
    config: TransportConfig,
    endpoints: SessionEndpoints,
    sessions: HashMap<SessionKey, SessionState>,
    rendered_payload: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    last_activity: std::time::Instant,
    analytics_enabled: bool,
    allow_fast_tier: bool,
}

impl CodexSessionManager {
    pub fn new(config: TransportConfig, endpoints: SessionEndpoints) -> Self {
        Self {
            config,
            endpoints,
            sessions: HashMap::new(),
            rendered_payload: std::sync::Arc::new(std::sync::Mutex::new(None)),
            last_activity: std::time::Instant::now(),
            analytics_enabled: false,
            allow_fast_tier: false,
        }
    }

    pub fn set_analytics_enabled(&mut self, enabled: bool) {
        self.analytics_enabled = enabled;
    }

    pub fn with_analytics_enabled(mut self, enabled: bool) -> Self {
        self.analytics_enabled = enabled;
        self
    }

    pub fn set_allow_fast_tier(&mut self, enabled: bool) {
        self.allow_fast_tier = enabled;
    }

    pub fn with_allow_fast_tier(mut self, enabled: bool) -> Self {
        self.allow_fast_tier = enabled;
        self
    }

    pub(super) fn allow_fast_tier(&self) -> bool {
        self.allow_fast_tier
    }

    pub(super) fn rewrite_options(&self) -> RewriteOptions {
        RewriteOptions {
            analytics_enabled: self.analytics_enabled,
        }
    }

    pub fn rendered_payload(&self) -> std::sync::Arc<std::sync::Mutex<Option<String>>> {
        std::sync::Arc::clone(&self.rendered_payload)
    }

    pub fn last_activity(&self) -> std::time::Instant {
        self.last_activity
    }

    pub fn touch(&mut self) {
        self.last_activity = std::time::Instant::now();
    }

    pub fn take_connection_for_reap(&mut self) -> Option<WsConnection> {
        self.sessions
            .values_mut()
            .find_map(|state| state.connection.take())
    }

    pub async fn run(&mut self, request: SessionRequest) -> Result<SessionOutcome, TransportError> {
        self.reap_idle_connections().await;
        let key = SessionKey {
            account_id: request.account_id.clone(),
            thread_id: request.thread_id.clone(),
        };
        let endpoints = self.endpoints.clone();
        let config = self.config.clone();
        let rewrite_opts = self.rewrite_options();
        let allow_fast_tier = self.allow_fast_tier();
        let state = self.sessions.entry(key).or_default();
        if state.is_http_fallback_active() {
            return run_http(
                &config,
                &endpoints,
                state,
                &request,
                &rewrite_opts,
                allow_fast_tier,
            )
            .await;
        }
        state.clear_http_fallback();

        let logical_body: Value = serde_json::from_str(&request.body)?;
        let max_attempts = config.websocket_retries.saturating_add(1);
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            let result = run_websocket(
                &config,
                &endpoints,
                state,
                &request,
                logical_body.clone(),
                &rewrite_opts,
                allow_fast_tier,
            )
            .await;
            match result {
                Ok(outcome) => {
                    state.failures = 0;
                    return Ok(outcome);
                }
                Err(error) => {
                    // P1 #7：本地出站 schema 校验失败绝不破坏健康连接、不递增失败计数、不回退 HTTP。
                    if matches!(error, TransportError::LocalSchema(_)) {
                        return Err(error);
                    }
                    // R1 #7：一旦正式 WS 帧已写出（RequestWritten），绝不回退 HTTP 重放（防重复推理）。
                    let request_written = matches!(error, TransportError::RequestWritten(_));
                    let skip_fallback = request_written || should_skip_http_fallback(&error);
                    let upgrade_426 = !request_written && is_upgrade_required_426(&error);
                    if !skip_fallback && !upgrade_426 {
                        state.failures += 1;
                    }
                    if let Some(connection) = state.connection.as_mut() {
                        connection.close().await;
                    }
                    state.connection = None;
                    state.handshake_routing_hint = None;
                    state.last_request = None;
                    state.last_response = None;
                    if skip_fallback {
                        return Err(error);
                    }
                    if upgrade_426 {
                        state.set_http_fallback(UPGRADE_426_HTTP_FALLBACK_TTL);
                        return run_http(
                            &config,
                            &endpoints,
                            state,
                            &request,
                            &rewrite_opts,
                            allow_fast_tier,
                        )
                        .await;
                    }
                    if attempt < max_attempts {
                        tracing::warn!(
                            thread = %request.thread_id,
                            attempt,
                            max_attempts,
                            failures = state.failures,
                            "codex WebSocket 建立瞬态失败，准备重试 WS: {error}"
                        );
                        tokio::time::sleep(Duration::from_millis((attempt as u64 * 100).min(300)))
                            .await;
                        continue;
                    }
                    state.set_http_fallback(TRANSIENT_HTTP_FALLBACK_TTL);
                    return run_http(
                        &config,
                        &endpoints,
                        state,
                        &request,
                        &rewrite_opts,
                        allow_fast_tier,
                    )
                    .await;
                }
            }
        }
    }

    pub fn session_is_http_only(&self, account_id: &str, thread_id: &str) -> bool {
        self.sessions
            .get(&SessionKey {
                account_id: account_id.to_owned(),
                thread_id: thread_id.to_owned(),
            })
            .is_some_and(SessionState::is_http_fallback_active)
    }

    async fn reap_idle_connections(&mut self) {
        let idle_timeout = self.config.idle_timeout;
        let mut remove = self
            .sessions
            .iter()
            .filter(|(_, state)| {
                state.connection.as_ref().is_some_and(|connection| {
                    connection.is_closed() || connection.last_used.elapsed() >= idle_timeout
                })
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        if self.sessions.len() >= self.config.max_connections {
            if let Some(oldest) = self
                .sessions
                .iter()
                .filter(|(key, _)| !remove.contains(key))
                .min_by_key(|(_, state)| {
                    state
                        .connection
                        .as_ref()
                        .map(|connection| connection.last_used)
                })
                .map(|(key, _)| key.clone())
            {
                remove.push(oldest);
            }
        }
        for key in remove {
            if let Some(mut state) = self.sessions.remove(&key) {
                if let Some(connection) = state.connection.as_mut() {
                    connection.close().await;
                }
            }
        }
    }
}

async fn run_websocket(
    config: &TransportConfig,
    endpoints: &SessionEndpoints,
    state: &mut SessionState,
    request: &SessionRequest,
    logical_body: Value,
    rewrite_opts: &RewriteOptions,
    allow_fast_tier: bool,
) -> Result<SessionOutcome, TransportError> {
    let desired_routing_hint = body_routing_hint(&logical_body);
    let routing_hint_changed = state.connection.is_some()
        && state.handshake_routing_hint != desired_routing_hint;
    if routing_hint_changed {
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
    let mut rate_limits = Vec::new();
    let stream_idle_timeout = effective_stream_idle_timeout(config.idle_timeout, &logical_body);
    let is_lite = request_is_lite(&logical_body);
    if needs_connection {
        let prewarm = build_prewarm(&request.body, &logical_body)?;
        let headers = with_turn_state(request, state);
        // P1 #7：在发起 WsConnection::connect 之前先构建并校验预热帧与正式帧，
        // 确保本地出站 schema 违规零建连、零握手发送，并独立归类为 LocalSchema。
        let handshake = rewrite_with_options(
            &prewarm,
            &headers,
            TargetTransport::WsHandshake,
            &request.identity,
            &request.account_id,
            &request.access_token,
            rewrite_opts,
        )?;
        let prewarm_frame = rewrite_with_options(
            &prewarm,
            &headers,
            TargetTransport::WsFrame,
            &request.identity,
            &request.account_id,
            &request.access_token,
            rewrite_opts,
        )?;
        guard_outbound_frame(
            &prewarm_frame.body,
            true,
            is_lite,
            rewrite_opts.analytics_enabled,
            allow_fast_tier,
        )?;
        let formal_preflight_value = build_ws_request(
            &request.body,
            &logical_body,
            None,
            None,
            true,
            state.turn_state.as_deref(),
        )?;
        let formal_preflight = rewrite_with_options(
            &formal_preflight_value,
            &headers,
            TargetTransport::WsFrame,
            &request.identity,
            &request.account_id,
            &request.access_token,
            rewrite_opts,
        )?;
        guard_outbound_frame(
            &formal_preflight.body,
            false,
            is_lite,
            rewrite_opts.analytics_enabled,
            allow_fast_tier,
        )?;
        let mut connection =
            WsConnection::connect(&endpoints.websocket_url, handshake.headers, config).await?;
        let handshake_observed_at = SystemTime::now();
        // 对齐官方 `0.178.0` 实包时序：101 握手完成后再刷新预热帧的 `x-codex-ws-stream-request-start-ms`。
        let prewarm_body = refresh_ws_stream_start_ms(&prewarm_frame.body)?;
        state.turn_state = connection
            .turn_state
            .clone()
            .or_else(|| state.turn_state.clone());
        rate_limits.extend(rate_limits_from_headers(&connection.response_headers));
        // P2 #8：预热的发送与接收共享同一绝对截止时间（直通 WS actor 写入截止）。
        let prewarm_deadline =
            tokio::time::Instant::now() + prewarm_total_timeout(config.idle_timeout);
        connection
            .send_text_with_deadline(prewarm_body, prewarm_deadline)
            .await?;
        let prewarm_response = tokio::time::timeout_at(
            prewarm_deadline,
            read_ws_response(
                &mut connection,
                config.idle_timeout,
                Some(prewarm_deadline),
                true,
                &[],
            ),
        )
        .await
        .map_err(|_| TransportError::Timeout)??;
        state.turn_state = prewarm_response
            .turn_state
            .or_else(|| state.turn_state.clone());
        rate_limits.extend(prewarm_response.rate_limits);
        state.last_response = Some(LastResponse {
            response_id: prewarm_response.response_id,
            output_items: prewarm_response.output_items,
        });
        state.response_headers = connection.response_headers.clone();
        state.handshake_observed_at = Some(handshake_observed_at);
        state.handshake_routing_hint = desired_routing_hint;
        state.connection = Some(connection);
        state.last_request = None;
    }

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
    let frame_value = build_ws_request(
        &request.body,
        &logical_body,
        previous_response_id,
        incremental,
        after_prewarm,
        state.turn_state.as_deref(),
    )?;
    let headers = with_turn_state(request, state);
    let frame = rewrite_with_options(
        &frame_value,
        &headers,
        TargetTransport::WsFrame,
        &request.identity,
        &request.account_id,
        &request.access_token,
        rewrite_opts,
    )?;
    guard_outbound_frame(
        &frame.body,
        false,
        is_lite,
        rewrite_opts.analytics_enabled,
        allow_fast_tier,
    )?;
    let connection = state
        .connection
        .as_mut()
        .ok_or_else(|| TransportError::Protocol("WebSocket 连接不可用".to_owned()))?;
    connection
        .send_text(frame.body, config.idle_timeout)
        .await
        .map_err(|e| TransportError::RequestWritten(Box::new(e)))?;
    let response = match read_ws_response(
        connection,
        stream_idle_timeout,
        None,
        false,
        &request.wrapped_lite_function_names,
    )
    .await
    {
        Err(TransportError::PreviousResponseNotFound) => {
            let full_request = build_ws_request(
                &request.body,
                &logical_body,
                None,
                None,
                false,
                state.turn_state.as_deref(),
            )?;
            let full_request = rewrite_with_options(
                &full_request,
                &headers,
                TargetTransport::WsFrame,
                &request.identity,
                &request.account_id,
                &request.access_token,
                rewrite_opts,
            )?;
            guard_outbound_frame(
                &full_request.body,
                false,
                is_lite,
                rewrite_opts.analytics_enabled,
                allow_fast_tier,
            )?;
            connection
                .send_text(full_request.body, config.idle_timeout)
                .await
                .map_err(|e| TransportError::RequestWritten(Box::new(e)))?;
            read_ws_response(
                connection,
                stream_idle_timeout,
                None,
                false,
                &request.wrapped_lite_function_names,
            )
            .await
            .map_err(|e| TransportError::RequestWritten(Box::new(e)))?
        }
        Err(e) => return Err(TransportError::RequestWritten(Box::new(e))),
        Ok(resp) => resp,
    };
    state.turn_state = response.turn_state.or_else(|| state.turn_state.clone());
    rate_limits.extend(response.rate_limits);
    state.last_request = Some(logical_body);
    state.last_response = Some(LastResponse {
        response_id: response.response_id,
        output_items: response.output_items,
    });
    // 仅新建 WS 连接的当轮返回握手响应头，复用连接不重复发陈旧握手头。
    let outcome_headers = if needs_connection {
        state.response_headers.clone()
    } else {
        Vec::new()
    };
    Ok(SessionOutcome {
        transport: SessionTransport::WebSocket,
        events: response.events,
        usage: response.usage,
        rate_limits,
        turn_state: state.turn_state.clone(),
        response_headers: outcome_headers,
    })
}

struct ReadResponse {
    events: Vec<SseEvent>,
    usage: Option<Usage>,
    rate_limits: Vec<RateLimitSnapshot>,
    turn_state: Option<String>,
    response_id: String,
    output_items: Vec<Value>,
}

/// WS 预热阶段硬上限：防止上游无限推送非终态帧导致挂死或内存膨胀。
pub(super) const PREWARM_MAX_FRAMES: usize = 128;
pub(super) const PREWARM_MAX_BYTES: usize = 512 * 1024;

pub(super) fn prewarm_total_timeout(idle_timeout: Duration) -> Duration {
    if idle_timeout < Duration::from_secs(30) {
        idle_timeout.saturating_mul(2)
    } else {
        idle_timeout
            .min(Duration::from_secs(60))
            .max(Duration::from_secs(30))
    }
}

async fn read_ws_response(
    connection: &mut WsConnection,
    idle_timeout: Duration,
    deadline: Option<tokio::time::Instant>,
    is_prewarm: bool,
    wrapped_lite_function_names: &[String],
) -> Result<ReadResponse, TransportError> {
    let mut events = Vec::new();
    let mut rate_limits = Vec::new();
    let mut turn_state = connection.turn_state.clone();
    let mut frames_seen = 0usize;
    let mut bytes_seen = 0usize;
    loop {
        let step_timeout = match deadline {
            Some(dl) => {
                let rem = dl.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    return Err(TransportError::Timeout);
                }
                rem.min(idle_timeout)
            }
            None => idle_timeout,
        };
        let Some(text) = connection.next_text(step_timeout).await? else {
            return Err(TransportError::Protocol(
                "WebSocket 在 response.completed 前关闭".to_owned(),
            ));
        };
        if text.is_empty() {
            continue;
        }
        if is_prewarm {
            frames_seen += 1;
            bytes_seen = bytes_seen.saturating_add(text.len());
            if frames_seen > PREWARM_MAX_FRAMES || bytes_seen > PREWARM_MAX_BYTES {
                return Err(TransportError::Protocol(
                    "WebSocket 预热响应超过最大帧数或体积限制".to_owned(),
                ));
            }
        }
        let mut event = SseEvent::from_json(&text)?;
        if let Some(ts) = sanitize_metadata_event(&mut event) {
            turn_state = Some(ts);
        }
        if !is_prewarm && !wrapped_lite_function_names.is_empty() {
            sanitize_functions_namespace_event(&mut event, wrapped_lite_function_names);
        }
        if event.event_type == "codex.rate_limits" {
            if let Some(limits) = rate_limits_from_event(&event.json) {
                rate_limits.push(limits);
            }
        }
        if event.event_type == "response.completed" {
            let usage = usage_from_completed(&event.json)?;
            let value: Value = serde_json::from_str(&event.json)?;
            let response_id = value["response"]["id"]
                .as_str()
                .ok_or_else(|| TransportError::Protocol("完成事件缺少 response.id".to_owned()))?
                .to_owned();
            let output_items = value["response"]["output"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if !is_prewarm {
                events.push(event);
            }
            return Ok(ReadResponse {
                events,
                usage,
                rate_limits,
                turn_state,
                response_id,
                output_items,
            });
        }
        if is_prewarm && event.event_type == "response.incomplete" {
            if let Ok(value) = serde_json::from_str::<Value>(&event.json) {
                let reason = value
                    .pointer("/response/incomplete_details/reason")
                    .or_else(|| value.pointer("/incomplete_details/reason"))
                    .and_then(Value::as_str);
                if reason.is_some_and(|r| r.eq_ignore_ascii_case("content_filter")) {
                    return Err(TransportError::UpstreamEvent {
                        status: None,
                        body: event.json,
                    });
                }
            }
        }
        if event.event_type == "response.failed" || event.event_type == "error" {
            let value: Value = serde_json::from_str(&event.json)?;
            let code = value
                .pointer("/error/code")
                .or_else(|| value.pointer("/response/error/code"))
                .and_then(Value::as_str);
            if code == Some("previous_response_not_found") {
                return Err(TransportError::PreviousResponseNotFound);
            }
            return Err(TransportError::UpstreamEvent {
                status: structured_error_status(&event.json),
                body: event.json,
            });
        }
        if !is_prewarm {
            events.push(event);
        }
    }
}

async fn run_http(
    config: &TransportConfig,
    endpoints: &SessionEndpoints,
    state: &mut SessionState,
    request: &SessionRequest,
    rewrite_opts: &RewriteOptions,
    allow_fast_tier: bool,
) -> Result<SessionOutcome, TransportError> {
    let mut headers = with_turn_state(request, state);
    let logical_body: Value = serde_json::from_str(&request.body)?;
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
    let http_body = render_http_body(&request.body)?;
    let rewritten = rewrite_with_options(
        &http_body,
        &headers,
        TargetTransport::Http,
        &request.identity,
        &request.account_id,
        &request.access_token,
        rewrite_opts,
    )?;
    guard_outbound_frame(
        &rewritten.body,
        false,
        is_lite,
        rewrite_opts.analytics_enabled,
        allow_fast_tier,
    )?;
    let compressed = encode_http_body(rewritten.body.as_bytes());
    let response = http::post(&endpoints.http_url, rewritten.headers, compressed, config).await?;
    let status = response.status;
    let turn_state = response.turn_state().map(ToOwned::to_owned);
    let response_headers = response.headers.clone();
    let mut rate_limits = rate_limits_from_headers(&response.headers);
    if !(200..300).contains(&status) {
        let cf_mitigated = response.cf_mitigated().map(ToOwned::to_owned);
        let message = read_bounded_http_error(response, config.body_read_timeout, cf_mitigated.as_deref()).await;
        release_http_pin_on_request_error(state, status);
        return Err(TransportError::UpstreamStatus { status, message });
    }
    let mut body = response.body;
    let mut decoder = SseDecoder::default();
    let mut events = Vec::new();
    let mut usage = None;
    while let Some(chunk) = futures::StreamExt::next(&mut body).await {
        for event in decoder.push(&chunk?)? {
            collect_http_event(
                event,
                &mut events,
                &mut usage,
                &mut rate_limits,
                &request.wrapped_lite_function_names,
            )?;
        }
    }
    for event in decoder.finish()? {
        collect_http_event(
            event,
            &mut events,
            &mut usage,
            &mut rate_limits,
            &request.wrapped_lite_function_names,
        )?;
    }
    state.turn_state = turn_state.or_else(|| state.turn_state.clone());
    state.response_headers = response_headers;
    Ok(SessionOutcome {
        transport: SessionTransport::Http,
        events,
        usage,
        rate_limits,
        turn_state: state.turn_state.clone(),
        response_headers: state.response_headers.clone(),
    })
}

fn collect_http_event(
    mut event: SseEvent,
    events: &mut Vec<SseEvent>,
    usage: &mut Option<Usage>,
    rate_limits: &mut Vec<RateLimitSnapshot>,
    wrapped_lite_function_names: &[String],
) -> Result<(), TransportError> {
    let _ = sanitize_metadata_event(&mut event);
    if !wrapped_lite_function_names.is_empty() {
        sanitize_functions_namespace_event(&mut event, wrapped_lite_function_names);
    }
    if event.event_type == "response.completed" {
        *usage = usage_from_completed(&event.json)?;
    } else if event.event_type == "codex.rate_limits" {
        if let Some(limits) = rate_limits_from_event(&event.json) {
            rate_limits.push(limits);
        }
    } else if event.event_type == "response.failed" || event.event_type == "error" {
        return Err(TransportError::UpstreamEvent {
            status: structured_error_status(&event.json),
            body: event.json.clone(),
        });
    }
    events.push(event);
    Ok(())
}

/// 按精确入站白名单重建发往改写层的请求头（绝不透传客户端带入的 `x-codex-turn-state` 或未知头），
/// 仅在当前 `(account_id, thread_id)` 持有上游签发的 `turn_state` 时显式回填。
fn with_turn_state(request: &SessionRequest, state: &SessionState) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = request
        .client_headers
        .iter()
        .filter(|(name, _)| crate::vendor::headers::is_allowed_inbound_responses_header(name))
        .cloned()
        .collect();
    if let Some(turn_state) = &state.turn_state {
        headers.push(("x-codex-turn-state".to_owned(), turn_state.clone()));
    }
    headers
}

/// 使用受限体积与超时的 `into_bytes_with_timeout` 读取非 2xx HTTP 错误体，防止无限缓冲或悬挂租约。
pub(super) async fn read_bounded_http_error(
    response: http::HttpResponse,
    timeout: Duration,
    cf_mitigated: Option<&str>,
) -> String {
    let mut message = match response.into_bytes_with_timeout(timeout).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) => format!("读取上游错误响应体失败: {error}"),
    };
    if let Some(cf) = cf_mitigated {
        if !message.to_ascii_lowercase().contains("cf-mitigated") {
            if !message.is_empty() {
                message.push(' ');
            }
            message.push_str(&format!("cf-mitigated={cf}"));
        }
    }
    message
}

/// 从任意 WS / SSE 事件的 `headers`、`response.headers` 或 `metadata.headers` 提取 `x-codex-turn-state`，
/// 并在发送给下游前**大小写无关地将其从事件 JSON 中删除**，杜绝服务端票据泄漏（不依赖事件名匹配）。
pub(super) fn sanitize_metadata_event(event: &mut SseEvent) -> Option<String> {
    event.sanitize_turn_state_headers()
}

/// 当 B 线 Lite 将顶层 function tools 包装进 `additional_tools` (`namespace: "functions"`) 时，
/// 直接解析目标事件 JSON（不做易被 Unicode 转义绕过的原始子串预筛），仅当工具名命中
/// `wrapped_lite_function_names` 且 `namespace` 缺失或为 `"functions"` 时剥离
/// `"namespace": "functions"` 与 `"functions."` 名称前缀，同时覆盖 `response.function_call_arguments.done`。
pub(super) fn sanitize_functions_namespace_event(
    event: &mut SseEvent,
    wrapped_lite_function_names: &[String],
) {
    if wrapped_lite_function_names.is_empty() {
        return;
    }
    let Ok(mut value) = serde_json::from_str::<Value>(&event.json) else {
        return;
    };
    let canonical_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or(event.event_type.as_str())
        .to_owned();
    if !matches!(
        canonical_type.as_str(),
        "response.output_item.added"
            | "response.output_item.done"
            | "response.completed"
            | "response.incomplete"
            | "response.function_call_arguments.done"
    ) {
        return;
    }
    let mut changed = false;
    if canonical_type == "response.function_call_arguments.done" {
        changed |= strip_wrapped_function_call_args_done(&mut value, wrapped_lite_function_names);
    }
    if let Some(item) = value.get_mut("item") {
        changed |= strip_function_call_namespace(item, wrapped_lite_function_names);
    }
    if let Some(items) = value
        .get_mut("response")
        .and_then(|resp| resp.get_mut("output"))
        .and_then(Value::as_array_mut)
    {
        for item in items {
            changed |= strip_function_call_namespace(item, wrapped_lite_function_names);
        }
    }
    if changed {
        if let Ok(serialized) = serde_json::to_string(&value) {
            event.json = serialized;
        }
    }
}

fn strip_function_call_namespace(item: &mut Value, wrapped_names: &[String]) -> bool {
    let Some(obj) = item.as_object_mut() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("function_call") {
        return false;
    }
    let has_functions_ns = match obj.get("namespace").and_then(Value::as_str) {
        Some("functions") => true,
        // 显式非 "functions" 命名空间（例如 MCP 工具）绝不触碰，即便 name 以 "functions." 开头。
        Some(_) => return false,
        None => false,
    };
    let (renamed, matched) = match obj.get("name").and_then(Value::as_str) {
        Some(raw_name) => {
            let bare_name = raw_name.strip_prefix("functions.").unwrap_or(raw_name);
            if bare_name.is_empty() || !wrapped_names.iter().any(|w| w == bare_name) {
                (None, false)
            } else if raw_name != bare_name {
                (Some(bare_name.to_owned()), true)
            } else {
                (None, true)
            }
        }
        None => return false,
    };
    if !matched {
        return false;
    }
    let mut changed = false;
    if has_functions_ns {
        obj.remove("namespace");
        changed = true;
    }
    if let Some(new_name) = renamed {
        obj.insert("name".to_owned(), Value::String(new_name));
        changed = true;
    }
    changed
}

fn strip_wrapped_function_call_args_done(value: &mut Value, wrapped_names: &[String]) -> bool {
    let Some(obj) = value.as_object_mut() else {
        return false;
    };
    let has_functions_ns = match obj.get("namespace").and_then(Value::as_str) {
        Some("functions") => true,
        Some(_) => return false,
        None => false,
    };
    let (renamed, matched) = match obj.get("name").and_then(Value::as_str) {
        Some(raw_name) => {
            let bare_name = raw_name.strip_prefix("functions.").unwrap_or(raw_name);
            if bare_name.is_empty() || !wrapped_names.iter().any(|w| w == bare_name) {
                (None, false)
            } else if raw_name != bare_name {
                (Some(bare_name.to_owned()), true)
            } else {
                (None, true)
            }
        }
        None => return false,
    };
    if !matched {
        return false;
    }
    let mut changed = false;
    if has_functions_ns {
        obj.remove("namespace");
        changed = true;
    }
    if let Some(new_name) = renamed {
        obj.insert("name".to_owned(), Value::String(new_name));
        changed = true;
    }
    changed
}

/// 从任意上游事件 JSON 的 `headers` / `response.headers` / `metadata.headers` 提取服务端签发的 `x-codex-turn-state`。
pub(super) fn turn_state_from_event(text: &str) -> Option<String> {
    extract_turn_state_from_json(text)
}

/// 适配长思考模型（`gpt-6.3-astra` / `persistent` / `ultra` / `max` / `xhigh`）的流空闲超时。
/// 当配置本身是短测试超时（`< 30s`）时原样尊重测试配置，避免单测挂起。
pub(super) fn effective_stream_idle_timeout(base: Duration, logical_body: &Value) -> Duration {
    if base < Duration::from_secs(30) {
        return base;
    }
    let is_astra = logical_body
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(|m| m.trim().to_ascii_lowercase().starts_with("gpt-6.3-astra"));
    let top_effort = logical_body
        .pointer("/reasoning/effort")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    // 持久模式/动态切换推理档位可通过 input 末尾的 `configuration_update` 热升级到 persistent/ultra/max；
    // 当顶层 `reasoning.effort` 为 `"disabled"` 时，真客户端把生效档位写在 `x-codex-turn-metadata.reasoning_effort`。
    let updated_effort = logical_body
        .get("input")
        .and_then(Value::as_array)
        .and_then(|items| {
            items.iter().rev().find_map(|item| {
                (item.get("type").and_then(Value::as_str) == Some("configuration_update"))
                    .then(|| {
                        item.pointer("/reasoning/effort")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().to_ascii_lowercase())
                    })
                    .flatten()
            })
        });
    let turn_meta_effort = logical_body
        .pointer("/client_metadata/x-codex-turn-metadata")
        .and_then(Value::as_str)
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|tm| {
            tm.get("reasoning_effort")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
        });
    let effort = updated_effort
        .or_else(|| match top_effort.as_deref() {
            Some("disabled") | None => turn_meta_effort,
            _ => None,
        })
        .or(top_effort);
    match effort.as_deref() {
        Some("persistent" | "ultra" | "max") => base.max(Duration::from_secs(900)),
        Some("xhigh") => {
            if is_astra {
                base.max(Duration::from_secs(900))
            } else {
                base.max(Duration::from_secs(600))
            }
        }
        _ if is_astra => base.max(Duration::from_secs(900)),
        _ => base,
    }
}

fn request_is_lite(body: &Value) -> bool {
    let has_additional_tools = body["input"]
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item["type"] == "additional_tools"));
    has_additional_tools
        || body
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(crate::translator::model_uses_responses_lite)
}

/// 计算逻辑请求体对应的 `x-codex-routing-hint`（供 WS 连接复用比对，变化时重连握手）。
pub(super) fn body_routing_hint(body: &Value) -> Option<String> {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let tier = body
        .get("service_tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| crate::translator::ALLOWED_WIRE_SERVICE_TIERS.contains(s));
    Some(crate::translator::format_routing_hint(model, tier))
}

/// 外发报文 fail-closed 白名单守卫：发送任何 WS prewarm / WS formal / HTTP 请求体前强制执行。
pub(super) fn guard_outbound_frame(
    body: &str,
    is_prewarm: bool,
    is_lite: bool,
    analytics_enabled: bool,
    allow_fast_tier: bool,
) -> Result<(), TransportError> {
    crate::translator::validate_outbound_frame_with_options(
        body,
        is_prewarm,
        is_lite,
        analytics_enabled,
        allow_fast_tier,
    )
    .map_err(|reason| TransportError::LocalSchema(format!("外发报文白名单守卫拦截: {reason}")))
}

/// HTTP 回退本身回了请求级 4xx:问题不在 WebSocket,不该再把线程钉在 HTTP 上。
fn release_http_pin_on_request_error(state: &mut SessionState, status: u16) {
    if state.is_http_fallback_active() && matches!(status, 400 | 404 | 413 | 422) {
        tracing::warn!(status, "codex HTTP 回退回了请求级错误,线程解除 HTTP 固定,下一轮重新走 WebSocket");
        state.clear_http_fallback();
        state.failures = 0;
    }
}

/// 严禁触发 HTTP 回退重放的状态码：本地出站 schema 校验失败、确定性上游拒绝（含无状态码内容策略拒答、
/// 嵌套 `response.failed`、认证/计费/配额/限流/内容级 400）以及 Cloudflare 挑战。
pub(super) fn should_skip_http_fallback(error: &TransportError) -> bool {
    if is_request_rejected(error) {
        return true;
    }
    match error {
        TransportError::LocalSchema(_) => true,
        TransportError::RequestWritten(inner) => should_skip_http_fallback(inner),
        TransportError::UpstreamStatus { status, message } => {
            matches!(*status, 401 | 402 | 403 | 429)
                || message.to_ascii_lowercase().contains("cf-mitigated")
                || crate::auth::is_definitive_upstream_rejection_event(Some(*status), message)
        }
        TransportError::UpstreamEvent { status, body } => {
            crate::auth::is_definitive_upstream_rejection_event(*status, body)
        }
        _ => false,
    }
}

/// 仅 `426 Upgrade Required` 表示上游要求协议降级到 HTTP。
pub(super) fn is_upgrade_required_426(error: &TransportError) -> bool {
    match error {
        TransportError::RequestWritten(inner) => is_upgrade_required_426(inner),
        TransportError::UpstreamStatus { status: 426, .. } => true,
        _ => false,
    }
}

/// 上游明确判定「请求本身无效」(400 invalid_request_error):换 HTTP 重发也一样被拒。
///
/// 2026-11-21 线上:客户端要 json_object 输出却没在消息里写 "json",上游在 WS 上回 400;
/// 网关把它当连接故障退回 HTTP,HTTP 的报错文案没解析出来,客户端只看到「请检查请求参数」,
/// 整个线程还被钉到了 HTTP(真 Codex 一直走 WS)。这类错误直接把上游原因回给客户端。
/// 连接到龄、previous_response 失效虽然也是 400,但属传输层问题,照旧走重连 / 退回逻辑。
fn is_request_rejected(error: &TransportError) -> bool {
    const TRANSPORT_CODES: &[&str] = &["websocket_connection_limit_reached", "previous_response_not_found"];
    let (status, body) = match error {
        TransportError::RequestWritten(inner) => return is_request_rejected(inner),
        TransportError::UpstreamEvent { status, body } => (*status, body),
        _ => return false,
    };
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let detail = value.get("error").or_else(|| value.pointer("/response/error"));
    let kind = detail.and_then(|d| d.get("type")).and_then(Value::as_str);
    let code = detail.and_then(|d| d.get("code")).and_then(Value::as_str);
    status.or_else(|| structured_error_status(body)) == Some(400)
        && kind == Some("invalid_request_error")
        && !code.is_some_and(|code| TRANSPORT_CODES.contains(&code))
}

fn incremental_input(
    previous_request: &Value,
    output_items: &[Value],
    current_request: &Value,
) -> Result<Vec<Value>, ()> {
    if !request_properties_equal(previous_request, current_request) {
        return Err(());
    }
    let previous_input = previous_request["input"].as_array().ok_or(())?;
    let current_input = current_request["input"].as_array().ok_or(())?;
    let baseline = previous_input.iter().chain(output_items);
    let mut current = current_input.iter();
    for previous in baseline {
        let Some(current) = current.next() else {
            return Err(());
        };
        if !items_equal_ignoring_internal(previous, current) {
            return Err(());
        }
    }
    Ok(current.cloned().collect())
}

const INCREMENTAL_PROPERTY_KEYS: &[&str] = &[
    "model",
    "instructions",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "store",
    "stream",
    "include",
    "service_tier",
    "prompt_cache_key",
    "prompt_cache_options",
    "text",
    "max_output_tokens",
    "truncation",
];

/// 「历史不连续」的结构化原因(只含字段名、条目序号和类型,**不含任何内容**),写进日志排查用。
pub(crate) fn explain_discontinuity(previous_request: &Value, output_items: &[Value], current_request: &Value) -> String {
    let changed: Vec<&str> = INCREMENTAL_PROPERTY_KEYS
        .iter()
        .copied()
        .filter(|k| previous_request[*k] != current_request[*k])
        .collect();
    if !changed.is_empty() {
        return format!("请求属性变化: {changed:?}");
    }
    let (Some(prev), Some(cur)) = (previous_request["input"].as_array(), current_request["input"].as_array()) else {
        return "input 不是数组".to_owned();
    };
    let baseline: Vec<&Value> = prev.iter().chain(output_items).collect();
    if cur.len() < baseline.len() {
        return format!("本次 input 比上轮 input+输出短: {} < {}+{}", cur.len(), prev.len(), output_items.len());
    }
    for (i, (p, c)) in baseline.iter().zip(cur).enumerate() {
        if items_equal_ignoring_internal(p, c) {
            continue;
        }
        let ty = |v: &Value| v["type"].as_str().unwrap_or("?").to_owned();
        let keys = |v: &Value| v.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
        let differing: Vec<String> = match (p.as_object(), c.as_object()) {
            (Some(po), Some(co)) => po
                .keys()
                .chain(co.keys())
                .filter(|k| po.get(*k) != co.get(*k))
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
            _ => vec![],
        };
        let source = if i < prev.len() { "上轮 input" } else { "上轮输出" };
        return format!(
            "第 {i} 项不同(来自{source}): 上轮 type={} keys={:?};本次 type={} keys={:?};不同字段={differing:?}",
            ty(p), keys(p), ty(c), keys(c)
        );
    }
    "未知".to_owned()
}

fn request_properties_equal(previous: &Value, current: &Value) -> bool {
    INCREMENTAL_PROPERTY_KEYS
        .iter()
        .all(|key| previous[*key] == current[*key])
}

fn items_equal_ignoring_internal(previous: &Value, current: &Value) -> bool {
    if previous == current {
        return true;
    }
    // P1-4：`additional_tools` 与 `tool_search_output` 携带用户工具 JSON Schema，
    // 必须按结构逐字节严格比对，绝不得递归剥离或忽略其中任何同名属性。
    if matches!(
        previous.get("type").and_then(Value::as_str),
        Some("additional_tools" | "tool_search_output")
    ) || matches!(
        current.get("type").and_then(Value::as_str),
        Some("additional_tools" | "tool_search_output")
    ) {
        return false;
    }
    // 推理条目由 id + encrypted_content 唯一确定。客户端回传的形态随来源变化:内存里的不带
    // `content`,resume 从本地记录恢复的又带上;上游输出还多 `metadata`(2026-11-19 真号联调)。
    // 两边都有的标识必须一致,且至少有一个标识两边都有,才算同一条。
    if previous["type"] == "reasoning" && current["type"] == "reasoning" {
        let mut compared = false;
        for key in ["id", "encrypted_content"] {
            match (previous.get(key).filter(|v| !v.is_null()), current.get(key).filter(|v| !v.is_null())) {
                (Some(p), Some(c)) if p == c => compared = true,
                (Some(_), Some(_)) => return false,
                _ => {}
            }
        }
        if compared {
            return true;
        }
    }
    // 仅用于内存前缀增量比对（绝不参与出站构造）：按正向白名单投影出用于比对的 canonical 对象，
    // 客户端未回传的可选上游输出元信息（`metadata` / `status` / `annotations` / `logprobs`）仅在
    // `current` 显式携带时纳入比对；`internal_chat_message_metadata_passthrough` 不参与前缀等价比对。
    let prev_projected = project_item_for_prefix_compare(previous, current);
    let cur_projected = project_item_for_prefix_compare(current, current);
    prev_projected == cur_projected
}

/// 仅用于内存增量前缀比对的条目顶层正向投影白名单（不参与出站报文构造）。
const PREFIX_COMPARE_BASE_ITEM_KEYS: &[&str] = &[
    "type",
    "id",
    "role",
    "content",
    "call_id",
    "name",
    "namespace",
    "arguments",
    "input",
    "output",
    "summary",
    "encrypted_content",
    "action",
    "execution",
    "tools",
    "phase",
    "queries",
    "encrypted_content_version",
];

/// 上游输出条目里、客户端回传时可能省略的可选元信息键：仅当 `current` 显式携带时纳入前缀比对。
const PREFIX_COMPARE_OPTIONAL_ITEM_KEYS: &[&str] = &["metadata", "status"];

/// 文本/内容块的正向投影白名单（不参与出站报文构造）。
const PREFIX_COMPARE_BASE_CONTENT_KEYS: &[&str] = &[
    "type",
    "text",
    "image_url",
    "detail",
    "file_id",
    "file_data",
    "filename",
    "refusal",
];

/// 内容块里客户端回传时可能省略的可选元信息键：仅当 `current` 显式携带时纳入前缀比对。
const PREFIX_COMPARE_OPTIONAL_CONTENT_KEYS: &[&str] = &["annotations", "logprobs"];

fn project_item_for_prefix_compare(item: &Value, reference_current: &Value) -> Value {
    let Some(obj) = item.as_object() else {
        return item.clone();
    };
    let cur_obj = reference_current.as_object();
    let cur_content = cur_obj
        .and_then(|o| o.get("content"))
        .and_then(Value::as_array);
    let mut out = serde_json::Map::new();
    for (k, v) in obj {
        if v.is_null() {
            continue;
        }
        let is_base = PREFIX_COMPARE_BASE_ITEM_KEYS.contains(&k.as_str());
        let is_opt_included = PREFIX_COMPARE_OPTIONAL_ITEM_KEYS.contains(&k.as_str())
            && cur_obj.is_some_and(|o| o.get(k).is_some_and(|cv| !cv.is_null()));
        if !is_base && !is_opt_included {
            continue;
        }
        if k == "content" {
            if let Some(parts) = v.as_array() {
                let projected_parts: Vec<Value> = parts
                    .iter()
                    .map(|part| project_content_part_for_prefix_compare(part, cur_content))
                    .collect();
                out.insert(k.clone(), Value::Array(projected_parts));
                continue;
            }
        }
        out.insert(k.clone(), v.clone());
    }
    Value::Object(out)
}

fn project_content_part_for_prefix_compare(
    part: &Value,
    cur_content: Option<&Vec<Value>>,
) -> Value {
    let Some(obj) = part.as_object() else {
        return part.clone();
    };
    let mut out = serde_json::Map::new();
    for (k, v) in obj {
        if v.is_null() {
            continue;
        }
        let is_base = PREFIX_COMPARE_BASE_CONTENT_KEYS.contains(&k.as_str());
        let is_opt_included = PREFIX_COMPARE_OPTIONAL_CONTENT_KEYS.contains(&k.as_str())
            && cur_content.is_some_and(|parts| {
                parts
                    .iter()
                    .any(|p| p.get(k).is_some_and(|cv| !cv.is_null()))
            });
        if is_base || is_opt_included {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

fn record_rendered_payload(slot: &std::sync::Arc<std::sync::Mutex<Option<String>>>, body: &str) {
    *slot.lock().unwrap_or_else(|poison| poison.into_inner()) =
        Some(sanitize_upstream_payload(body));
}

/// 请求日志只保留增量排查所需结构，绝不保存令牌、用户输入或工作区元数据。
pub fn sanitize_upstream_payload(body: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return "{}".to_owned();
    };
    let mut output = serde_json::Map::new();
    for key in [
        "type",
        "generate",
        "model",
        "stream",
        "store",
        "previous_response_id",
        "prompt_cache_key",
        "parallel_tool_calls",
        "service_tier",
        "reasoning",
        "include",
    ] {
        if let Some(value) = value.get(key) {
            output.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(input) = value.get("input").and_then(Value::as_array) {
        output.insert(
            "input".to_owned(),
            serde_json::json!({
                "count": input.len(),
                "types": input.iter().map(|item| {
                    item.get("type").and_then(Value::as_str).unwrap_or("unknown")
                }).collect::<Vec<_>>(),
            }),
        );
    }
    if let Some(tools) = value.get("tools").and_then(Value::as_array) {
        output.insert(
            "tools".to_owned(),
            serde_json::json!({
                "count": tools.len(),
                "types": tools.iter().map(|item| {
                    item.get("type").and_then(Value::as_str).unwrap_or("unknown")
                }).collect::<Vec<_>>(),
            }),
        );
    }
    if let Some(metadata) = value.get("client_metadata").and_then(Value::as_object) {
        output.insert(
            "client_metadata".to_owned(),
            serde_json::json!({"keys": metadata.keys().collect::<Vec<_>>()}),
        );
    }
    Value::Object(output).to_string()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn http_request_error_releases_http_pin() {
        let mut state = SessionState {
            http_fallback_until: Some(Instant::now() + Duration::from_secs(120)),
            failures: 3,
            ..SessionState::default()
        };
        release_http_pin_on_request_error(&mut state, 503);
        assert!(state.is_http_fallback_active(), "5xx 仍是传输问题,保持 HTTP");
        release_http_pin_on_request_error(&mut state, 429);
        assert!(state.is_http_fallback_active(), "限流不解钉");
        release_http_pin_on_request_error(&mut state, 400);
        assert!(!state.is_http_fallback_active(), "请求级 400 解钉,下一轮回到 WS");
        assert_eq!(state.failures, 0);
    }

    #[test]
    fn ws_401_402_403_429_skip_http_fallback_and_only_426_triggers_upgrade_fallback() {
        for status in [401, 402, 403, 429] {
            let err = TransportError::UpstreamStatus {
                status,
                message: "rejected".to_owned(),
            };
            assert!(should_skip_http_fallback(&err), "status {status} 不得回退 HTTP");
            assert!(!is_upgrade_required_426(&err));
        }
        let cf = TransportError::UpstreamStatus {
            status: 503,
            message: "cf-mitigated: challenge".to_owned(),
        };
        assert!(should_skip_http_fallback(&cf));

        let upgrade = TransportError::UpstreamStatus {
            status: 426,
            message: "Upgrade Required".to_owned(),
        };
        assert!(!should_skip_http_fallback(&upgrade));
        assert!(is_upgrade_required_426(&upgrade));

        let transient = TransportError::UpstreamStatus {
            status: 502,
            message: "bad gateway".to_owned(),
        };
        assert!(!should_skip_http_fallback(&transient));
        assert!(!is_upgrade_required_426(&transient));
    }

    #[test]
    fn turn_state_is_extracted_from_response_metadata_and_client_header_is_stripped() {
        let event = json!({
            "type": "response.metadata",
            "headers": {
                "X-Codex-Turn-State": "server-issued-ts-1",
                "x-request-id": "req-1"
            }
        })
        .to_string();
        assert_eq!(
            turn_state_from_event(&event),
            Some("server-issued-ts-1".to_owned())
        );

        let request = SessionRequest {
            account_id: "acct".to_owned(),
            thread_id: "t".to_owned(),
            turn_id: "turn".to_owned(),
            identity: CodexIdentity::generate("ts-test"),
            access_token: "tok".to_owned(),
            client_headers: vec![
                ("x-codex-turn-state".to_owned(), "spoofed-client-ts".to_owned()),
                ("session-id".to_owned(), "s".to_owned()),
            ],
            body: "{}".to_owned(),
            wrapped_lite_function_names: Vec::new(),
            rendered_payload: None,
        };
        let empty_state = SessionState::default();
        let stripped = with_turn_state(&request, &empty_state);
        assert!(stripped.iter().all(|(k, _)| !k.eq_ignore_ascii_case("x-codex-turn-state")));

        let server_state = SessionState {
            turn_state: Some("server-issued-ts-1".to_owned()),
            ..SessionState::default()
        };
        let replaced = with_turn_state(&request, &server_state);
        assert_eq!(
            replaced
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-codex-turn-state"))
                .map(|(_, v)| v.as_str()),
            Some("server-issued-ts-1")
        );
    }

    #[test]
    fn request_properties_equal_detects_instructions_max_output_tokens_and_truncation() {
        let base = json!({
            "model": "gpt-6.3-astra",
            "instructions": "v1",
            "max_output_tokens": 1000,
            "truncation": "auto",
            "input": [{"type": "message", "role": "user", "content": []}]
        });
        assert!(request_properties_equal(&base, &base));

        for (field, val) in [
            ("instructions", json!("v2")),
            ("max_output_tokens", json!(2000)),
            ("truncation", json!("disabled")),
        ] {
            let mut mutated = base.clone();
            mutated[field] = val;
            assert!(!request_properties_equal(&base, &mutated), "{field} 变化必须打断增量");
            assert!(
                explain_discontinuity(&base, &[], &mutated).contains(field),
                "explain_discontinuity 应报告 {field}"
            );
        }
    }

    #[test]
    fn long_thinking_idle_timeout_scales_for_astra_and_persistent_without_breaking_short_tests() {
        let short_test = Duration::from_millis(40);
        let astra = json!({"model": "gpt-6.3-astra", "reasoning": {"effort": "persistent"}});
        assert_eq!(effective_stream_idle_timeout(short_test, &astra), short_test);

        let prod_base = Duration::from_secs(300);
        assert_eq!(
            effective_stream_idle_timeout(prod_base, &astra),
            Duration::from_secs(900)
        );
        let persistent_other = json!({"model": "gpt-5.5", "reasoning": {"effort": "persistent"}});
        assert_eq!(
            effective_stream_idle_timeout(prod_base, &persistent_other),
            Duration::from_secs(900)
        );
        let xhigh_other = json!({"model": "gpt-5.5", "reasoning": {"effort": "xhigh"}});
        assert_eq!(
            effective_stream_idle_timeout(prod_base, &xhigh_other),
            Duration::from_secs(600)
        );
        let medium_other = json!({"model": "gpt-5.5", "reasoning": {"effort": "medium"}});
        assert_eq!(effective_stream_idle_timeout(prod_base, &medium_other), prod_base);
        let promoted_via_cu = json!({
            "model": "gpt-5.5",
            "reasoning": {"effort": "medium"},
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "configuration_update", "reasoning": {"effort": "persistent"}}
            ]
        });
        assert_eq!(
            effective_stream_idle_timeout(prod_base, &promoted_via_cu),
            Duration::from_secs(900)
        );
        let disabled_top_persistent_meta = json!({
            "model": "gpt-5.5",
            "reasoning": {"effort": "disabled", "context": "all_turns"},
            "client_metadata": {
                "x-codex-turn-metadata": r#"{"reasoning_effort":"persistent"}"#
            }
        });
        assert_eq!(
            effective_stream_idle_timeout(prod_base, &disabled_top_persistent_meta),
            Duration::from_secs(900)
        );
    }

    #[test]
    fn sanitize_metadata_event_extracts_and_strips_turn_state_case_insensitively() {
        let mut event = SseEvent::from_json(
            &json!({
                "type": "response.metadata",
                "headers": {
                    "X-Codex-Turn-State": "srv-secret-ticket",
                    "x-request-id": "req-42"
                }
            })
            .to_string(),
        )
        .unwrap();
        let extracted = sanitize_metadata_event(&mut event);
        assert_eq!(extracted.as_deref(), Some("srv-secret-ticket"));
        assert!(
            !event.json.to_ascii_lowercase().contains("x-codex-turn-state"),
            "事件 JSON 不得残留 x-codex-turn-state: {}",
            event.json
        );
        assert!(
            !event.json.contains("srv-secret-ticket"),
            "事件 JSON 不得残留票据值: {}",
            event.json
        );
        let parsed: Value = serde_json::from_str(&event.json).unwrap();
        assert_eq!(parsed["headers"]["x-request-id"], "req-42");

        // R1 #5: 无论 SSE 事件名是什么，嵌套在 response.headers 中的 x-codex-turn-state 也必须被提取并剥离
        let mut nested = SseEvent {
            event_type: "response.created".to_owned(),
            json: json!({
                "type": "response.created",
                "response": {
                    "id": "resp_1",
                    "headers": {
                        "x-codex-turn-state": "nested-ticket-99",
                        "openai-model": "gpt-6.3-astra",
                        "x-trace": "must-drop"
                    }
                }
            })
            .to_string(),
        };
        assert_eq!(
            sanitize_metadata_event(&mut nested).as_deref(),
            Some("nested-ticket-99")
        );
        assert!(!nested.json.to_ascii_lowercase().contains("x-codex-turn-state"));
        assert!(!nested.json.contains("nested-ticket-99"));
        let nested_parsed: Value = serde_json::from_str(&nested.json).unwrap();
        assert_eq!(nested_parsed["response"]["headers"]["openai-model"], "gpt-6.3-astra");
        assert!(nested_parsed["response"]["headers"].get("x-trace").is_none());
    }

    #[tokio::test]
    async fn buffered_run_does_not_replay_over_http_after_formal_ws_write() {
        use futures::{SinkExt, StreamExt};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::protocol::Message;

        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_hits = std::sync::Arc::new(AtomicUsize::new(0));
        let http_hits_clone = http_hits.clone();
        let http_task = tokio::spawn(async move {
            if let Ok((_stream, _)) = http_listener.accept().await {
                http_hits_clone.fetch_add(1, Ordering::SeqCst);
            }
        });
        let ws_task = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _prewarm = socket.next().await.unwrap().unwrap();
            socket
                .send(Message::Text(
                    json!({"type":"response.completed","response":{"id":"prewarm-1","output":[],"usage":{"input_tokens":1,"output_tokens":0}}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            // 收到正式帧后直接断开，模拟已提交后断连
            let _formal = socket.next().await.unwrap().unwrap();
        });

        let mut manager = CodexSessionManager::new(
            TransportConfig::default(),
            SessionEndpoints {
                websocket_url: format!("ws://{ws_addr}/backend-api/codex/responses"),
                http_url: format!("http://{http_addr}/backend-api/codex/responses"),
            },
        );
        let identity = CodexIdentity::generate("run-no-replay");
        let turn1_id = "11111111-1111-4111-8111-111111111111";
        let req = SessionRequest {
            account_id: "acct-run".to_owned(),
            thread_id: "thread-run".to_owned(),
            turn_id: turn1_id.to_owned(),
            identity: identity.clone(),
            access_token: "tok".to_owned(),
            client_headers: Vec::new(),
            body: json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "client_metadata": {
                    "turn_id": turn1_id,
                    "guardian_credits_requested": "true",
                    "x-codex-turn-metadata": json!({"installation_id": identity.installation_id, "turn_id": turn1_id, "analytics_enabled": false}).to_string()
                }
            })
            .to_string(),
            wrapped_lite_function_names: Vec::new(),
            rendered_payload: None,
        };
        let err = manager.run(req).await.unwrap_err();
        assert!(
            matches!(err, TransportError::RequestWritten(_)),
            "正式帧已写出后断连必须返回 RequestWritten: {err:?}"
        );
        assert_eq!(
            http_hits.load(Ordering::SeqCst),
            0,
            "buffered run() 严禁在正式 WS 帧写出后回退 HTTP 重放"
        );
        http_task.abort();
        ws_task.await.unwrap();
    }

    #[tokio::test]
    async fn ws_prewarm_caps_endless_nonterminal_frames_and_reused_ws_omits_stale_handshake_headers() {
        use futures::{SinkExt, StreamExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        use tokio_tungstenite::tungstenite::protocol::Message;

        // 1) 预热帧数上限测试：服务端持续推非终态帧，客户端必须在达到上限时中止
        let spam_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let spam_addr = spam_listener.local_addr().unwrap();
        let spam_task = tokio::spawn(async move {
            let (stream, _) = spam_listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _prewarm = socket.next().await.unwrap().unwrap();
            for _ in 0..(PREWARM_MAX_FRAMES + 20) {
                if socket
                    .send(Message::Text(r#"{"type":"codex.rate_limits"}"#.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let spam_mgr = std::sync::Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
            TransportConfig {
                connect_timeout: Duration::from_millis(100),
                websocket_retries: 0,
                ..TransportConfig::default()
            },
            SessionEndpoints {
                websocket_url: format!("ws://{spam_addr}/backend-api/codex/responses"),
                http_url: "not-a-valid-http-url".to_owned(),
            },
        )));
        let identity = CodexIdentity::generate("prewarm-cap");
        let turn1_id = "11111111-1111-4111-8111-111111111111";
        let req = SessionRequest {
            account_id: "acct-spam".to_owned(),
            thread_id: "thread-spam".to_owned(),
            turn_id: turn1_id.to_owned(),
            identity: identity.clone(),
            access_token: "tok".to_owned(),
            client_headers: Vec::new(),
            body: json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "client_metadata": {
                    "turn_id": turn1_id,
                    "guardian_credits_requested": "true",
                    "x-codex-turn-metadata": json!({"installation_id": identity.installation_id, "turn_id": turn1_id, "analytics_enabled": false}).to_string()
                }
            })
            .to_string(),
            wrapped_lite_function_names: Vec::new(),
            rendered_payload: None,
        };
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            CodexSessionManager::stream(spam_mgr, req.clone()),
        )
        .await
        .expect("无限非终态预热帧必须及时触发上限错误")
        .err()
        .expect("不应成功");
        let _ = err;
        spam_task.await.unwrap();

        // 2) 复用 WS 不重发首次握手响应头，且 response_headers_observed_at 仅首轮为 Some
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let ws_task = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_hdr_async(
                stream,
                |_req: &Request, mut resp: Response| {
                    resp.headers_mut().insert(
                        "x-codex-primary-used-percent",
                        ::http::HeaderValue::from_static("12"),
                    );
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            let _prewarm = socket.next().await.unwrap().unwrap();
            socket
                .send(Message::Text(
                    json!({"type":"response.completed","response":{"id":"prewarm-1","output":[],"usage":{"input_tokens":1,"output_tokens":0}}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            for turn in 1..=2 {
                let _formal = socket.next().await.unwrap().unwrap();
                socket
                    .send(Message::Text(
                        json!({"type":"response.completed","response":{"id":format!("resp-{turn}"),"output":[],"usage":{"input_tokens":2,"output_tokens":1}}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
        });
        let reuse_mgr = std::sync::Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
            TransportConfig::default(),
            SessionEndpoints {
                websocket_url: format!("ws://{ws_addr}/backend-api/codex/responses"),
                http_url: "http://127.0.0.1:1/unreachable".to_owned(),
            },
        )));
        let mut s1 = CodexSessionManager::stream(reuse_mgr.clone(), req.clone())
            .await
            .unwrap();
        assert!(
            s1.response_headers()
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-codex-primary-used-percent")),
            "新建 WS 首轮应带握手头"
        );
        assert!(s1.response_headers_observed_at().is_some());
        while let Some(ev) = s1.next().await {
            ev.unwrap();
        }
        drop(s1);

        let mut s2 = CodexSessionManager::stream(reuse_mgr, req).await.unwrap();
        assert!(
            s2.response_headers().is_empty(),
            "复用 WS 轮次绝不得重发首次握手的陈旧额度头: {:?}",
            s2.response_headers()
        );
        assert!(s2.response_headers_observed_at().is_none());
        while let Some(ev) = s2.next().await {
            ev.unwrap();
        }
        ws_task.await.unwrap();
    }

    #[tokio::test]
    async fn http_fallback_expiry_to_fresh_ws_sends_full_history() {
        use futures::{SinkExt, StreamExt};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::protocol::Message;

        // 启动一个本地 HTTP SSE 服务端（供 Turn 1 走 HTTP 回退完成并写入 last_request/last_response）
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_task = tokio::spawn(async move {
            let (mut stream, _) = http_listener.accept().await.unwrap();
            let mut buf = vec![0_u8; 4096];
            let _ = stream.read(&mut buf).await;
            let sse = concat!(
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-http-1\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"id\":\"msg_a1\",\"content\":[{\"type\":\"output_text\",\"text\":\"ans1\"}]}],\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
                sse.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        // 启动一个本地 WS 服务端（供 HTTP 回退过期后 Turn 2 新建 WS 连接）
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let captured_clone = captured.clone();
        let ws_task = tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            // prewarm
            let prewarm = match socket.next().await.unwrap().unwrap() {
                Message::Text(t) => serde_json::from_str::<Value>(&t).unwrap(),
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!(prewarm["generate"], false);
            socket
                .send(Message::Text(
                    json!({"type":"response.completed","response":{"id":"prewarm-1","output":[],"usage":{"input_tokens":1,"output_tokens":0}}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            // formal Turn 2
            let formal = match socket.next().await.unwrap().unwrap() {
                Message::Text(t) => serde_json::from_str::<Value>(&t).unwrap(),
                other => panic!("unexpected {other:?}"),
            };
            captured_clone.lock().unwrap().push(formal);
            socket
                .send(Message::Text(
                    json!({"type":"response.completed","response":{"id":"resp-ws-2","output":[],"usage":{"input_tokens":10,"output_tokens":2}}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        });

        let endpoints = SessionEndpoints {
            websocket_url: format!("ws://{ws_addr}/backend-api/codex/responses"),
            http_url: format!("http://{http_addr}/backend-api/codex/responses"),
        };
        let manager = std::sync::Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
            TransportConfig::default(),
            endpoints,
        )));

        // 先人为置位 HTTP 回退，让 Turn 1 走 HTTP 完成
        let key = SessionKey {
            account_id: "acct-fb".to_owned(),
            thread_id: "thread-fb".to_owned(),
        };
        {
            let mut guard = manager.lock().await;
            guard
                .sessions
                .entry(key.clone())
                .or_default()
                .set_http_fallback(Duration::from_secs(60));
        }

        let identity = CodexIdentity::generate("http-to-ws");
        let turn1_id = "11111111-1111-4111-8111-111111111111";
        let turn2_id = "22222222-2222-4222-8222-222222222222";
        let turn1_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q1"}]}
            ],
            "client_metadata": {
                "turn_id": turn1_id,
                "guardian_credits_requested": "true",
                "x-codex-turn-metadata": json!({"installation_id": identity.installation_id, "turn_id": turn1_id, "analytics_enabled": false}).to_string()
            }
        })
        .to_string();
        let req1 = SessionRequest {
            account_id: "acct-fb".to_owned(),
            thread_id: "thread-fb".to_owned(),
            turn_id: turn1_id.to_owned(),
            identity: identity.clone(),
            access_token: "tok".to_owned(),
            client_headers: Vec::new(),
            body: turn1_body,
            wrapped_lite_function_names: Vec::new(),
            rendered_payload: None,
        };
        let mut s1 = CodexSessionManager::stream(manager.clone(), req1)
            .await
            .unwrap();
        while let Some(ev) = s1.next().await {
            ev.unwrap();
        }
        drop(s1);
        http_task.await.unwrap();

        // 让 HTTP 回退 TTL 过期
        {
            let mut guard = manager.lock().await;
            guard.sessions.get_mut(&key).unwrap().http_fallback_until =
                Some(Instant::now() - Duration::from_secs(1));
        }

        // Turn 2：前缀与 HTTP Turn 1 完全连续，但必须新建 WS 连接，因此绝不能只发增量后缀 [q2]
        let turn2_body = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q1"}]},
                {"type": "message", "role": "assistant", "id": "msg_a1", "content": [{"type": "output_text", "text": "ans1"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q2"}]}
            ],
            "client_metadata": {
                "turn_id": turn2_id,
                "guardian_credits_requested": "true",
                "x-codex-turn-metadata": json!({"installation_id": identity.installation_id, "turn_id": turn2_id, "analytics_enabled": false}).to_string()
            }
        })
        .to_string();
        let req2 = SessionRequest {
            account_id: "acct-fb".to_owned(),
            thread_id: "thread-fb".to_owned(),
            turn_id: turn2_id.to_owned(),
            identity,
            access_token: "tok".to_owned(),
            client_headers: Vec::new(),
            body: turn2_body,
            wrapped_lite_function_names: Vec::new(),
            rendered_payload: None,
        };
        let mut s2 = CodexSessionManager::stream(manager, req2).await.unwrap();
        while let Some(ev) = s2.next().await {
            ev.unwrap();
        }
        ws_task.await.unwrap();

        let forms = captured.lock().unwrap();
        assert_eq!(forms.len(), 1);
        assert_eq!(forms[0]["previous_response_id"], "prewarm-1");
        assert_eq!(
            forms[0]["input"].as_array().unwrap().len(),
            3,
            "HTTP 回退过期新建 WS 必须发完整 3 条历史，绝不能只发增量后缀: {}",
            forms[0]
        );
    }

    #[test]
    fn only_content_level_400_counts_as_request_rejected() {
        let event = |code: Value, kind: &str, status: Option<u16>| TransportError::UpstreamEvent {
            status,
            body: json!({"type": "error", "status": 400, "error": {"type": kind, "code": code, "message": "m"}})
                .to_string(),
        };
        assert!(is_request_rejected(&event(Value::Null, "invalid_request_error", Some(400))));
        assert!(is_request_rejected(&event(Value::Null, "invalid_request_error", None)), "状态码从事件体里取");
        assert!(is_request_rejected(&TransportError::RequestWritten(Box::new(event(
            Value::Null,
            "invalid_request_error",
            Some(400)
        )))));
        assert!(!is_request_rejected(&event(json!("websocket_connection_limit_reached"), "invalid_request_error", Some(400))));
        assert!(!is_request_rejected(&event(json!("previous_response_not_found"), "invalid_request_error", Some(400))));
        assert!(!is_request_rejected(&event(Value::Null, "server_error", Some(500))));
        assert!(!is_request_rejected(&TransportError::Protocol("x".to_owned())));
    }

    #[test]
    fn upstream_payload_keeps_incremental_shape_without_user_content() {
        let body = serde_json::json!({
            "type": "response.create",
            "previous_response_id": "resp-previous",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "secret-user"}]},
                {"type": "function_call_output", "call_id": "call", "output": "secret-tool"}
            ],
            "client_metadata": {"authorization": "Bearer secret", "workspace": "/secret/path"},
            "access_token": "secret-token"
        })
        .to_string();
        let rendered = sanitize_upstream_payload(&body);
        assert!(!rendered.contains("secret"));
        assert!(!rendered.contains("input_text"));
        let value: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(value["previous_response_id"], "resp-previous");
        assert_eq!(value["input"]["count"], 2);
        assert_eq!(value["input"]["types"], serde_json::json!(["message", "function_call_output"]));
        assert_eq!(value["client_metadata"]["keys"], serde_json::json!(["authorization", "workspace"]));
    }

    #[test]
    fn reasoning_items_match_by_id_and_encrypted_content() {
        let upstream = json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC", "summary": [],
            "content": [{"type": "reasoning_text", "text": "x"}], "metadata": {}, "internal_chat_message_metadata_passthrough": {}});
        let in_memory = json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC", "summary": []});
        let from_rollout = json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC", "summary": [], "content": null});
        assert!(items_equal_ignoring_internal(&upstream, &in_memory));
        assert!(items_equal_ignoring_internal(&in_memory, &from_rollout));
        let other = json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "OTHER", "summary": []});
        assert!(!items_equal_ignoring_internal(&upstream, &other), "同 id 但密文不同 = 不是同一条");
        let no_ids = json!({"type": "reasoning", "summary": []});
        assert!(!items_equal_ignoring_internal(&upstream, &no_ids), "没有可比的标识就不算同一条");
    }

    #[test]
    fn output_message_metadata_dropped_by_client_still_counts_as_continuous() {
        let previous = json!({"model": "m", "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]});
        let output = vec![json!({
            "type": "message", "role": "assistant", "id": "msg_1", "status": "completed", "phase": "final_answer",
            "metadata": {"x": 1}, "internal_chat_message_metadata_passthrough": {"y": 2},
            "content": [{"type": "output_text", "text": "pong"}]
        })];
        let echoed = json!({"type": "message", "role": "assistant", "id": "msg_1", "status": "completed", "phase": "final_answer",
            "content": [{"type": "output_text", "text": "pong"}]});
        let next = json!({"type": "function_call_output", "call_id": "c1", "output": "2"});
        let current = json!({"model": "m", "input": [previous["input"][0].clone(), echoed, next.clone()]});
        assert_eq!(incremental_input(&previous, &output, &current).unwrap(), vec![next]);
        // 客户端改了正文 → 仍判不连续。
        let mut tampered = current.clone();
        tampered["input"][1]["content"][0]["text"] = json!("ping");
        assert!(incremental_input(&previous, &output, &tampered).is_err());
    }

    /// OpenCode 回传 assistant 文本块只留 text/type,丢掉上游的 annotations/logprobs;
    /// 只少这些内容块字段仍算连续(2026-11-19 线上:不修则多轮每轮退回全量)。
    #[test]
    fn message_content_annotations_dropped_by_client_still_counts_as_continuous() {
        let upstream = json!({
            "type": "message", "role": "assistant", "id": "msg_1", "status": "completed", "phase": "final_answer",
            "content": [{"type": "output_text", "text": "hi", "annotations": [], "logprobs": []}]
        });
        let echoed = json!({
            "type": "message", "role": "assistant", "id": "msg_1", "status": "completed", "phase": "final_answer",
            "content": [{"type": "output_text", "text": "hi"}]
        });
        assert!(items_equal_ignoring_internal(&upstream, &echoed));
        // 客户端自己带了 annotations、但值不同 → 仍判不连续。
        let tampered = json!({
            "type": "message", "role": "assistant", "id": "msg_1", "status": "completed", "phase": "final_answer",
            "content": [{"type": "output_text", "text": "hi", "annotations": [{"x": 1}]}]
        });
        assert!(!items_equal_ignoring_internal(&upstream, &tampered));
        // 正文不同仍判不连续(别把内容归一化做成放过真差异)。
        let other_text = json!({
            "type": "message", "role": "assistant", "id": "msg_1", "status": "completed", "phase": "final_answer",
            "content": [{"type": "output_text", "text": "bye"}]
        });
        assert!(!items_equal_ignoring_internal(&upstream, &other_text));
    }

    /// OpenCode(AI SDK)回传 function_call 不带 `status`;只少这一个字段仍算连续,带了不同的值仍算不连续。
    #[test]
    fn function_call_status_dropped_by_client_still_counts_as_continuous() {
        let previous = json!({"model": "m", "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]});
        let output = vec![json!({
            "type": "function_call", "id": "fc_1", "call_id": "c1", "name": "read",
            "arguments": "{}", "status": "completed"
        })];
        let echoed = json!({"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "read", "arguments": "{}"});
        let next = json!({"type": "function_call_output", "call_id": "c1", "output": "4721"});
        let current = json!({"model": "m", "input": [previous["input"][0].clone(), echoed, next.clone()]});
        assert_eq!(incremental_input(&previous, &output, &current).unwrap(), vec![next]);
        let mut other_status = current.clone();
        other_status["input"][1]["status"] = json!("incomplete");
        assert!(incremental_input(&previous, &output, &other_status).is_err(), "客户端带了不同的 status 仍要严格比");
    }

    #[test]
    fn incremental_requires_properties_and_prefix() {
        let previous = json!({"model": "m", "input": [{"type": "message", "id": "a", "internal_chat_message_metadata_passthrough": {"old": 1}}], "tools": []});
        let current = json!({"model": "m", "input": [{"type": "message", "id": "a"}, {"type": "function_call_output", "id": "b"}], "tools": []});
        let delta = incremental_input(&previous, &[], &current).unwrap();
        assert_eq!(
            delta,
            vec![json!({"type": "function_call_output", "id": "b"})]
        );
        let changed = json!({"model": "other", "input": [], "tools": []});
        assert!(incremental_input(&previous, &[], &changed).is_err());
    }

    #[tokio::test]
    async fn outbound_guard_rejects_before_ws_connect_and_skips_http_fallback() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let ws_accepts = std::sync::Arc::new(AtomicUsize::new(0));
        let http_accepts = std::sync::Arc::new(AtomicUsize::new(0));
        let ws_accepts_clone = ws_accepts.clone();
        let http_accepts_clone = http_accepts.clone();

        let ws_task = tokio::spawn(async move {
            if ws_listener.accept().await.is_ok() {
                ws_accepts_clone.fetch_add(1, Ordering::SeqCst);
            }
        });
        let http_task = tokio::spawn(async move {
            if http_listener.accept().await.is_ok() {
                http_accepts_clone.fetch_add(1, Ordering::SeqCst);
            }
        });

        let manager = std::sync::Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
            TransportConfig::default(),
            SessionEndpoints {
                websocket_url: format!("ws://{ws_addr}/backend-api/codex/responses"),
                http_url: format!("http://{http_addr}/backend-api/codex/responses"),
            },
        )));
        let identity = CodexIdentity::generate("guard-pre-connect");
        let turn_id = "11111111-1111-4111-8111-111111111111";
        // 含未授权 input 条目类型 -> 必须在 WsConnection::connect 之前被 guard 拦截并返回 LocalSchema
        let req = SessionRequest {
            account_id: "acct-guard".to_owned(),
            thread_id: "thread-guard".to_owned(),
            turn_id: turn_id.to_owned(),
            identity: identity.clone(),
            access_token: "tok".to_owned(),
            client_headers: Vec::new(),
            body: json!({
                "model": "gpt-6.3-astra",
                "stream": true,
                "store": false,
                "input": [{"type": "evil_unknown_item", "role": "user"}],
                "client_metadata": {
                    "turn_id": turn_id,
                    "guardian_credits_requested": "true",
                    "x-codex-turn-metadata": json!({"installation_id": identity.installation_id, "turn_id": turn_id, "analytics_enabled": false}).to_string()
                }
            })
            .to_string(),
            wrapped_lite_function_names: Vec::new(),
            rendered_payload: None,
        };
        let err = CodexSessionManager::stream(manager, req).await.err().unwrap();
        assert!(
            matches!(err, TransportError::LocalSchema(_)),
            "出站 guard 拦截必须返回 LocalSchema，实际: {err:?}"
        );
        tokio::task::yield_now().await;
        assert_eq!(ws_accepts.load(Ordering::SeqCst), 0, "guard 拦截前绝不得发起 WS 建连");
        assert_eq!(http_accepts.load(Ordering::SeqCst), 0, "LocalSchema 绝不得回退 HTTP");
        ws_task.abort();
        http_task.abort();
    }

    #[test]
    fn sanitize_functions_namespace_strips_only_wrapped_names_and_handles_unicode_escapes_and_args_done() {
        let wrapped = vec!["read_file".to_owned(), "bash".to_owned()];

        // 1. response.output_item.done with Unicode-escaped "functions" and "functions.read_file"
        let mut done = SseEvent::from_json(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","namespace":"\u0066unctions","name":"\u0066unctions.read_file","arguments":"{\"path\":\"a.rs\"}"}}"#,
        )
        .unwrap();
        sanitize_functions_namespace_event(&mut done, &wrapped);
        let parsed: Value = serde_json::from_str(&done.json).unwrap();
        assert!(parsed["item"].get("namespace").is_none());
        assert_eq!(parsed["item"]["name"], "read_file");

        // 2. response.completed: wrapped stripped; unrelated explicit namespace with "functions." prefix preserved;
        //    unwrapped tool name not in wrapped_lite_function_names preserved!
        let mut completed = SseEvent::from_json(
            &json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "output": [
                        {
                            "type": "function_call",
                            "id": "fc_1",
                            "call_id": "call_1",
                            "namespace": "functions",
                            "name": "bash",
                            "arguments": "{}"
                        },
                        {
                            "type": "function_call",
                            "id": "fc_2",
                            "call_id": "call_2",
                            "namespace": "mcp__github",
                            "name": "functions.bash",
                            "arguments": "{}"
                        },
                        {
                            "type": "function_call",
                            "id": "fc_3",
                            "call_id": "call_3",
                            "namespace": "functions",
                            "name": "functions.unwrapped_tool",
                            "arguments": "{}"
                        }
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();
        sanitize_functions_namespace_event(&mut completed, &wrapped);
        let parsed: Value = serde_json::from_str(&completed.json).unwrap();
        assert!(parsed["response"]["output"][0].get("namespace").is_none());
        assert_eq!(parsed["response"]["output"][0]["name"], "bash");
        assert_eq!(parsed["response"]["output"][1]["namespace"], "mcp__github");
        assert_eq!(
            parsed["response"]["output"][1]["name"], "functions.bash",
            "显式非 functions 命名空间的 functions. 前缀绝不能被剥离"
        );
        assert_eq!(parsed["response"]["output"][2]["namespace"], "functions");
        assert_eq!(
            parsed["response"]["output"][2]["name"], "functions.unwrapped_tool",
            "未在 wrapped_lite_function_names 中的工具绝不能被剥离"
        );

        // 3. response.function_call_arguments.done carrying qualified wrapped name
        let mut args_done = SseEvent::from_json(
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","name":"\u0066unctions.bash","arguments":"{\"cmd\":\"ls\"}"}"#,
        )
        .unwrap();
        sanitize_functions_namespace_event(&mut args_done, &wrapped);
        let parsed: Value = serde_json::from_str(&args_done.json).unwrap();
        assert_eq!(parsed["name"], "bash");
    }

    #[test]
    fn items_equal_ignoring_internal_never_strips_schema_property_in_additional_tools() {
        let make_additional_tools = |prop_type: &str| {
            json!({
                "type": "additional_tools",
                "id": "at_11111111-1111-4111-8111-111111111111",
                "role": "developer",
                "tools": [{
                    "type": "namespace",
                    "name": "functions",
                    "description": "",
                    "tools": [{
                        "type": "function",
                        "name": "inspect",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "internal_chat_message_metadata_passthrough": { "type": prop_type }
                            }
                        }
                    }]
                }]
            })
        };
        let prev = json!({
            "model": "gpt-6.3-astra",
            "input": [make_additional_tools("string")]
        });
        let cur_same = json!({
            "model": "gpt-6.3-astra",
            "input": [
                make_additional_tools("string"),
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });
        assert!(incremental_input(&prev, &[], &cur_same).is_ok());

        let cur_changed = json!({
            "model": "gpt-6.3-astra",
            "input": [
                make_additional_tools("object"),
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ]
        });
        assert!(
            incremental_input(&prev, &[], &cur_changed).is_err(),
            "additional_tools 内名为 internal_chat_message_metadata_passthrough 的用户 schema 属性变化必须打破前缀匹配"
        );

        // 真 Codex CLI 0.177.3（pelican.jsonl）回传 custom_tool_call / function_call / web_search_call / tool_search_call
        // 时会带顶层 internal_chat_message_metadata_passthrough，必须仍能精准命中 incremental_input。
        let call_prev = json!({
            "model": "gpt-6.3-astra",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "run"}]}]
        });
        let upstream_calls = vec![
            json!({"type": "custom_tool_call", "call_id": "c1", "name": "apply_patch", "input": "*** Begin Patch"}),
            json!({"type": "function_call", "call_id": "c2", "name": "bash", "arguments": "{}"}),
            json!({"type": "web_search_call", "id": "ws_1", "status": "completed", "action": {"type": "search", "query": "rust"}}),
            json!({"type": "tool_search_call", "call_id": "ts_1", "execution": "client", "arguments": {"query": "git"}}),
        ];
        let echoed_calls: Vec<Value> = upstream_calls
            .iter()
            .map(|item| {
                let mut cloned = item.clone();
                cloned.as_object_mut().unwrap().insert(
                    "internal_chat_message_metadata_passthrough".to_owned(),
                    json!({"turn_id": "11111111-1111-4111-8111-111111111111"}),
                );
                cloned
            })
            .collect();
        let next_output = json!({"type": "custom_tool_call_output", "call_id": "c1", "output": "ok"});
        let mut cur_input = vec![call_prev["input"][0].clone()];
        cur_input.extend(echoed_calls);
        cur_input.push(next_output.clone());
        let call_cur = json!({"model": "gpt-6.3-astra", "input": cur_input});
        assert_eq!(
            incremental_input(&call_prev, &upstream_calls, &call_cur).unwrap(),
            vec![next_output],
            "带顶层 internal_chat_message_metadata_passthrough 的 0.177.3 工具调用回传必须命中增量"
        );
    }

    #[tokio::test]
    async fn explicit_statusless_and_nested_content_policy_refusals_skip_http_fallback() {
        use futures::{SinkExt, StreamExt};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::protocol::Message;

        for refusal_event in [
            r#"{"type":"error","error":{"code":"content_policy_violation","message":"flagged"}}"#,
            r#"{"type":"response.failed","response":{"error":{"code":"content_policy_violation","message":"flagged"}}}"#,
        ] {
            let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ws_addr = ws_listener.local_addr().unwrap();
            let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let http_addr = http_listener.local_addr().unwrap();
            let http_hits = std::sync::Arc::new(AtomicUsize::new(0));
            let http_hits_clone = http_hits.clone();
            let http_task = tokio::spawn(async move {
                if http_listener.accept().await.is_ok() {
                    http_hits_clone.fetch_add(1, Ordering::SeqCst);
                }
            });
            let refusal_owned = refusal_event.to_owned();
            let ws_task = tokio::spawn(async move {
                // 接受 2 次连接（stream 路径 1 次 + buffered run 路径 1 次）
                for _ in 0..2 {
                    let (stream, _) = ws_listener.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                    let _prewarm = socket.next().await.unwrap().unwrap();
                    socket
                        .send(Message::Text(refusal_owned.clone().into()))
                        .await
                        .unwrap();
                }
            });

            let identity = CodexIdentity::generate("refusal-no-fallback");
            let turn_id = "11111111-1111-4111-8111-111111111111";
            let req = SessionRequest {
                account_id: "acct-refusal".to_owned(),
                thread_id: "thread-refusal".to_owned(),
                turn_id: turn_id.to_owned(),
                identity: identity.clone(),
                access_token: "tok".to_owned(),
                client_headers: Vec::new(),
                body: json!({
                    "model": "gpt-6.3-astra",
                    "stream": true,
                    "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                    "client_metadata": {
                        "turn_id": turn_id,
                        "guardian_credits_requested": "true",
                        "x-codex-turn-metadata": json!({"installation_id": identity.installation_id, "turn_id": turn_id, "analytics_enabled": false}).to_string()
                    }
                })
                .to_string(),
                wrapped_lite_function_names: Vec::new(),
                rendered_payload: None,
            };
            let endpoints = SessionEndpoints {
                websocket_url: format!("ws://{ws_addr}/backend-api/codex/responses"),
                http_url: format!("http://{http_addr}/backend-api/codex/responses"),
            };

            // 1. Streaming path (SessionStream)
            let mgr_stream = std::sync::Arc::new(tokio::sync::Mutex::new(CodexSessionManager::new(
                TransportConfig::default(),
                endpoints.clone(),
            )));
            let err_stream = CodexSessionManager::stream(mgr_stream, req.clone())
                .await
                .err()
                .unwrap();
            assert!(matches!(err_stream, TransportError::UpstreamEvent { .. }));
            assert_eq!(
                crate::auth::map_transport_error(err_stream).kind,
                gw_core::error::UpstreamErrorKind::ContentFiltered
            );

            // 2. Buffered path (CodexSessionManager::run)
            let mut mgr_run = CodexSessionManager::new(TransportConfig::default(), endpoints);
            let err_run = mgr_run.run(req).await.err().unwrap();
            assert!(matches!(err_run, TransportError::UpstreamEvent { .. }));
            assert_eq!(
                crate::auth::map_transport_error(err_run).kind,
                gw_core::error::UpstreamErrorKind::ContentFiltered
            );

            tokio::task::yield_now().await;
            assert_eq!(
                http_hits.load(Ordering::SeqCst),
                0,
                "显式内容安全拒答绝不能触发 HTTP 回退: {refusal_event}"
            );
            http_task.abort();
            ws_task.await.unwrap();
        }
    }
}
