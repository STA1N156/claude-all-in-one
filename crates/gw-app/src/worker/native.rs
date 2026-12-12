//! 原生 OpenAI Responses 链路：不经过 Anthropic 中间格式。

use super::*;

pub(super) async fn native_entry(
    st: Arc<WorkerState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let started_at = std::time::Instant::now();
    let body = match decode_native_body(&headers, &body, st.max_body_bytes) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let req = match NativeRequest::from_responses_body(body.clone(), native_headers(&headers)) {
        Ok(req) => req,
        Err(error) => {
            return error_response(
                Wire::OpenAiResponses,
                StatusCode::BAD_REQUEST,
                &format!("无效 JSON: {error}"),
            )
        }
    };
    let client_key = headers
        .get(crate::CLIENT_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    // 终端用户(下游 `x-gw-end-user`):这条链路只落库(请求日志 / 用量),不做批量检测。
    // 不进上游:`native_headers` 丢掉所有 `x-gw-*`。
    let end_user = crate::end_user_from_headers(&headers);
    let group = match parse_group_header(&headers) {
        Ok(group) => group,
        Err(message) => {
            return error_response(
                Wire::OpenAiResponses,
                StatusCode::INTERNAL_SERVER_ERROR,
                &message,
            )
        }
    };
    if let Some(response) = pool_breaker_gate(Wire::OpenAiResponses) {
        return response;
    }
    let view = group
        .as_deref()
        .map(|name| st.group_views.read().get(name).cloned().unwrap_or_default());
    let session = native_session_key(&headers, &body);
    let affinity_key = group_scoped_affinity_key(group.as_deref(), None, session);
    let total = st.scheduler.total().max(1);
    let general_cap = st.scheduler.max_switch_attempts().min(total).max(1);
    let retry_started = std::time::Instant::now();
    const RETRY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);
    let pick_hints = scheduler::PickHints {
        pin_key: None,
        input_tokens_est: 0,
        ci_wait_deadline: Some(retry_started + st.scheduler.cost_index_max_wait()),
    };
    let mut attempts = 0;
    let unroutable_seen = std::sync::atomic::AtomicBool::new(false);

    loop {
        attempts += 1;
        let lease = match st
            .scheduler
            .acquire_with_hints(
                affinity_key.as_deref(),
                &pick_hints,
                |account| {
                    if !st.provider.account_supports_model(account, &req.model)
                        || st
                            .scheduler
                            .is_model_unavailable(&account.account_id, &req.model)
                    {
                        return false;
                    }
                    if !st.provider.account_routable(account) {
                        unroutable_seen.store(true, std::sync::atomic::Ordering::Relaxed);
                        return false;
                    }
                    true
                },
                view.as_ref(),
                false,
                Some(retry_started + RETRY_DEADLINE),
            )
            .await
        {
            Ok(lease) => lease,
            Err(error) => {
                let error = remap_unroutable(
                    error,
                    unroutable_seen.load(std::sync::atomic::Ordering::Relaxed),
                );
                let code = acquire_error_status(&error);
                return error_response(Wire::OpenAiResponses, code, error.client_message());
            }
        };
        let account_id = lease.account_id().to_owned();
        let account = match st.ensure_credentialed(lease.account.clone()).await {
            Ok(account) => account,
            Err(error) => {
                // 本地等待超时(刷新还在后台跑)等连带失败不是账号故障,不计入账号健康。
                if !error.collateral_failure {
                    st.scheduler.report_upstream_failure(&account_id, &error, lease.suspend_gen);
                }
                drop(lease);
                if !error.kind.worth_switching_account()
                    || retry_started.elapsed() >= RETRY_DEADLINE
                    || attempts >= switch_cap(error.kind, total, general_cap)
                {
                    return upstream_error_response_wire(Wire::OpenAiResponses, &error);
                }
                continue;
            }
        };
        let ctx = CallCtx {
            account,
            session_id: affinity_key.clone().unwrap_or_default(),
            cache_key: affinity_key.clone().unwrap_or_default(),
        };
        match st.provider.chat_native(req.clone(), &ctx).await {
            Ok(stream) => {
                return finish_native_response(
                    st,
                    lease,
                    stream,
                    req,
                    client_key,
                    end_user,
                    ctx.account,
                    started_at,
                    affinity_key,
                )
                .await;
            }
            Err(error) => {
                let kind = error.kind;
                tracing::warn!(account = %account_id, kind = ?kind, "原生 Responses 失败: {error}");
                if should_report_inference_failure(st.provider.as_ref(), &ctx.account, &error) {
                    st.scheduler.report_upstream_failure(&account_id, &error, lease.suspend_gen);
                }
                release_affinity_on_overload(&st, affinity_key.as_deref(), &account_id, &error);
                if kind == UpstreamErrorKind::ModelNotAvailable {
                    st.scheduler.note_model_unavailable(&account_id, &req.model, &error);
                }
                drop(lease);
                if error.delivery.may_have_executed()
                    || !kind.worth_switching_account()
                    || retry_started.elapsed() >= RETRY_DEADLINE
                    || attempts >= switch_cap(kind, total, general_cap)
                {
                    spawn_native_request_log_blocking(
                        &st,
                        req.clone(),
                        Some(ctx.account.clone()),
                        client_key.clone(),
                        end_user.clone(),
                        req.stream,
                        false,
                        Some(upstream_status(kind).as_u16() as i64),
                        Some(format!("{kind:?}")),
                        Some(started_at.elapsed().as_millis() as i64),
                        None,
                        None,
                        None,
                    );
                    return upstream_error_response_wire(Wire::OpenAiResponses, &error);
                }
            }
        }
    }
}

fn native_session_key(headers: &HeaderMap, body: &str) -> Option<String> {
    if let Some(value) = headers
        .get("session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(value.to_owned());
    }
    let value = serde_json::from_str::<serde_json::Value>(body).ok()?;
    value
        .get("prompt_cache_key")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| gw_core::openai::session_hint(&value))
}

fn native_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut dropped = Vec::new();
    let mut forwarded = Vec::new();
    for (name, value) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(lower.as_str(), "x-api-key" | "authorization" | "cookie")
            || lower.starts_with("x-gw-")
        {
            dropped.push(lower);
            continue;
        }
        if let Ok(value) = value.to_str() {
            forwarded.push((lower, value.to_owned()));
        }
    }
    if !dropped.is_empty() {
        tracing::debug!(dropped_headers = ?dropped, "原生 Responses 请求头已过滤");
    }
    forwarded
}

#[cfg(feature = "codex")]
#[allow(clippy::result_large_err)]
fn decode_native_body(
    headers: &HeaderMap,
    body: &[u8],
    max_body: usize,
) -> Result<String, axum::response::Response> {
    use std::io::Read;

    let encoding = headers
        .get(axum::http::header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let decoded = if encoding.is_empty() || encoding == "identity" {
        body.to_vec()
    } else {
        let mut output = Vec::new();
        let result = match encoding.as_str() {
            "zstd" => zstd::stream::read::Decoder::new(body)
                .and_then(|decoder| decoder.take(max_body as u64 + 1).read_to_end(&mut output)),
            "gzip" => flate2::read::GzDecoder::new(body)
                .take(max_body as u64 + 1)
                .read_to_end(&mut output),
            _ => {
                return Err(error_response(
                    Wire::OpenAiResponses,
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "不支持的 Content-Encoding",
                ))
            }
        };
        if let Err(error) = result {
            return Err(error_response(
                Wire::OpenAiResponses,
                StatusCode::BAD_REQUEST,
                &format!("请求体解压失败: {error}"),
            ));
        }
        output
    };
    if decoded.len() > max_body {
        return Err(error_response(
            Wire::OpenAiResponses,
            StatusCode::PAYLOAD_TOO_LARGE,
            &crate::payload_too_large_message(max_body, Some(decoded.len() as u64)),
        ));
    }
    String::from_utf8(decoded).map_err(|error| {
        error_response(
            Wire::OpenAiResponses,
            StatusCode::BAD_REQUEST,
            &format!("请求体不是 UTF-8 JSON: {error}"),
        )
    })
}

#[cfg(not(feature = "codex"))]
#[allow(clippy::result_large_err)]
fn decode_native_body(
    _headers: &HeaderMap,
    body: &[u8],
    max_body: usize,
) -> Result<String, axum::response::Response> {
    if body.len() > max_body {
        return Err(error_response(
            Wire::OpenAiResponses,
            StatusCode::PAYLOAD_TOO_LARGE,
            &crate::payload_too_large_message(max_body, Some(body.len() as u64)),
        ));
    }
    String::from_utf8(body.to_vec()).map_err(|error| {
        error_response(
            Wire::OpenAiResponses,
            StatusCode::BAD_REQUEST,
            &format!("请求体不是 UTF-8 JSON: {error}"),
        )
    })
}

#[allow(clippy::too_many_arguments)]
async fn finish_native_response(
    st: Arc<WorkerState>,
    lease: scheduler::AccountLease,
    mut stream: NativeStream,
    req: NativeRequest,
    client_key: String,
    end_user: String,
    account: Arc<Account>,
    started_at: std::time::Instant,
    affinity_key: Option<String>,
) -> axum::response::Response {
    let affinity = affinity_key.as_deref();
    let response_headers = match stream.next().await {
        Some(Ok(NativeItem::ResponseHeaders(headers))) => headers,
        Some(Err(error)) => {
            return native_terminal_error(
                &st, lease, &req, client_key, end_user, account, started_at, affinity, error,
            )
            .await
        }
        _ => {
            return native_terminal_error(
                &st,
                lease,
                &req,
                client_key,
                end_user,
                account,
                started_at,
                affinity,
                UpstreamError::new(
                    UpstreamErrorKind::ServerError,
                    "原生流首项不是 ResponseHeaders",
                ),
            )
            .await
        }
    };
    if !req.stream {
        let mut completed = None;
        let mut completed_log = None;
        let mut usage = None;
        let mut hard_error = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(NativeItem::Frame(frame)) => {
                    if let Some((response, raw)) = parse_completed_frame(&frame) {
                        completed = Some(response);
                        completed_log = Some(raw);
                    }
                }
                Ok(NativeItem::Usage(value)) => usage = Some(value),
                Ok(NativeItem::ResponseHeaders(_)) => {}
                Err(error) => {
                    hard_error = Some(error);
                    break;
                }
            }
        }
        if let Some(error) = hard_error {
            return native_terminal_error(
                &st, lease, &req, client_key, end_user, account, started_at, affinity, error,
            )
            .await;
        }
        let Some(response) = completed else {
            return native_terminal_error(
                &st,
                lease,
                &req,
                client_key,
                end_user,
                account,
                started_at,
                affinity,
                UpstreamError::new(
                    UpstreamErrorKind::EmptyResponse,
                    "原生非流式响应缺少 response.completed",
                ),
            )
            .await;
        };
        st.scheduler
            .report_success_observed(&account.account_id, lease.suspend_gen, true);
        finalize_usage(
            st.usage_sink.as_ref(),
            &account.account_id,
            &req.model,
            &client_key,
            &end_user,
            usage.as_ref(),
            true,
        )
        .await;
        spawn_native_request_log_blocking(
            &st,
            req.clone(),
            Some(account),
            client_key,
            end_user,
            false,
            true,
            Some(200),
            None,
            Some(started_at.elapsed().as_millis() as i64),
            None,
            usage,
            completed_log,
        );
        drop(lease);
        return (StatusCode::OK, Json(response)).into_response();
    }

    struct NativeStreamCtx {
        st: Arc<WorkerState>,
        lease: Option<scheduler::AccountLease>,
        inner: NativeStream,
        account: Arc<Account>,
        req: NativeRequest,
        client_key: String,
        end_user: String,
        started_at: std::time::Instant,
        first_byte_at: Option<std::time::Instant>,
        usage: Option<ChatUsage>,
        completed_log: Option<String>,
        saw_completed: bool,
        saw_error: bool,
        reported: bool,
        affinity_key: Option<String>,
    }

    impl Drop for NativeStreamCtx {
        fn drop(&mut self) {
            let complete = self.saw_completed && !self.saw_error;
            if !self.reported {
                if self.saw_error {
                    self.st.scheduler.report_failure_with_gen(
                        &self.account.account_id,
                        UpstreamErrorKind::ServerError,
                        self.lease.as_ref().map_or(0, |lease| lease.suspend_gen),
                    );
                } else {
                    self.st.scheduler.report_success_observed(
                        &self.account.account_id,
                        self.lease.as_ref().map_or(0, |lease| lease.suspend_gen),
                        complete,
                    );
                }
            }
            if let (Some(sink), Some(usage)) = (self.st.usage_sink.clone(), self.usage.clone()) {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let guard = self.st.pending_writes.enter();
                    let account_id = self.account.account_id.clone();
                    let model = self.req.model.clone();
                    let client_key = self.client_key.clone();
                    let end_user = self.end_user.clone();
                    let success = !self.saw_error;
                    handle.spawn(async move {
                        let _guard = guard;
                        finalize_usage(
                            Some(&sink),
                            &account_id,
                            &model,
                            &client_key,
                            &end_user,
                            Some(&usage),
                            success,
                        )
                        .await;
                    });
                }
            }
            spawn_native_request_log_blocking(
                &self.st,
                self.req.clone(),
                Some(self.account.clone()),
                self.client_key.clone(),
                self.end_user.clone(),
                true,
                complete,
                Some(200),
                (!complete).then(|| {
                    if self.saw_error {
                        "stream_error".to_owned()
                    } else {
                        "incomplete_stream".to_owned()
                    }
                }),
                Some(self.started_at.elapsed().as_millis() as i64),
                self.first_byte_at
                    .map(|at| at.duration_since(self.started_at).as_millis() as i64),
                self.usage.take(),
                self.completed_log.take(),
            );
            self.lease.take();
        }
    }

    // ── 开场白扣留 ──
    // 上游先发 created / in_progress 等开场帧,过载错误往往几秒~二十几秒后才到(2026-11-24
    // 实测 95% 在 20s 内)。开场帧一下发就只能回 200 + 流内 error,客户端拿到空回复且不会重试。
    // 所以先扣住开场帧,等到第一条实质内容(见 `native_frame_commits`)才回 200 并补发;
    // 扣留期内上游报错 → 按首包前失败回真实状态码(过载=529),客户端/中转会重试,
    // 同时放弃会话亲和让重试换号。扣留有上限,到点照常开流,之后的错误仍走流内 error。
    let mut buffered: Vec<bytes::Bytes> = Vec::new();
    let mut first_byte_at = None;
    let mut usage = None;
    let mut completed_log = None;
    let mut saw_completed = false;
    let hold_until = tokio::time::Instant::now() + NATIVE_PREAMBLE_HOLD;
    loop {
        let Ok(next) = tokio::time::timeout_at(hold_until, stream.next()).await else {
            break; // 扣留到点:照常开流
        };
        match next {
            Some(Ok(NativeItem::Frame(frame))) => {
                first_byte_at.get_or_insert_with(std::time::Instant::now);
                if let Some((_, raw)) = parse_completed_frame(&frame) {
                    saw_completed = true;
                    completed_log = Some(raw);
                }
                let commit = native_frame_commits(&frame);
                buffered.push(frame);
                if commit {
                    break;
                }
            }
            Some(Ok(NativeItem::Usage(value))) => usage = Some(value),
            Some(Ok(NativeItem::ResponseHeaders(_))) => {}
            Some(Err(error)) => {
                tracing::warn!(
                    account = %account.account_id,
                    kind = ?error.kind,
                    held_frames = buffered.len(),
                    "原生流开场阶段即上游错误,按首包前失败回显: {error}"
                );
                return native_terminal_error(
                    &st, lease, &req, client_key, end_user, account, started_at, affinity, error,
                )
                .await;
            }
            None => break,
        }
    }

    let init = NativeStreamCtx {
        st,
        lease: Some(lease),
        inner: stream,
        account,
        req,
        client_key,
        end_user,
        started_at,
        first_byte_at,
        usage,
        completed_log,
        saw_completed,
        saw_error: false,
        reported: false,
        affinity_key,
    };
    let frames = futures::stream::unfold(init, |mut ctx| async move {
        loop {
            match ctx.inner.next().await {
                Some(Ok(NativeItem::Frame(frame))) => {
                    if ctx.first_byte_at.is_none() {
                        ctx.first_byte_at = Some(std::time::Instant::now());
                    }
                    if let Some((_, raw)) = parse_completed_frame(&frame) {
                        ctx.saw_completed = true;
                        ctx.completed_log = Some(raw);
                    }
                    return Some((Ok::<_, std::convert::Infallible>(frame), ctx));
                }
                Some(Ok(NativeItem::Usage(usage))) => {
                    ctx.usage = Some(usage);
                }
                Some(Ok(NativeItem::ResponseHeaders(_))) => {}
                Some(Err(error)) => {
                    tracing::warn!(account = %ctx.account.account_id, kind = ?error.kind, "原生流中错误: {error}");
                    ctx.saw_error = true;
                    ctx.reported = true;
                    ctx.st.scheduler.report_upstream_failure(
                        &ctx.account.account_id,
                        &error,
                        ctx.lease.as_ref().map_or(0, |lease| lease.suspend_gen),
                    );
                    // 已开流后才冒出「模型不可用」:登记,后续请求不再撞这个号(其它报错是空操作)。
                    ctx.st.scheduler.note_model_unavailable(&ctx.account.account_id, &ctx.req.model, &error);
                    release_affinity_on_overload(
                        &ctx.st,
                        ctx.affinity_key.as_deref(),
                        &ctx.account.account_id,
                        &error,
                    );
                    let payload = gw_core::openai::openai_error_body(
                        upstream_status(error.kind).as_u16(),
                        &error.client_message(),
                        None,
                        None,
                    );
                    let frame = bytes::Bytes::from(format!("event: error\ndata: {payload}\n\n"));
                    return Some((Ok(frame), ctx));
                }
                None => return None,
            }
        }
    });
    let held = futures::stream::iter(
        buffered
            .into_iter()
            .map(Ok::<_, std::convert::Infallible>),
    );
    let mut response =
        axum::response::Response::new(axum::body::Body::from_stream(held.chain(frames)));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/event-stream"),
    );
    for (name, value) in response_headers {
        let lower = name.to_ascii_lowercase();
        let allowed = lower.starts_with("x-codex-")
            || lower == "x-request-id"
            || lower.starts_with("openai-");
        if !allowed {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            axum::http::HeaderName::from_bytes(lower.as_bytes()),
            axum::http::HeaderValue::from_str(&value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

#[allow(clippy::too_many_arguments)]
async fn native_terminal_error(
    st: &Arc<WorkerState>,
    lease: scheduler::AccountLease,
    req: &NativeRequest,
    client_key: String,
    end_user: String,
    account: Arc<Account>,
    started_at: std::time::Instant,
    affinity_key: Option<&str>,
    error: UpstreamError,
) -> axum::response::Response {
    if should_report_inference_failure(st.provider.as_ref(), &account, &error) {
        st.scheduler.report_upstream_failure(&account.account_id, &error, lease.suspend_gen);
    }
    // 终态报错是「模型不可用」时登记(其它报错是空操作),后续请求不再撞这个号。
    st.scheduler.note_model_unavailable(&account.account_id, &req.model, &error);
    release_affinity_on_overload(st, affinity_key, &account.account_id, &error);
    spawn_native_request_log_blocking(
        st,
        req.clone(),
        Some(account),
        client_key,
        end_user,
        req.stream,
        false,
        Some(upstream_status(error.kind).as_u16() as i64),
        Some(format!("{:?}", error.kind)),
        Some(started_at.elapsed().as_millis() as i64),
        None,
        None,
        None,
    );
    drop(lease);
    upstream_error_response_wire(Wire::OpenAiResponses, &error)
}

/// 开场白扣留上限。2026-11-24 线上 codex 过载报错 95% 在开流后 20s 内到达(最长 34s);
/// 扣留期间客户端收不到任何字节,太长会撞客户端/中转的首包超时,30s 是两者的折中。
const NATIVE_PREAMBLE_HOLD: std::time::Duration = std::time::Duration::from_secs(30);

/// 这一帧是否是「实质内容」:任何增量(`*.delta`)、完结(`*.done`)或终态事件。
/// created / in_progress / 各类 `*.added` / `codex.rate_limits` / 注释行只是开场白,可以扣住。
/// 认不出的帧(非 UTF-8、data 不是 JSON)按实质内容处理,宁可早开流也不吞帧。
fn native_frame_commits(frame: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(frame) else {
        return true;
    };
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(data.trim_start()) else {
            return true;
        };
        let kind = value.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
        if kind.ends_with(".delta")
            || kind.ends_with(".done")
            || matches!(
                kind,
                "response.completed" | "response.incomplete" | "response.failed" | "error"
            )
        {
            return true;
        }
    }
    false
}

/// 上游过载时放弃「会话 → 这个号」的亲和(用户 2026-11-24 定:codex 一旦过载就放弃亲和,
/// 让客户端重试时换号)。只解绑过载的这个号,不碰账号健康。
fn release_affinity_on_overload(
    st: &WorkerState,
    affinity_key: Option<&str>,
    account_id: &str,
    error: &UpstreamError,
) {
    if error.kind != UpstreamErrorKind::Overloaded {
        return;
    }
    // 过载避让(codex 专属,其它 worker 未开时是空操作):记下这个号刚报过过载,
    // 下一个新会话(含本会话的重试)优先挑窗口内没报过过载的号。
    st.scheduler.report_overload(account_id);
    if let Some(key) = affinity_key {
        if st.scheduler.release_affinity(key, account_id) {
            tracing::info!(account = %account_id, "上游过载,已放弃该会话对此号的亲和,客户端重试将换号");
        }
    }
}

fn parse_completed_frame(frame: &[u8]) -> Option<(serde_json::Value, String)> {
    let text = std::str::from_utf8(frame).ok()?;
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim_start();
        let value = serde_json::from_str::<serde_json::Value>(data).ok()?;
        if matches!(
            value.get("type").and_then(serde_json::Value::as_str),
            Some("response.completed" | "response.incomplete")
        ) {
            return Some((value.get("response")?.clone(), data.to_owned()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_header_filter_drops_secrets_and_internal_headers() {
        let headers = hdr_for_native(&[
            ("authorization", "secret"),
            ("x-api-key", "secret"),
            ("cookie", "secret"),
            ("x-gw-group", "secret"),
            ("session-id", "session"),
            ("x-codex-test", "ok"),
        ]);
        let filtered = native_headers(&headers);
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().any(|(name, _)| name == "session-id"));
        assert!(filtered.iter().any(|(name, _)| name == "x-codex-test"));
    }

    #[test]
    fn native_affinity_prefers_header_then_prompt_cache_key() {
        let headers = hdr_for_native(&[("session-id", "header-session")]);
        let body = r#"{"model":"m","prompt_cache_key":"body-session","input":"hello"}"#;
        assert_eq!(native_session_key(&headers, body).as_deref(), Some("header-session"));
        assert_eq!(
            native_session_key(&HeaderMap::new(), body).as_deref(),
            Some("body-session")
        );
        assert!(native_session_key(&HeaderMap::new(), r#"{"model":"m","input":"hello"}"#).is_some());
    }

    fn hdr_for_native(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        headers
    }

    #[cfg(feature = "codex")]
    #[test]
    fn zstd_body_is_decoded_with_limit() {
        let raw = br#"{"model":"gpt-test","stream":true,"input":[]}"#;
        let compressed = zstd::stream::encode_all(&raw[..], 1).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_ENCODING,
            axum::http::HeaderValue::from_static("zstd"),
        );
        assert_eq!(
            decode_native_body(&headers, &compressed, 16 * 1024 * 1024).unwrap(),
            String::from_utf8(raw.to_vec()).unwrap()
        );
        assert!(decode_native_body(&headers, &compressed, 8).is_err());
    }

    struct NativeMockProvider {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        seen_headers: std::sync::Arc<parking_lot::Mutex<Vec<(String, String)>>>,
        fail_first: bool,
        /// 首次调用改用这条脚本流(过载/扣留测试用);之后的调用回到默认的正常流。
        first_script: parking_lot::Mutex<Option<NativeStream>>,
        /// 每次调用落在哪个号上。
        seen_accounts: parking_lot::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl Provider for NativeMockProvider {
        fn family(&self) -> &'static str {
            "codex"
        }
        fn account_schema(&self) -> &'static [gw_core::account::FieldSpec] {
            &[]
        }
        async fn list_models(&self) -> Result<Vec<gw_core::model::ModelInfo>, UpstreamError> {
            Ok(Vec::new())
        }
        async fn chat(
            &self,
            _req: ChatRequest,
            _ctx: &CallCtx,
        ) -> Result<gw_core::provider::ChatStream, UpstreamError> {
            panic!("原生入口不得经过 Anthropic chat")
        }
        fn native_responses(&self) -> bool {
            true
        }
        async fn chat_native(
            &self,
            req: NativeRequest,
            ctx: &CallCtx,
        ) -> Result<NativeStream, UpstreamError> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            *self.seen_headers.lock() = req.headers;
            self.seen_accounts.lock().push(ctx.account.account_id.clone());
            if self.fail_first && call == 1 {
                return Err(UpstreamError::new(UpstreamErrorKind::ServerError, "首次失败"));
            }
            if let Some(script) = self.first_script.lock().take() {
                return Ok(script);
            }
            let completed = serde_json::json!({
                "type": "response.completed",
                "response": {"id": "resp-native", "model": req.model, "output": []}
            });
            let items = vec![
                Ok(NativeItem::ResponseHeaders(vec![
                    ("x-codex-request-id".into(), "codex-id".into()),
                    ("x-request-id".into(), "request-id".into()),
                    ("set-cookie".into(), "must-not-pass".into()),
                ])),
                Ok(NativeItem::Frame(bytes::Bytes::from(format!(
                    "event: response.completed\ndata: {completed}\n\n"
                )))),
                Ok(NativeItem::Usage(ChatUsage {
                    input_tokens: 10,
                    output_tokens: 2,
                    cache_read_tokens: 3,
                    ..Default::default()
                })),
            ];
            Ok(Box::pin(futures::stream::iter(items)))
        }
        async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
            Ok(account.clone())
        }
    }

    fn native_state(
        provider: std::sync::Arc<NativeMockProvider>,
        accounts: usize,
    ) -> Arc<WorkerState> {
        let accounts = (0..accounts)
            .map(|index| {
                Arc::new(Account {
                    account_id: format!("native-{index}"),
                    provider: "codex".into(),
                    max_concurrency: 2,
                    disabled: false,
                    created_at: 0,
                    extra: [("access_token".into(), serde_json::json!("at"))].into(),
                })
            })
            .collect();
        Arc::new(WorkerState {
            instance: 0,
            egress_desc: String::new(),
            group: String::new(),
            provider,
            settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
            max_body_bytes: 16 * 1024 * 1024,
            scheduler: AccountScheduler::new(
                accounts,
                &gw_core::config::SchedulerConfig::default(),
            ),
            refresh_locks: parking_lot::Mutex::new(std::collections::HashMap::new()),
            rejection_refresh_at: parking_lot::Mutex::new(std::collections::HashMap::new()),
            usage_sink: None,
            pending_writes: PendingWrites::new(),
            refresh_flights: Arc::new(refresh_flight::RefreshFlights::new()),
            store: None,
            quota_cache: parking_lot::Mutex::new(std::collections::HashMap::new()),
            quota_inflight: parking_lot::Mutex::new(std::collections::HashSet::new()),
            quota_sem: Arc::new(tokio::sync::Semaphore::new(1)),
            sync_lock: tokio::sync::Mutex::new(()),
            group_views: parking_lot::RwLock::new(std::collections::HashMap::new()),
            _client: reqwest::Client::new(),
        })
    }

    type SeenHeaders = Arc<parking_lot::Mutex<Vec<(String, String)>>>;
    type NativeMock = (Arc<NativeMockProvider>, Arc<std::sync::atomic::AtomicUsize>, SeenHeaders);

    fn native_mock(fail_first: bool) -> NativeMock {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let headers = Arc::new(parking_lot::Mutex::new(Vec::new()));
        (
            Arc::new(NativeMockProvider {
                calls: calls.clone(),
                seen_headers: headers.clone(),
                fail_first,
                first_script: parking_lot::Mutex::new(None),
                seen_accounts: parking_lot::Mutex::new(Vec::new()),
            }),
            calls,
            headers,
        )
    }

    #[tokio::test]
    async fn native_nonstream_returns_completed_response_object() {
        let (provider, _, _) = native_mock(false);
        let st = native_state(provider, 1);
        let response = native_entry(
            st,
            HeaderMap::new(),
            bytes::Bytes::from(r#"{"model":"gpt-test","stream":false,"input":[]}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["id"], "resp-native");
        assert!(value.get("type").is_none(), "只返回 response 对象而非 completed 事件");
    }

    #[cfg(feature = "codex")]
    #[tokio::test]
    async fn native_stream_zstd_and_headers_end_to_end() {
        let (provider, _, seen_headers) = native_mock(false);
        let st = native_state(provider, 1);
        let raw = r#"{"model":"gpt-test","stream":true,"input":[]}"#;
        let compressed = zstd::stream::encode_all(raw.as_bytes(), 1).unwrap();
        let headers = hdr_for_native(&[
            ("content-encoding", "zstd"),
            ("authorization", "must-not-pass"),
            ("x-gw-internal", "must-not-pass"),
            ("x-codex-test", "pass"),
        ]);
        let response = native_entry(st, headers, bytes::Bytes::from(compressed)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-codex-request-id"], "codex-id");
        assert_eq!(response.headers()["x-request-id"], "request-id");
        assert!(!response.headers().contains_key("set-cookie"));
        let body = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("event: response.completed"));
        let seen = seen_headers.lock();
        assert!(seen.iter().any(|(name, _)| name == "x-codex-test"));
        assert!(!seen.iter().any(|(name, _)| name == "authorization"));
        assert!(!seen.iter().any(|(name, _)| name == "x-gw-internal"));
    }

    fn sse(kind: &str, data: serde_json::Value) -> Result<NativeItem, UpstreamError> {
        Ok(NativeItem::Frame(bytes::Bytes::from(format!("event: {kind}\ndata: {data}\n\n"))))
    }

    fn preamble() -> Vec<Result<NativeItem, UpstreamError>> {
        vec![
            Ok(NativeItem::ResponseHeaders(vec![("x-request-id".into(), "rid".into())])),
            sse("response.created", serde_json::json!({"type": "response.created", "sequence_number": 0})),
            sse("response.in_progress", serde_json::json!({"type": "response.in_progress", "sequence_number": 1})),
        ]
    }

    fn overloaded() -> Result<NativeItem, UpstreamError> {
        Err(UpstreamError::new(UpstreamErrorKind::Overloaded, "server_is_overloaded"))
    }

    async fn post_stream(st: Arc<WorkerState>, session: &str) -> (StatusCode, String) {
        let response = native_entry(
            st,
            hdr_for_native(&[("session-id", session)]),
            bytes::Bytes::from(r#"{"model":"gpt-test","stream":true,"input":[]}"#),
        )
        .await;
        let status = response.status();
        let body = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[test]
    fn preamble_frames_are_held_and_content_frames_commit() {
        let frame = |kind: &str| format!("event: {kind}\ndata: {{\"type\":\"{kind}\"}}\n\n");
        for kind in ["response.created", "response.in_progress", "response.output_item.added", "codex.rate_limits"] {
            assert!(!native_frame_commits(frame(kind).as_bytes()), "{kind} 是开场白");
        }
        for kind in [
            "response.output_text.delta",
            "response.reasoning_summary_text.delta",
            "response.function_call_arguments.delta",
            "response.output_item.done",
            "response.completed",
            "response.failed",
        ] {
            assert!(native_frame_commits(frame(kind).as_bytes()), "{kind} 是实质内容");
        }
        assert!(!native_frame_commits(b": keep-alive\n\n"), "注释行不开流");
        assert!(native_frame_commits(b"data: not-json\n\n"), "认不出的帧宁可开流");
    }

    /// 2026-11-24 codex:开场白已到、实质内容未到时上游过载 → 不再回 200 空流,
    /// 而是 529(客户端/中转会重试),并放弃会话亲和:同会话的重试落到另一个号上。
    #[tokio::test]
    async fn native_overload_before_content_returns_529_and_retry_switches_account() {
        let (provider, _, _) = native_mock(false);
        let mut script = preamble();
        script.push(overloaded());
        *provider.first_script.lock() = Some(Box::pin(futures::stream::iter(script)));
        let st = native_state(provider.clone(), 2);
        let (status, body) = post_stream(st.clone(), "sess-1").await;
        assert_eq!(status.as_u16(), 529, "开场阶段过载要回真实状态码: {body}");
        assert!(!body.contains("response.created"), "扣住的开场白不能漏给客户端");
        let (status, body) = post_stream(st, "sess-1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("response.completed"));
        let seen = provider.seen_accounts.lock().clone();
        assert_eq!(seen.len(), 2);
        assert_ne!(seen[0], seen[1], "过载后放弃亲和,同会话重试必须换号: {seen:?}");
    }

    /// 对照:没有过载时同会话保持亲和(证明上面的换号确实来自放弃亲和,不是轮转)。
    #[tokio::test]
    async fn native_same_session_sticks_without_overload() {
        let (provider, _, _) = native_mock(false);
        let st = native_state(provider.clone(), 2);
        assert_eq!(post_stream(st.clone(), "sess-2").await.0, StatusCode::OK);
        assert_eq!(post_stream(st, "sess-2").await.0, StatusCode::OK);
        let seen = provider.seen_accounts.lock().clone();
        assert_eq!(seen[0], seen[1], "无过载时同会话应粘在同一个号: {seen:?}");
    }

    /// 实质内容已经下发后才过载:只能 200 + 流内 error(已发出的字节收不回),亲和照样放弃。
    #[tokio::test]
    async fn native_overload_after_content_keeps_200_and_still_releases_affinity() {
        let (provider, _, _) = native_mock(false);
        let mut script = preamble();
        script.push(sse(
            "response.output_text.delta",
            serde_json::json!({"type": "response.output_text.delta", "delta": "hi"}),
        ));
        script.push(overloaded());
        *provider.first_script.lock() = Some(Box::pin(futures::stream::iter(script)));
        let st = native_state(provider.clone(), 2);
        let (status, body) = post_stream(st.clone(), "sess-3").await;
        assert_eq!(status, StatusCode::OK);
        let created = body.find("response.created").expect("开场白要补发");
        let delta = body.find("response.output_text.delta").expect("内容要下发");
        let error = body.find("event: error").expect("过载走流内 error");
        assert!(created < delta && delta < error, "顺序不能乱: {body}");
        post_stream(st, "sess-3").await;
        let seen = provider.seen_accounts.lock().clone();
        assert_ne!(seen[0], seen[1], "流内过载同样放弃亲和: {seen:?}");
    }

    /// 扣留有上限:上游迟迟不出实质内容时到点照常开流,扣住的帧一帧不丢、顺序不变。
    #[tokio::test(start_paused = true)]
    async fn native_preamble_hold_expires_and_flushes_everything() {
        let (provider, _, _) = native_mock(false);
        let late = futures::stream::once(async {
            tokio::time::sleep(NATIVE_PREAMBLE_HOLD + std::time::Duration::from_secs(10)).await;
            sse(
                "response.completed",
                serde_json::json!({"type": "response.completed", "response": {"id": "r", "output": []}}),
            )
        });
        let script = futures::stream::iter(preamble()).chain(late);
        *provider.first_script.lock() = Some(Box::pin(script));
        let st = native_state(provider, 1);
        let (status, body) = post_stream(st, "sess-4").await;
        assert_eq!(status, StatusCode::OK);
        let created = body.find("response.created").unwrap();
        let progress = body.find("response.in_progress").unwrap();
        let completed = body.find("response.completed\ndata").unwrap();
        assert!(created < progress && progress < completed, "{body}");
    }

    #[tokio::test]
    async fn native_preheader_failure_switches_account() {
        let (provider, calls, _) = native_mock(true);
        let st = native_state(provider, 2);
        let response = native_entry(
            st,
            HeaderMap::new(),
            bytes::Bytes::from(r#"{"model":"gpt-test","stream":false,"input":[]}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
