// 来源：openai/codex core/src/client.rs（ModelClientSession、prewarm、增量判定、needs_new、回退），tag rust-v0.170.0。
// 已修改：输入改为客户端完整 Responses JSON，缓存键显式包含账号和 thread，会话配置不依赖全局状态。

use std::collections::HashMap;

use futures::StreamExt;
use serde_json::Value;

use crate::identity::CodexIdentity;
use crate::rewrite::{encode_http_body, rewrite, TargetTransport};
use crate::transport::stream::{
    rate_limits_from_event, rate_limits_from_headers, usage_from_completed, RateLimitSnapshot,
    SseDecoder, SseEvent, Usage,
};

use super::http;
use super::stream::structured_error_status;
use super::ws::WsConnection;
use super::{TransportConfig, TransportError};

mod frame;
mod streaming;
use frame::{build_prewarm, build_ws_request, render_http_body};
pub use streaming::SessionStream;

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
    force_http: bool,
    failures: usize,
    turn_state: Option<String>,
    response_headers: Vec<(String, String)>,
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
}

impl CodexSessionManager {
    pub fn new(config: TransportConfig, endpoints: SessionEndpoints) -> Self {
        Self {
            config,
            endpoints,
            sessions: HashMap::new(),
            rendered_payload: std::sync::Arc::new(std::sync::Mutex::new(None)),
            last_activity: std::time::Instant::now(),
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
        let state = self.sessions.entry(key).or_default();
        if state.force_http {
            return run_http(&config, &endpoints, state, &request).await;
        }

        let had_connection = state
            .connection
            .as_ref()
            .is_some_and(|connection| !connection.is_closed());
        let logical_body: Value = serde_json::from_str(&request.body)?;
        let result =
            run_websocket(&config, &endpoints, state, &request, logical_body.clone()).await;
        match result {
            Ok(outcome) => {
                state.failures = 0;
                Ok(outcome)
            }
            Err(error) => {
                let rejected = is_request_rejected(&error);
                if !rejected {
                    state.failures += 1;
                }
                if let Some(connection) = state.connection.as_mut() {
                    connection.close().await;
                }
                state.connection = None;
                state.last_request = None;
                state.last_response = None;
                if rejected {
                    Err(error)
                } else if !had_connection || state.failures > config.websocket_retries {
                    state.force_http = true;
                    run_http(&config, &endpoints, state, &request).await
                } else {
                    Err(error)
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
            .is_some_and(|state| state.force_http)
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
) -> Result<SessionOutcome, TransportError> {
    let needs_connection = state
        .connection
        .as_ref()
        .is_none_or(|connection| connection.is_closed());
    let mut rate_limits = Vec::new();
    if needs_connection {
        let prewarm = build_prewarm(&request.body, &logical_body)?;
        let headers = with_turn_state(request, state);
        let handshake = rewrite(
            &prewarm,
            &headers,
            TargetTransport::WsHandshake,
            &request.identity,
            &request.account_id,
            &request.access_token,
        )?;
        let mut connection =
            WsConnection::connect(&endpoints.websocket_url, handshake.headers, config).await?;
        state.turn_state = connection
            .turn_state
            .clone()
            .or_else(|| state.turn_state.clone());
        rate_limits.extend(rate_limits_from_headers(&connection.response_headers));
        let frame = rewrite(
            &prewarm,
            &headers,
            TargetTransport::WsFrame,
            &request.identity,
            &request.account_id,
            &request.access_token,
        )?;
        connection
            .send_text(frame.body, config.idle_timeout)
            .await?;
        let prewarm_response = read_ws_response(&mut connection, config).await?;
        state.turn_state = prewarm_response
            .turn_state
            .or_else(|| state.turn_state.clone());
        rate_limits.extend(prewarm_response.rate_limits);
        state.last_response = Some(LastResponse {
            response_id: prewarm_response.response_id,
            output_items: prewarm_response.output_items,
        });
        state.response_headers = connection.response_headers.clone();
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
    let frame = rewrite(
        &frame_value,
        &headers,
        TargetTransport::WsFrame,
        &request.identity,
        &request.account_id,
        &request.access_token,
    )?;
    let connection = state
        .connection
        .as_mut()
        .ok_or_else(|| TransportError::Protocol("WebSocket 连接不可用".to_owned()))?;
    connection
        .send_text(frame.body, config.idle_timeout)
        .await?;
    let response = match read_ws_response(connection, config).await {
        Err(TransportError::PreviousResponseNotFound) => {
            let full_request = build_ws_request(
                &request.body,
                &logical_body,
                None,
                None,
                false,
                state.turn_state.as_deref(),
            )?;
            let full_request = rewrite(
                &full_request,
                &headers,
                TargetTransport::WsFrame,
                &request.identity,
                &request.account_id,
                &request.access_token,
            )?;
            connection
                .send_text(full_request.body, config.idle_timeout)
                .await?;
            read_ws_response(connection, config).await?
        }
        result => result?,
    };
    state.turn_state = response.turn_state.or_else(|| state.turn_state.clone());
    rate_limits.extend(response.rate_limits);
    state.last_request = Some(logical_body);
    state.last_response = Some(LastResponse {
        response_id: response.response_id,
        output_items: response.output_items,
    });
    Ok(SessionOutcome {
        transport: SessionTransport::WebSocket,
        events: response.events,
        usage: response.usage,
        rate_limits,
        turn_state: state.turn_state.clone(),
        response_headers: state.response_headers.clone(),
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

async fn read_ws_response(
    connection: &mut WsConnection,
    config: &TransportConfig,
) -> Result<ReadResponse, TransportError> {
    let mut events = Vec::new();
    let mut rate_limits = Vec::new();
    loop {
        let Some(text) = connection.next_text(config.idle_timeout).await? else {
            return Err(TransportError::Protocol(
                "WebSocket 在 response.completed 前关闭".to_owned(),
            ));
        };
        if text.is_empty() {
            continue;
        }
        let event = SseEvent::from_json(&text)?;
        if event.event_type == "codex.rate_limits" {
            if let Some(limits) = rate_limits_from_event(&text) {
                rate_limits.push(limits);
            }
        }
        if event.event_type == "response.completed" {
            let usage = usage_from_completed(&text)?;
            let value: Value = serde_json::from_str(&text)?;
            let response_id = value["response"]["id"]
                .as_str()
                .ok_or_else(|| TransportError::Protocol("完成事件缺少 response.id".to_owned()))?
                .to_owned();
            let output_items = value["response"]["output"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            events.push(event);
            return Ok(ReadResponse {
                events,
                usage,
                rate_limits,
                turn_state: connection.turn_state.clone(),
                response_id,
                output_items,
            });
        }
        if event.event_type == "response.failed" || event.event_type == "error" {
            let value: Value = serde_json::from_str(&text)?;
            let code = value
                .pointer("/error/code")
                .or_else(|| value.pointer("/response/error/code"))
                .and_then(Value::as_str);
            if code == Some("previous_response_not_found") {
                return Err(TransportError::PreviousResponseNotFound);
            }
            return Err(TransportError::UpstreamEvent {
                status: structured_error_status(&text),
                body: text,
            });
        }
        events.push(event);
    }
}

async fn run_http(
    config: &TransportConfig,
    endpoints: &SessionEndpoints,
    state: &mut SessionState,
    request: &SessionRequest,
) -> Result<SessionOutcome, TransportError> {
    let mut headers = with_turn_state(request, state);
    let logical_body: Value = serde_json::from_str(&request.body)?;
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
    let http_body = render_http_body(&request.body)?;
    let rewritten = rewrite(
        &http_body,
        &headers,
        TargetTransport::Http,
        &request.identity,
        &request.account_id,
        &request.access_token,
    )?;
    let compressed = encode_http_body(rewritten.body.as_bytes());
    let response = http::post(&endpoints.http_url, rewritten.headers, compressed, config).await?;
    let status = response.status;
    let turn_state = response.turn_state().map(ToOwned::to_owned);
    let response_headers = response.headers.clone();
    let mut rate_limits = rate_limits_from_headers(&response.headers);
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
        release_http_pin_on_request_error(state, status);
        return Err(TransportError::UpstreamStatus {
            status,
            message: String::from_utf8_lossy(&bytes).into_owned(),
        });
    }
    let mut decoder = SseDecoder::default();
    let mut events = Vec::new();
    let mut usage = None;
    while let Some(chunk) = futures::StreamExt::next(&mut body).await {
        for event in decoder.push(&chunk?)? {
            collect_http_event(event, &mut events, &mut usage, &mut rate_limits)?;
        }
    }
    for event in decoder.finish()? {
        collect_http_event(event, &mut events, &mut usage, &mut rate_limits)?;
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
    event: SseEvent,
    events: &mut Vec<SseEvent>,
    usage: &mut Option<Usage>,
    rate_limits: &mut Vec<RateLimitSnapshot>,
) -> Result<(), TransportError> {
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

fn with_turn_state(request: &SessionRequest, state: &SessionState) -> Vec<(String, String)> {
    let mut headers = request.client_headers.clone();
    if let Some(turn_state) = &state.turn_state {
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("x-codex-turn-state"))
        {
            headers.push(("x-codex-turn-state".to_owned(), turn_state.clone()));
        }
    }
    headers
}

fn request_is_lite(body: &Value) -> bool {
    body["input"]
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item["type"] == "additional_tools"))
}

/// HTTP 回退本身回了请求级 4xx:问题不在 WebSocket,不该再把线程钉在 HTTP 上。
///
/// 2026-11-21 线上:WS 握手偶发 503/504 → 线程被钉到 HTTP → HTTP 回 400,之后该线程每一轮都 400,
/// 直到 worker 重启。解钉后下一轮重新走 WS(真 Codex 也是 WS 优先)。
fn release_http_pin_on_request_error(state: &mut SessionState, status: u16) {
    if state.force_http && matches!(status, 400 | 404 | 413 | 422) {
        tracing::warn!(status, "codex HTTP 回退回了请求级错误,线程解除 HTTP 固定,下一轮重新走 WebSocket");
        state.force_http = false;
        state.failures = 0;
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

/// 「历史不连续」的结构化原因(只含字段名、条目序号和类型,**不含任何内容**),写进日志排查用。
pub(crate) fn explain_discontinuity(previous_request: &Value, output_items: &[Value], current_request: &Value) -> String {
    const KEYS: &[&str] = &[
        "model", "tools", "tool_choice", "parallel_tool_calls", "reasoning", "store", "stream",
        "include", "service_tier", "prompt_cache_key", "prompt_cache_options", "text",
    ];
    let changed: Vec<&str> = KEYS.iter().copied().filter(|k| previous_request[*k] != current_request[*k]).collect();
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
    const KEYS: &[&str] = &[
        "model",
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
    ];
    KEYS.iter().all(|key| previous[*key] == current[*key])
}

fn items_equal_ignoring_internal(previous: &Value, current: &Value) -> bool {
    if previous == current {
        return true;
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
    let mut previous = previous.clone();
    let mut current = current.clone();
    remove_internal_metadata(&mut previous);
    remove_internal_metadata(&mut current);
    // 上游输出的 message 条目带 `metadata`,Codex CLI 的 ResponseItem 没有这个字段,回传时必然丢掉
    // (2026-11-19 真号联调:工具结果回传、resume 全部因此判成「历史不连续」退回全量)。
    // 只在客户端那份没有时忽略;客户端自己带了就照常严格比对。
    for key in CLIENT_DROPPED_ITEM_KEYS {
        if current.get(*key).is_none() {
            if let Some(object) = previous.as_object_mut() {
                object.remove(*key);
            }
        }
    }
    // message 条目的文本块里,上游 `output_text` 带 `annotations` / `logprobs`,而客户端
    // (OpenCode 等)回传时只留 `text`/`type`(2026-11-19 线上实测:多轮每轮都因此判历史不连续、
    // 退回全量,大体积全量重发又偶发撞断上游 WS → 502)。客户端那份的对应块没带这些字段时就忽略,
    // 带了照常严格比对。
    normalize_dropped_content_keys(&mut previous, &current);
    // 顶层字段「值为 null」与「没有这个字段」等价(两边序列化习惯不同)。
    for item in [&mut previous, &mut current] {
        if let Some(object) = item.as_object_mut() {
            object.retain(|_, value| !value.is_null());
        }
    }
    previous == current
}

/// 上游输出条目里、客户端回传时会丢掉的顶层字段。
/// - `metadata`:Codex CLI 的 ResponseItem 没有这个字段。
/// - `status`:OpenCode(Vercel AI SDK)回传 function_call 时不带 `status`(2026-11-19 实测,
///   工具轮因此每轮退回全量);它是上游给的完成状态,不影响条目内容。
const CLIENT_DROPPED_ITEM_KEYS: &[&str] = &["metadata", "status"];

/// 文本/内容块里、客户端回传时会丢掉的字段(上游 `output_text` 独有的元信息)。
const CLIENT_DROPPED_CONTENT_KEYS: &[&str] = &["annotations", "logprobs"];

/// 若 `current` 的 `content[]` 里没有任何一块带某个 [`CLIENT_DROPPED_CONTENT_KEYS`] 字段,
/// 就把 `previous` 的每个内容块里的该字段删掉——与顶层 [`CLIENT_DROPPED_ITEM_KEYS`] 同一套
/// 「客户端丢字段就忽略」逻辑,只下沉到内容块。客户端自己带了就不动,保持严格比对。
fn normalize_dropped_content_keys(previous: &mut Value, current: &Value) {
    let Some(prev_content) = previous.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    let cur_content = current.get("content").and_then(Value::as_array);
    for key in CLIENT_DROPPED_CONTENT_KEYS {
        let current_has = cur_content.is_some_and(|parts| {
            parts
                .iter()
                .any(|part| part.get(*key).is_some_and(|v| !v.is_null()))
        });
        if current_has {
            continue;
        }
        for part in prev_content.iter_mut() {
            if let Some(object) = part.as_object_mut() {
                object.remove(*key);
            }
        }
    }
}

fn remove_internal_metadata(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.remove("internal_chat_message_metadata_passthrough");
            for child in object.values_mut() {
                remove_internal_metadata(child);
            }
        }
        Value::Array(items) => {
            for child in items {
                remove_internal_metadata(child);
            }
        }
        _ => {}
    }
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
        let mut state = SessionState { force_http: true, failures: 3, ..SessionState::default() };
        release_http_pin_on_request_error(&mut state, 503);
        assert!(state.force_http, "5xx 仍是传输问题,保持 HTTP");
        release_http_pin_on_request_error(&mut state, 429);
        assert!(state.force_http, "限流不解钉");
        release_http_pin_on_request_error(&mut state, 400);
        assert!(!state.force_http, "请求级 400 解钉,下一轮回到 WS");
        assert_eq!(state.failures, 0);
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
}
