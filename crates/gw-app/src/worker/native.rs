//! 原生 OpenAI Responses 链路：不经过 Anthropic 中间格式。

use super::*;

pub(super) async fn native_entry(
    st: Arc<WorkerState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let request = native_entry_inner(st.clone(), headers, body);
    match &st.breaker {
        Some(breaker) => match breaker.run(request).await {
            Ok(response) => response,
            Err(_) => error_response(
                Wire::OpenAiResponses,
                StatusCode::SERVICE_UNAVAILABLE,
                pool_breaker::CLIENT_BREAKER_MESSAGE,
            ),
        },
        None => request.await,
    }
}

async fn native_entry_inner(
    st: Arc<WorkerState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let started_at = std::time::Instant::now();
    let body = match decode_native_body(&headers, &body, st.max_body_bytes) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let mut req = match NativeRequest::from_responses_body(body.clone(), native_headers(&headers)) {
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
    // 终端用户(下游 `x-gw-end-user`):这条链路只落库(请求日志 / 用量),并接入 batch_guard / user_guard。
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
    // 内部会话隔离作用域：对 client_key 做 SHA-256 脱敏摘要（ck_<16hex>），
    // 既按认证客户 + 分组严格隔离 tracker / WS manager / 调度亲和，又确保原始 API key 绝不进入任何日志。
    let client_scope_tag = client_key_scope_tag(&client_key);
    req = req.with_session_scope(format!(
        "client={client_scope_tag};group={}",
        group.as_deref().unwrap_or("")
    ));
    if let Some(response) = pool_breaker_gate(&st, Wire::OpenAiResponses) {
        return response;
    }
    let guard_req = native_guard_request(&req, &end_user);
    if let Some(response) = batch_guard_gate(&st, &guard_req, &client_key, Wire::OpenAiResponses, started_at) {
        return response;
    }
    if let Some(response) = user_guard_gate(&st, &guard_req, &client_key, Wire::OpenAiResponses, started_at) {
        return response;
    }
    let refusal_req = native_refusal_guard_request(&req, &end_user);
    let refusal_pin = match refusal_guard_gate(
        &st,
        &refusal_req,
        &client_key,
        Wire::OpenAiResponses,
        started_at,
    ) {
        Ok(pin) => pin,
        Err(response) => return *response,
    };
    let view = group
        .as_deref()
        .map(|name| st.group_views.read().get(name).cloned().unwrap_or_default());
    let session = native_session_key(&headers, &body);
    let scheduler_session = native_scheduler_session_key(&headers, session.as_deref());
    let client_scope = (!client_scope_tag.is_empty()).then_some(client_scope_tag.as_str());
    let affinity_key = group_scoped_affinity_key(group.as_deref(), client_scope, scheduler_session);
    let total = st.scheduler.total().max(1);
    let general_cap = st.scheduler.max_switch_attempts().min(total).max(1);
    let retry_started = std::time::Instant::now();
    const RETRY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);
    let preferred_os = detect_native_preferred_os(&req.body, &req.headers);
    let pick_hints = scheduler::PickHints {
        pin_key: None,
        input_tokens_est: 0,
        ci_wait_deadline: Some(retry_started + st.scheduler.cost_index_max_wait()),
        preferred_os,
        tenant_key: None,
        disable_whole_pool_heal: false,
    };
    let mut attempts = 0;
    let unroutable_seen = std::sync::atomic::AtomicBool::new(false);
    let mut guard_skipped: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut last_attempt_diag: Option<(Arc<Account>, gw_core::provider::NativeDiagnostics)> = None;
    // 本轮请求已饱和（local_capacity）需跳过的账号集：切换至其他可用号而不惩罚饱和号健康。
    let mut excluded_accounts: std::collections::HashSet<String> = std::collections::HashSet::new();

    loop {
        if observe_tripped_protocol_guard(&st) {
            return error_response(
                Wire::OpenAiResponses,
                StatusCode::SERVICE_UNAVAILABLE,
                UpstreamErrorKind::GuardBlocked.client_message(),
            );
        }
        attempts += 1;
        let mut lease = match st
            .scheduler
            .acquire_with_hints(
                affinity_key.as_deref(),
                &pick_hints,
                |account| {
                    if excluded_accounts.contains(&account.account_id) {
                        return false;
                    }
                    if refusal_pin
                        .as_ref()
                        .is_some_and(|p| !p.matches(&account.account_id, st.provider.family()))
                    {
                        return false;
                    }
                    if !st.provider.account_supports_model(account, &req.model)
                        || st
                            .scheduler
                            .is_model_unavailable(&account.account_id, &req.model)
                    {
                        return false;
                    }
                    if guard_skipped.contains(&account.account_id) {
                        unroutable_seen.store(true, std::sync::atomic::Ordering::Relaxed);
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
                if let Some(p) = &refusal_pin {
                    tracing::warn!(
                        model = %req.model,
                        account = %p.account_id,
                        strikes = p.strikes,
                        "原生 Responses 拒答记忆:钉的号此刻用不了({error}),本地回拒答"
                    );
                    return refusal_repeat_response(
                        &st,
                        &refusal_req,
                        &client_key,
                        Wire::OpenAiResponses,
                        started_at,
                        &p.message,
                        p.strikes,
                    );
                }
                let error = remap_unroutable(
                    error,
                    unroutable_seen.load(std::sync::atomic::Ordering::Relaxed),
                );
                let code = acquire_error_status(&error);
                tracing::warn!(
                    group = %group.as_deref().unwrap_or("-"),
                    model = %req.model,
                    status = code.as_u16(),
                    "原生 Responses 选号失败: {error}"
                );
                if let Some((diag_account, diag)) = last_attempt_diag.take() {
                    spawn_native_request_log_with_diag(
                        &st,
                        req.clone(),
                        Some(diag_account),
                        client_key.clone(),
                        end_user.clone(),
                        req.stream,
                        false,
                        Some(code.as_u16() as i64),
                        Some(format!("{error:?}")),
                        Some(started_at.elapsed().as_millis() as i64),
                        None,
                        None,
                        None,
                        Some(diag),
                    );
                }
                return error_response(Wire::OpenAiResponses, code, error.client_message());
            }
        };
        let account_id = lease.account_id().to_owned();
        let lease_account = lease.account.clone();
        let account = match st
            .ensure_credentialed_with_gens(
                lease.account.clone(),
                lease.credential_gen,
                lease.at_gen,
            )
            .await
        {
            Ok((account, new_cred_gen, new_at_gen)) => {
                lease.credential_gen = new_cred_gen;
                lease.at_gen = new_at_gen;
                account
            }
            Err(error) => {
                // 本地等待超时(刷新还在后台跑)等连带失败不是账号故障,不计入账号健康。
                if !error.collateral_failure {
                    st.scheduler.report_upstream_failure_for_gens(
                        &account_id,
                        &error,
                        lease.suspend_gen,
                        lease.credential_gen,
                        lease.at_gen,
                    );
                }
                let mut lane_wide_guard = false;
                if error.kind == UpstreamErrorKind::GuardBlocked {
                    record_guard_blocked(&st, &account_id, &error);
                    guard_skipped.insert(account_id.clone());
                    lane_wide_guard = is_lane_wide_guard_error(&st, &error);
                }
                super::flush_provider_guard_block_notifications(&st);
                if let Some(d) = st.provider.take_native_diagnostics(&req, &lease_account) {
                    report_and_alert_codex_diagnostics(&st, &account_id, &d);
                    last_attempt_diag = Some((lease_account.clone(), d));
                }
                drop(lease);
                if lane_wide_guard
                    || !error.kind.worth_switching_account()
                    || retry_started.elapsed() >= RETRY_DEADLINE
                    || attempts >= switch_cap(error.kind, total, general_cap)
                {
                    if let Some((diag_account, diag)) = last_attempt_diag.take() {
                        spawn_native_request_log_with_diag(
                            &st,
                            req.clone(),
                            Some(diag_account),
                            client_key.clone(),
                            end_user.clone(),
                            req.stream,
                            false,
                            Some(upstream_status(error.kind).as_u16() as i64),
                            Some(format!("{:?}", error.kind)),
                            Some(started_at.elapsed().as_millis() as i64),
                            None,
                            None,
                            None,
                            Some(diag),
                        );
                    }
                    return upstream_error_response_wire(Wire::OpenAiResponses, &error);
                }
                continue;
            }
        };
        // 仅传干净的线缆会话键（绝不把含 `\0` 分隔符的内部 `affinity_key` 漏进 `CallCtx` / 线缆头）。
        let wire_session = session.clone().unwrap_or_default();
        let mut ctx = CallCtx {
            account,
            session_id: wire_session.clone(),
            cache_key: wire_session,
        };
        let (call_result, already_overload_retried) =
            native_chat_with_overload_backoff(&st, &req, &ctx, &account_id, view.as_ref()).await;
        let call_result = match call_result {
            Ok(stream) => Ok(stream),
            // 仅对可刷新的 401 Token 过期执行单飞刷新重试；永久 402/403 workspace 封禁/停用
            // (`non_refreshable == true`) 绝不反复打 `/oauth/token`，直接落入下方禁用路径。
            Err(error)
                if error.is_refreshable_token_error()
                    && !error.delivery.may_have_executed()
                    && !st.provider.refresh_exempt(&ctx.account) =>
            {
                tracing::info!(
                    account = %account_id,
                    "原生 Responses 401/403 token 失效，走单飞锁刷新后同号重试"
                );
                let rejected = ctx.account.extra_str("access_token").map(str::to_owned);
                match st
                    .refresh_after_rejection_with_gens(
                        ctx.account.clone(),
                        rejected.as_deref(),
                        lease.credential_gen,
                    )
                    .await
                {
                    Ok((refreshed, new_cred_gen, new_at_gen)) => {
                        lease.credential_gen = new_cred_gen;
                        lease.at_gen = new_at_gen;
                        ctx.account = refreshed;
                        if !st
                            .scheduler
                            .note_upstream_call(&ctx.account.account_id, view.as_ref())
                        {
                            tracing::info!(
                                account = %account_id,
                                "原生 Responses 刷新后重试被 RPM 准入拦住，直接换号"
                            );
                            if let Some(d) = st.provider.take_native_diagnostics(&req, &ctx.account)
                            {
                                report_and_alert_codex_diagnostics(
                                    &st,
                                    &ctx.account.account_id,
                                    &d,
                                );
                                last_attempt_diag = Some((ctx.account.clone(), d));
                            }
                            drop(lease);
                            if retry_started.elapsed() >= RETRY_DEADLINE
                                || attempts >= switch_cap(error.kind, total, general_cap)
                            {
                                let (diag_account, diag) = match last_attempt_diag.take() {
                                    Some((a, d)) => (a, Some(d)),
                                    None => (ctx.account.clone(), None),
                                };
                                spawn_native_request_log_with_diag(
                                    &st,
                                    req.clone(),
                                    Some(diag_account),
                                    client_key.clone(),
                                    end_user.clone(),
                                    req.stream,
                                    false,
                                    Some(upstream_status(error.kind).as_u16() as i64),
                                    Some(format!("{:?}", error.kind)),
                                    Some(started_at.elapsed().as_millis() as i64),
                                    None,
                                    None,
                                    None,
                                    diag,
                                );
                                return upstream_error_response_wire(Wire::OpenAiResponses, &error);
                            }
                            continue;
                        }
                        st.provider.chat_native(req.clone(), &ctx).await
                    }
                    Err(refresh_err) => Err(refresh_err),
                }
            }
            Err(error) => Err(error),
        };
        match call_result {
            Ok(stream) => {
                return finish_native_response(
                    st,
                    lease,
                    stream,
                    req,
                    refusal_req,
                    client_key,
                    end_user,
                    ctx,
                    view,
                    started_at,
                    affinity_key,
                    already_overload_retried,
                )
                .await;
            }
            Err(error) => {
                let kind = error.kind;
                tracing::warn!(account = %account_id, kind = ?kind, local_capacity = error.local_capacity, "原生 Responses 失败: {error}");
                if !error.collateral_failure
                    && !error.local_capacity
                    && should_report_inference_failure(st.provider.as_ref(), &ctx.account, &error)
                {
                    st.scheduler.report_upstream_failure_for_gens(
                        &account_id,
                        &error,
                        lease.suspend_gen,
                        lease.credential_gen,
                        lease.at_gen,
                    );
                    // Round2 P2-4 / Round3 P1-2: Codex 不可刷新 402/403（deactivated_workspace / account_deactivated）
                    // 不走 refresh_auth，需经世代校验 + pending_writes 落库 `rt_dead_fp` 防止重启后失锁重撞上游。
                    WorkerState::spawn_persist_codex_dead_rt_fp(
                        &st,
                        &ctx.account,
                        &error,
                        Some(lease.credential_gen),
                        Some(lease.at_gen),
                    );
                }
                if error.local_capacity {
                    // 本地 WS 连接池饱和（未发往上游）：不惩罚该号健康，也不走同号过载退避，
                    // 而是将其加入本轮排除集，立即切换到其他可用账号。
                    excluded_accounts.insert(account_id.clone());
                } else {
                    release_affinity_on_overload(&st, affinity_key.as_deref(), &account_id, &error);
                }
                if kind == UpstreamErrorKind::ModelNotAvailable {
                    st.scheduler.note_model_unavailable(&account_id, &req.model, &error);
                }
                let mut lane_wide_guard = false;
                if kind == UpstreamErrorKind::GuardBlocked {
                    record_guard_blocked(&st, &account_id, &error);
                    guard_skipped.insert(account_id.clone());
                    lane_wide_guard = is_lane_wide_guard_error(&st, &error);
                }
                super::flush_provider_guard_block_notifications(&st);
                if let Some(d) = st.provider.take_native_diagnostics(&req, &ctx.account) {
                    report_and_alert_codex_diagnostics(&st, &ctx.account.account_id, &d);
                    last_attempt_diag = Some((ctx.account.clone(), d));
                }
                drop(lease);
                let worth_switch = error.local_capacity || kind.worth_switching_account();
                let cap = if error.local_capacity {
                    total
                } else {
                    switch_cap(kind, total, general_cap)
                };
                if lane_wide_guard
                    || error.delivery.may_have_executed()
                    || !worth_switch
                    || retry_started.elapsed() >= RETRY_DEADLINE
                    || attempts >= cap
                {
                    let (diag_account, diag) = match last_attempt_diag.take() {
                        Some((a, d)) => (a, Some(d)),
                        None => (ctx.account.clone(), None),
                    };
                    let explicit_refusal = if kind == UpstreamErrorKind::ContentFiltered {
                        Some(error.client_message())
                    } else {
                        explicit_refusal_reason(diag.as_ref(), None, None)
                    };
                    if let Some(reason) = explicit_refusal.as_deref() {
                        refusal_guard_record(
                            &st.scheduler,
                            &refusal_req,
                            &client_key,
                            Some(&ctx.account),
                            false,
                            Some(CONTENT_FILTERED_KIND),
                            Some(reason),
                        );
                    }
                    spawn_native_request_log_with_diag(
                        &st,
                        req.clone(),
                        Some(diag_account),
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
                        diag,
                    );
                    return upstream_error_response_wire(Wire::OpenAiResponses, &error);
                }
            }
        }
    }
}

#[cfg(feature = "codex")]
fn detect_native_preferred_os(
    body: &str,
    headers: &[(String, String)],
) -> Option<scheduler::PreferredOs> {
    match gw_codex::translator::detect_desktop_os_hint(body, headers) {
        Some(gw_codex::translator::DesktopOsHint::Windows) => Some(scheduler::PreferredOs::Windows),
        Some(gw_codex::translator::DesktopOsHint::MacOs) => Some(scheduler::PreferredOs::MacOs),
        Some(gw_codex::translator::DesktopOsHint::Any) => Some(scheduler::PreferredOs::DesktopAny),
        None => Some(scheduler::PreferredOs::Cli),
    }
}

#[cfg(not(feature = "codex"))]
fn detect_native_preferred_os(
    _body: &str,
    _headers: &[(String, String)],
) -> Option<scheduler::PreferredOs> {
    None
}

/// 对认证 `client_key` 做单向 SHA-256 截断摘要（`ck_<16hex>`），避免原始密钥进入调度器日志或内部作用域串。
fn client_key_scope_tag(client_key: &str) -> String {
    let trimmed = client_key.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    use sha2::Digest;
    let digest = sha2::Sha256::digest(trimmed.as_bytes());
    let mut out = String::with_capacity(3 + 16);
    out.push_str("ck_");
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// 调度器内部会话/线程键：保留显式 `thread-id`（即使含 `/` 如 `team/a`），
/// 防止同一 `session-id` 下多个独立子线程在调度器 `codex_threads` 计数中合并。
fn native_scheduler_session_key(headers: &HeaderMap, session: Option<&str>) -> Option<String> {
    let thread = headers
        .get("thread-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match (session, thread) {
        (Some(s), Some(t)) if t != s => Some(format!("{s}\u{1f}t={t}")),
        (Some(s), _) => Some(s.to_owned()),
        (None, Some(t)) => Some(t.to_owned()),
        (None, None) => None,
    }
}

fn native_session_key(headers: &HeaderMap, body: &str) -> Option<String> {
    if let Some(value) = headers
        .get("session-id")
        .or_else(|| headers.get("session_id"))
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
    let has_session_id = headers
        .get("session-id")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.trim().is_empty());
    // 严格按精确入站白名单放行（零黑名单、零未知头透传）。
    for (name, value) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        if lower == "session_id" {
            if !has_session_id {
                if let Ok(value) = value.to_str() {
                    forwarded.push(("session-id".to_owned(), value.to_owned()));
                    continue;
                }
            }
            dropped.push(lower);
            continue;
        }
        if !gw_core::openai::is_allowed_inbound_responses_header(&lower) {
            dropped.push(lower);
            continue;
        }
        if let Ok(value) = value.to_str() {
            forwarded.push((lower, value.to_owned()));
        }
    }
    if !dropped.is_empty() {
        tracing::debug!(dropped_headers = ?dropped, "原生 Responses 非白名单请求头已丢弃");
    }
    forwarded
}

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

#[allow(clippy::too_many_arguments)]
async fn finish_native_response(
    st: Arc<WorkerState>,
    lease: scheduler::AccountLease,
    mut stream: NativeStream,
    req: NativeRequest,
    guard_req: ChatRequest,
    client_key: String,
    end_user: String,
    ctx: CallCtx,
    view: Option<scheduler::GroupView>,
    started_at: std::time::Instant,
    affinity_key: Option<String>,
    mut already_overload_retried: bool,
) -> axum::response::Response {
    let account = ctx.account.clone();
    let affinity = affinity_key.as_deref();
    let mut response_headers = match stream.next().await {
        Some(Ok(NativeItem::ResponseHeaders(headers))) => headers,
        Some(Err(error)) => {
            drop(stream);
            return native_terminal_error(
                &st,
                lease,
                &req,
                &guard_req,
                client_key,
                end_user,
                account,
                started_at,
                affinity,
                None,
                error,
            )
            .await;
        }
        _ => {
            drop(stream);
            return native_terminal_error(
                &st,
                lease,
                &req,
                &guard_req,
                client_key,
                end_user,
                account,
                started_at,
                affinity,
                None,
                UpstreamError::new(
                    UpstreamErrorKind::ServerError,
                    "原生流首项不是 ResponseHeaders",
                ),
            )
            .await;
        }
    };
    if !req.stream {
        let mut completed = None;
        let mut completed_log = None;
        let mut usage = None;
        let mut hard_error = None;
        let mut stream_refusal_reason: Option<String> = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(NativeItem::Frame(frame)) => {
                    if let Some((response, raw)) = parse_completed_frame(&frame) {
                        if stream_refusal_reason.is_none() {
                            stream_refusal_reason = response_contains_refusal(&response);
                        }
                        completed = Some(response);
                        completed_log = Some(raw);
                    } else if stream_refusal_reason.is_none() {
                        stream_refusal_reason = parse_refusal_event_frame(&frame);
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
        drop(stream);
        if let Some(error) = hard_error {
            return native_terminal_error(
                &st,
                lease,
                &req,
                &guard_req,
                client_key,
                end_user,
                account,
                started_at,
                affinity,
                stream_refusal_reason.as_deref(),
                error,
            )
            .await;
        }
        let Some(response) = completed else {
            return native_terminal_error(
                &st,
                lease,
                &req,
                &guard_req,
                client_key,
                end_user,
                account,
                started_at,
                affinity,
                stream_refusal_reason.as_deref(),
                UpstreamError::new(
                    UpstreamErrorKind::EmptyResponse,
                    "原生非流式响应缺少 response.completed",
                ),
            )
            .await;
        };
        let diag = st.provider.take_native_diagnostics(&req, &account);
        super::flush_provider_guard_block_notifications(&st);
        if let Some(d) = &diag {
            report_and_alert_codex_diagnostics(&st, &account.account_id, d);
        }
        // 仅依据明确模型拒答信号记拒答（绝不把 safety_buffering 或 user_risk 误当拒答）。
        let explicit_refusal =
            explicit_refusal_reason(diag.as_ref(), Some(&response), stream_refusal_reason.as_deref());
        if let Some(reason) = explicit_refusal.as_deref() {
            refusal_guard_record(
                &st.scheduler,
                &guard_req,
                &client_key,
                Some(&account),
                false,
                Some(CONTENT_FILTERED_KIND),
                Some(reason),
            );
        } else {
            refusal_guard_record(
                &st.scheduler,
                &guard_req,
                &client_key,
                Some(&account),
                true,
                None,
                None,
            );
        }
        st.scheduler
            .report_success_observed(&account.account_id, lease.suspend_gen, true);
        let service_tier = diag
            .as_ref()
            .and_then(|d| d.service_tier.as_deref())
            .unwrap_or("");
        finalize_usage_with_tier(
            st.usage_sink.as_ref(),
            &account.account_id,
            &req.model,
            &client_key,
            &end_user,
            st.provider.family(),
            service_tier,
            usage.as_ref(),
            true,
        )
        .await;
        spawn_native_request_log_with_diag(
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
            diag,
        );
        drop(lease);
        return (StatusCode::OK, Json(response)).into_response();
    }

    struct NativeStreamCtx {
        st: Arc<WorkerState>,
        lease: Option<scheduler::AccountLease>,
        inner: Option<NativeStream>,
        account: Arc<Account>,
        req: NativeRequest,
        guard_req: ChatRequest,
        client_key: String,
        end_user: String,
        started_at: std::time::Instant,
        first_byte_at: Option<std::time::Instant>,
        usage: Option<ChatUsage>,
        completed_log: Option<String>,
        saw_completed: bool,
        saw_eof: bool,
        saw_error: bool,
        reported: bool,
        stream_refusal_reason: Option<String>,
        refusal_recorded: bool,
        affinity_key: Option<String>,
    }

    impl Drop for NativeStreamCtx {
        fn drop(&mut self) {
            // 先释放底层流（确保 CodexDiag::Drop 在中断流时先完成上报），再采集诊断快照。
            drop(self.inner.take());
            let diag = self
                .st
                .provider
                .take_native_diagnostics(&self.req, &self.account);
            super::flush_provider_guard_block_notifications(&self.st);
            if let Some(d) = &diag {
                report_and_alert_codex_diagnostics(&self.st, &self.account.account_id, d);
            }
            // 仅当收到 response.completed 且底层传输流真正读到 EOF（包含压缩解码器 finish 校验）
            // 才判定完整成功；下游提前断连跳过 EOF 校验时不得误记成功。
            let complete = self.saw_completed && self.saw_eof && !self.saw_error;
            // 每次请求最多记录一次明确终态结果：
            // - 仅对明确拒答（diag.refusal_reason / incomplete_reason==content_filter / output 含 refusal 块）记拒答；
            // - safety_buffering 后正常输出或客户端提前取消绝不误记拒答；
            // - 终态为拒答时只记拒答，绝不记成功清除。
            if !self.refusal_recorded {
                let explicit_refusal = explicit_refusal_reason(
                    diag.as_ref(),
                    None,
                    self.stream_refusal_reason.as_deref(),
                );
                if let Some(reason) = explicit_refusal.as_deref() {
                    self.refusal_recorded = true;
                    refusal_guard_record(
                        &self.st.scheduler,
                        &self.guard_req,
                        &self.client_key,
                        Some(&self.account),
                        false,
                        Some(CONTENT_FILTERED_KIND),
                        Some(reason),
                    );
                } else if complete {
                    self.refusal_recorded = true;
                    refusal_guard_record(
                        &self.st.scheduler,
                        &self.guard_req,
                        &self.client_key,
                        Some(&self.account),
                        true,
                        None,
                        None,
                    );
                }
            }
            if !self.reported {
                if self.saw_error {
                    self.st.scheduler.report_failure_with_cred_gen(
                        &self.account.account_id,
                        UpstreamErrorKind::ServerError,
                        self.lease.as_ref().map_or(0, |lease| lease.suspend_gen),
                        self.lease.as_ref().map(|lease| lease.credential_gen),
                        "",
                    );
                } else if complete {
                    self.st.scheduler.report_success_observed(
                        &self.account.account_id,
                        self.lease.as_ref().map_or(0, |lease| lease.suspend_gen),
                        true,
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
                    let lane = self.st.provider.family();
                    let service_tier = diag
                        .as_ref()
                        .and_then(|d| d.service_tier.clone())
                        .unwrap_or_default();
                    let success = complete;
                    handle.spawn(async move {
                        let _guard = guard;
                        finalize_usage_with_tier(
                            Some(&sink),
                            &account_id,
                            &model,
                            &client_key,
                            &end_user,
                            lane,
                            &service_tier,
                            Some(&usage),
                            success,
                        )
                        .await;
                    });
                }
            }
            spawn_native_request_log_with_diag(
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
                diag,
            );
            self.lease.take();
        }
    }

    // ── 开场白扣留 ──
    // 上游先发 created / in_progress 等开场帧,过载错误往往几秒~二十几秒后才到(2026-11-24
    // 实测 95% 在 20s 内)。开场帧一下发就只能回 200 + 流内 error,客户端拿到空回复且不会重试。
    // 所以先扣住开场帧,等到第一条实质内容(见 `native_frame_commits`)才回 200 并补发;
    // 若在提交任何实质内容前收到偶发 `Overloaded`（且无 >10s 显式 retry-after），先在原号短暂退避
    // 1500ms 重试一次以保护会话粘性；若仍过载才按首包前失败回 529 并放弃亲和让重试换号。
    let mut buffered: Vec<bytes::Bytes> = Vec::new();
    let mut first_byte_at = None;
    let mut usage = None;
    let mut completed_log = None;
    let mut saw_completed = false;
    let mut saw_eof = false;
    let mut saw_response_created = false;
    let mut stream_refusal_reason: Option<String> = None;
    let mut hold_until = tokio::time::Instant::now() + NATIVE_PREAMBLE_HOLD;
    loop {
        let Ok(next) = tokio::time::timeout_at(hold_until, stream.next()).await else {
            break; // 扣留到点:照常开流
        };
        match next {
            Some(Ok(NativeItem::Frame(frame))) => {
                first_byte_at.get_or_insert_with(std::time::Instant::now);
                if frame_is_response_created(&frame) {
                    saw_response_created = true;
                }
                if let Some((response_obj, raw)) = parse_completed_frame(&frame) {
                    saw_completed = true;
                    completed_log = Some(raw);
                    if stream_refusal_reason.is_none() {
                        stream_refusal_reason = response_contains_refusal(&response_obj);
                    }
                } else if stream_refusal_reason.is_none() {
                    stream_refusal_reason = parse_refusal_event_frame(&frame);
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
                // 回归(R4 P1 #1): 严禁重放已提交推理！仅当显式 `NotSubmitted` 且尚未收到
                // `response.created`、非本地饱和且无 >10s 显式 retry-after 时，才允许原号短暂退避重试一次。
                let can_retry_same_account = !already_overload_retried
                    && !error.local_capacity
                    && error.kind == UpstreamErrorKind::Overloaded
                    && error.delivery == gw_core::error::RequestDelivery::NotSubmitted
                    && !saw_response_created
                    && !overload_has_long_retry_after(&error)
                    && st
                        .scheduler
                        .note_upstream_call(&account.account_id, view.as_ref());
                if can_retry_same_account {
                    already_overload_retried = true;
                    let backoff = native_overload_backoff();
                    tracing::info!(
                        account = %account.account_id,
                        held_frames = buffered.len(),
                        backoff_ms = backoff.as_millis() as u64,
                        "原生流建流前过载(NotSubmitted)，原号短暂退避重试一次（保持粘性）"
                    );
                    drop(stream);
                    tokio::time::sleep(backoff).await;
                    match st.provider.chat_native(req.clone(), &ctx).await {
                        Ok(mut new_stream) => match new_stream.next().await {
                            Some(Ok(NativeItem::ResponseHeaders(headers))) => {
                                response_headers = headers;
                                stream = new_stream;
                                buffered.clear();
                                first_byte_at = None;
                                usage = None;
                                completed_log = None;
                                saw_completed = false;
                                saw_eof = false;
                                saw_response_created = false;
                                stream_refusal_reason = None;
                                hold_until = tokio::time::Instant::now() + NATIVE_PREAMBLE_HOLD;
                                continue;
                            }
                            Some(Err(retry_err)) => {
                                drop(new_stream);
                                return native_terminal_error(
                                    &st,
                                    lease,
                                    &req,
                                    &guard_req,
                                    client_key,
                                    end_user,
                                    account,
                                    started_at,
                                    affinity,
                                    stream_refusal_reason.as_deref(),
                                    retry_err,
                                )
                                .await;
                            }
                            _ => {
                                drop(new_stream);
                                return native_terminal_error(
                                    &st,
                                    lease,
                                    &req,
                                    &guard_req,
                                    client_key,
                                    end_user,
                                    account,
                                    started_at,
                                    affinity,
                                    stream_refusal_reason.as_deref(),
                                    UpstreamError::new(
                                        UpstreamErrorKind::ServerError,
                                        "原生流退避重试首项不是 ResponseHeaders",
                                    ),
                                )
                                .await;
                            }
                        },
                        Err(retry_err) => {
                            return native_terminal_error(
                                &st,
                                lease,
                                &req,
                                &guard_req,
                                client_key,
                                end_user,
                                account,
                                started_at,
                                affinity,
                                stream_refusal_reason.as_deref(),
                                retry_err,
                            )
                            .await;
                        }
                    }
                }
                tracing::warn!(
                    account = %account.account_id,
                    kind = ?error.kind,
                    held_frames = buffered.len(),
                    "原生流开场阶段即上游错误,按首包前失败回显: {error}"
                );
                drop(stream);
                return native_terminal_error(
                    &st,
                    lease,
                    &req,
                    &guard_req,
                    client_key,
                    end_user,
                    account,
                    started_at,
                    affinity,
                    stream_refusal_reason.as_deref(),
                    error,
                )
                .await;
            }
            None => {
                saw_eof = true;
                break;
            }
        }
    }

    let init = NativeStreamCtx {
        st,
        lease: Some(lease),
        inner: Some(stream),
        account,
        req,
        guard_req,
        client_key,
        end_user,
        started_at,
        first_byte_at,
        usage,
        completed_log,
        saw_completed,
        saw_eof,
        saw_error: false,
        reported: false,
        stream_refusal_reason,
        refusal_recorded: false,
        affinity_key,
    };
    let frames = futures::stream::unfold(init, |mut ctx| async move {
        loop {
            let next_item = match ctx.inner.as_mut() {
                Some(inner) => inner.next().await,
                None => None,
            };
            match next_item {
                Some(Ok(NativeItem::Frame(frame))) => {
                    if ctx.first_byte_at.is_none() {
                        ctx.first_byte_at = Some(std::time::Instant::now());
                    }
                    if let Some((response_obj, raw)) = parse_completed_frame(&frame) {
                        ctx.saw_completed = true;
                        ctx.completed_log = Some(raw);
                        if ctx.stream_refusal_reason.is_none() {
                            ctx.stream_refusal_reason = response_contains_refusal(&response_obj);
                        }
                    } else if ctx.stream_refusal_reason.is_none() {
                        ctx.stream_refusal_reason = parse_refusal_event_frame(&frame);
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
                    if should_report_inference_failure(ctx.st.provider.as_ref(), &ctx.account, &error) {
                        if let Some(lease) = &ctx.lease {
                            ctx.st.scheduler.report_upstream_failure_for_gens(
                                &ctx.account.account_id,
                                &error,
                                lease.suspend_gen,
                                lease.credential_gen,
                                lease.at_gen,
                            );
                        } else {
                            ctx.st.scheduler.report_upstream_failure(
                                &ctx.account.account_id,
                                &error,
                                0,
                            );
                        }
                        WorkerState::spawn_persist_codex_dead_rt_fp(
                            &ctx.st,
                            &ctx.account,
                            &error,
                            ctx.lease.as_ref().map(|l| l.credential_gen),
                            ctx.lease.as_ref().map(|l| l.at_gen),
                        );
                    }
                    // 已开流后才冒出「模型不可用」:登记,后续请求不再撞这个号(其它报错是空操作)。
                    ctx.st.scheduler.note_model_unavailable(&ctx.account.account_id, &ctx.req.model, &error);
                    if error.kind == UpstreamErrorKind::GuardBlocked {
                        record_guard_blocked(&ctx.st, &ctx.account.account_id, &error);
                    }
                    release_affinity_on_overload(
                        &ctx.st,
                        ctx.affinity_key.as_deref(),
                        &ctx.account.account_id,
                        &error,
                    );
                    if error.kind == UpstreamErrorKind::ContentFiltered && !ctx.refusal_recorded {
                        ctx.refusal_recorded = true;
                        let msg = error.client_message();
                        refusal_guard_record(
                            &ctx.st.scheduler,
                            &ctx.guard_req,
                            &ctx.client_key,
                            Some(&ctx.account),
                            false,
                            Some(CONTENT_FILTERED_KIND),
                            Some(&msg),
                        );
                    }
                    let payload = gw_core::openai::openai_error_body(
                        upstream_status(error.kind).as_u16(),
                        &error.client_message(),
                        None,
                        None,
                    );
                    let frame = bytes::Bytes::from(format!("event: error\ndata: {payload}\n\n"));
                    return Some((Ok(frame), ctx));
                }
                None => {
                    ctx.saw_eof = true;
                    drop(ctx);
                    return None;
                }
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
        // 严格下行响应头白名单（零黑名单、零前缀通配；`x-codex-turn-state` 不在白名单内）。
        if !gw_core::openai::is_allowed_downstream_responses_header(&lower) {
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
    guard_req: &ChatRequest,
    client_key: String,
    end_user: String,
    account: Arc<Account>,
    started_at: std::time::Instant,
    affinity_key: Option<&str>,
    stream_refusal_reason: Option<&str>,
    error: UpstreamError,
) -> axum::response::Response {
    if error.kind == UpstreamErrorKind::GuardBlocked {
        record_guard_blocked(st, &account.account_id, &error);
    }
    super::flush_provider_guard_block_notifications(st);
    if should_report_inference_failure(st.provider.as_ref(), &account, &error) {
        st.scheduler.report_upstream_failure_for_gens(
            &account.account_id,
            &error,
            lease.suspend_gen,
            lease.credential_gen,
            lease.at_gen,
        );
        WorkerState::spawn_persist_codex_dead_rt_fp(
            st,
            &account,
            &error,
            Some(lease.credential_gen),
            Some(lease.at_gen),
        );
    }
    // 终态报错是「模型不可用」时登记(其它报错是空操作),后续请求不再撞这个号。
    st.scheduler.note_model_unavailable(&account.account_id, &req.model, &error);
    release_affinity_on_overload(st, affinity_key, &account.account_id, &error);
    let diag = st.provider.take_native_diagnostics(req, &account);
    if let Some(d) = &diag {
        report_and_alert_codex_diagnostics(st, &account.account_id, d);
    }
    // 回归(R5 P2-6): 终态传输错误路径（如非流式或开场期已收到显式拒答事件/信号后遇断连/EOF）
    // 仍须保留显式拒答记账，同时不篡改原始传输错误给运维上报。
    let explicit_refusal = if error.kind == UpstreamErrorKind::ContentFiltered {
        Some(error.client_message())
    } else {
        explicit_refusal_reason(diag.as_ref(), None, stream_refusal_reason)
    };
    if let Some(reason) = explicit_refusal.as_deref() {
        refusal_guard_record(
            &st.scheduler,
            guard_req,
            &client_key,
            Some(&account),
            false,
            Some(CONTENT_FILTERED_KIND),
            Some(reason),
        );
    }
    spawn_native_request_log_with_diag(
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
        diag,
    );
    drop(lease);
    upstream_error_response_wire(Wire::OpenAiResponses, &error)
}

/// 判断 `GuardBlocked` 错误是否属于全通道级（lane-wide）锁存：
/// 命中时直接短路返回 503，不再无谓遍历剩余 N 个账号；账号级/单账号模型级守卫仍允许切号。
fn is_lane_wide_guard_error(st: &WorkerState, error: &UpstreamError) -> bool {
    error.message.contains("scope=codex")
        || error.message.contains("scope=google_plan")
        || error.message.contains("scope=kilo")
        || observe_tripped_protocol_guard(st)
}

/// Codex 降智/风控告警去重窗口：同 `(account_id, reason)` 30 分钟内最多推送一次。
const CODEX_DEGRADATION_ALERT_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const CODEX_DEGRADATION_ALERT_MAX_KEYS: usize = 2048;

static CODEX_DEGRADATION_ALERT_AT: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<(String, &'static str), std::time::Instant>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

fn should_emit_degradation_alert_at(
    map: &mut std::collections::HashMap<(String, &'static str), std::time::Instant>,
    account_id: &str,
    reason: &'static str,
    now: std::time::Instant,
) -> bool {
    if map.len() >= CODEX_DEGRADATION_ALERT_MAX_KEYS {
        map.retain(|_, ts| now.saturating_duration_since(*ts) < CODEX_DEGRADATION_ALERT_COOLDOWN);
    }
    let key = (account_id.to_owned(), reason);
    if let Some(prev) = map.get(&key) {
        if now.saturating_duration_since(*prev) < CODEX_DEGRADATION_ALERT_COOLDOWN {
            return false;
        }
    }
    map.insert(key, now);
    true
}

/// 上报 Codex 诊断给调度器；若触发降智/风控动作（`user_risk` / `zero_reasoning_collapse` /
/// `watchlist_high_rate` / `rerouted`），按 `(account_id, reason)` 30 分钟去重后经既有
/// webhook 通道异步发出运营告警（未配置通知地址时优雅静默，绝不阻塞或 panic）。
fn report_and_alert_codex_diagnostics(
    st: &Arc<WorkerState>,
    account_id: &str,
    diag: &gw_core::provider::NativeDiagnostics,
) {
    // Codex 降智/风控冷却与 "[Codex 降智/风控告警]" 仅适用于 codex 通道，
    // 避免对 Kilo 等其他原生 Responses 通道误触发 Codex 冷却或错标告警。
    if st.provider.family() != "codex" {
        return;
    }
    let Some(reason) = st.scheduler.report_codex_diagnostics(account_id, diag) else {
        return;
    };
    let should_notify = {
        let mut map = CODEX_DEGRADATION_ALERT_AT.lock();
        should_emit_degradation_alert_at(&mut map, account_id, reason, std::time::Instant::now())
    };
    if !should_notify {
        return;
    }
    let text = format!(
        "[Codex 降智/风控告警] account={account_id} reason={reason} effort={:?}->{:?} reasoning_tokens={:?} sb_engaged={} rerouted={}",
        diag.effort_req,
        diag.effort_resp,
        diag.reasoning_output_tokens,
        diag.sb_engaged,
        diag.rerouted,
    );
    tracing::warn!(account = %account_id, reason, "{text}");
    if let Some(store) = st.store.clone() {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                super::pool_breaker::send_notify(&store, text).await;
            });
        }
    }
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

/// 将 Responses API 请求投影为 `batch_guard_gate` / `user_guard_gate` 识别的轻量 `ChatRequest` 形态。
fn native_guard_request(req: &NativeRequest, end_user: &str) -> ChatRequest {
    let parsed = serde_json::from_str::<serde_json::Value>(&req.body).unwrap_or(serde_json::Value::Null);
    let mut system_text: Option<String> = parsed
        .get("instructions")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut messages: Vec<serde_json::Value> = Vec::new();
    let mut has_additional_tools = false;

    match parsed.get("input") {
        Some(serde_json::Value::String(s)) => {
            messages.push(serde_json::json!({ "role": "user", "content": s }));
        }
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                let kind = item.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                if kind == "additional_tools" {
                    if item
                        .get("tools")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|t| !t.is_empty())
                    {
                        has_additional_tools = true;
                    }
                    continue;
                }
                if matches!(
                    kind,
                    "function_call" | "custom_tool_call" | "local_shell_call" | "web_search_call"
                ) {
                    messages.push(serde_json::json!({ "role": "assistant", "content": "" }));
                    continue;
                }
                if matches!(
                    kind,
                    "function_call_output" | "custom_tool_call_output" | "local_shell_call_output"
                ) {
                    messages.push(serde_json::json!({ "role": "user", "content": "" }));
                    continue;
                }
                let role = item.get("role").and_then(serde_json::Value::as_str).unwrap_or("");
                let text = extract_responses_item_text(item);
                match role {
                    "developer" | "system" => {
                        if system_text.is_none() {
                            if let Some(t) = text.filter(|s| !s.trim().is_empty()) {
                                system_text = Some(t);
                            }
                        }
                    }
                    "user" | "assistant" => {
                        messages.push(serde_json::json!({
                            "role": role,
                            "content": text.unwrap_or_default(),
                        }));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    let mut tools = parsed
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    if tools.is_empty() && has_additional_tools {
        tools.push(serde_json::json!({"type": "additional_tools"}));
    }

    let mut body = serde_json::Map::new();
    body.insert("model".into(), serde_json::json!(req.model));
    if let Some(sys) = system_text {
        body.insert("system".into(), serde_json::json!(sys));
    }
    body.insert("messages".into(), serde_json::Value::Array(messages));
    if !tools.is_empty() {
        body.insert("tools".into(), serde_json::Value::Array(tools));
    }

    let mut out = ChatRequest::from_anthropic_body(serde_json::Value::Object(body));
    out.model = req.model.clone();
    out.stream = req.stream;
    out.end_user = end_user.to_owned();
    out
}

fn extract_responses_item_text(item: &serde_json::Value) -> Option<String> {
    match item.get("content")? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(serde_json::Value::as_str))
            .find(|s| !s.trim().is_empty())
            .map(str::to_owned),
        _ => None,
    }
}

fn sha256_hex_str(raw: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(raw.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn project_responses_content_for_refusal(content: &serde_json::Value) -> serde_json::Value {
    match content {
        serde_json::Value::String(s) => serde_json::Value::String(s.clone()),
        serde_json::Value::Array(blocks) => {
            let projected: Vec<serde_json::Value> = blocks
                .iter()
                .map(|b| {
                    let kind = b.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                    match kind {
                        "input_text" | "output_text" | "text" => serde_json::json!({
                            "type": kind,
                            "text": b.get("text").and_then(serde_json::Value::as_str).unwrap_or(""),
                        }),
                        "refusal" => serde_json::json!({
                            "type": "refusal",
                            "refusal": b.get("refusal").and_then(serde_json::Value::as_str).unwrap_or(""),
                        }),
                        "input_image" => {
                            let img_src = b
                                .get("image_url")
                                .and_then(serde_json::Value::as_str)
                                .or_else(|| {
                                    b.get("image_url")
                                        .and_then(|v| v.get("url"))
                                        .and_then(serde_json::Value::as_str)
                                })
                                .unwrap_or("");
                            let detail = b.get("detail").and_then(serde_json::Value::as_str).unwrap_or("");
                            serde_json::json!({
                                "type": "input_image",
                                "detail": detail,
                                "image_sha256": if img_src.is_empty() { String::new() } else { sha256_hex_str(img_src) },
                            })
                        }
                        "input_file" => {
                            let filename = b.get("filename").and_then(serde_json::Value::as_str).unwrap_or("");
                            let file_id = b.get("file_id").and_then(serde_json::Value::as_str).unwrap_or("");
                            let file_data = b.get("file_data").and_then(serde_json::Value::as_str).unwrap_or("");
                            serde_json::json!({
                                "type": "input_file",
                                "filename": filename,
                                "file_id": file_id,
                                "file_sha256": if file_data.is_empty() { String::new() } else { sha256_hex_str(file_data) },
                            })
                        }
                        _ => {
                            let serialized = serde_json::to_string(b).unwrap_or_default();
                            serde_json::json!({
                                "type": kind,
                                "digest": sha256_hex_str(&serialized),
                            })
                        }
                    }
                })
                .collect();
            serde_json::Value::Array(projected)
        }
        other => {
            let serialized = serde_json::to_string(other).unwrap_or_default();
            serde_json::json!({ "digest": sha256_hex_str(&serialized) })
        }
    }
}

/// 专用于原生 `/v1/responses` 的 `refusal_guard` 语义完整投影（R4 P1 #3）：
/// 保留所有 `instructions` + `developer`/`system` 块、所有消息的全部文本块、图片/文件摘要哈希、
/// 全部 tool call 名称与参数、全部 tool output 完整摘要，防止共享开场白的不同请求撞车。
fn native_refusal_guard_request(req: &NativeRequest, end_user: &str) -> ChatRequest {
    let parsed = serde_json::from_str::<serde_json::Value>(&req.body).unwrap_or(serde_json::Value::Null);
    let mut system_blocks: Vec<serde_json::Value> = Vec::new();
    if let Some(inst) = parsed
        .get("instructions")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        system_blocks.push(serde_json::json!({ "type": "text", "text": inst }));
    }
    let mut messages: Vec<serde_json::Value> = Vec::new();

    match parsed.get("input") {
        Some(serde_json::Value::String(s)) => {
            messages.push(serde_json::json!({ "role": "user", "content": s }));
        }
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                let kind = item.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                if kind == "additional_tools" {
                    continue;
                }
                if matches!(
                    kind,
                    "function_call"
                        | "custom_tool_call"
                        | "local_shell_call"
                        | "web_search_call"
                        | "tool_search_call"
                ) {
                    let name = item.get("name").and_then(serde_json::Value::as_str).unwrap_or("");
                    let namespace = item
                        .get("namespace")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let payload = item
                        .get("arguments")
                        .or_else(|| item.get("input"))
                        .or_else(|| item.get("action"))
                        .or_else(|| item.get("query"))
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    messages.push(serde_json::json!({
                        "role": "assistant",
                        "content": [{
                            "type": kind,
                            "name": name,
                            "namespace": namespace,
                            "payload": payload,
                        }],
                    }));
                    continue;
                }
                if kind == "tool_search_output" {
                    let call_id = item.get("call_id").and_then(serde_json::Value::as_str).unwrap_or("");
                    let execution = item
                        .get("execution")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let tools_proj = item.get("tools").cloned().unwrap_or(serde_json::Value::Null);
                    let output_proj = item
                        .get("output")
                        .map(project_responses_content_for_refusal)
                        .unwrap_or(serde_json::Value::Null);
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": [{
                            "type": kind,
                            "call_id": call_id,
                            "execution": execution,
                            "tools": tools_proj,
                            "output": output_proj,
                        }],
                    }));
                    continue;
                }
                if matches!(
                    kind,
                    "function_call_output" | "custom_tool_call_output" | "local_shell_call_output"
                ) {
                    let call_id = item.get("call_id").and_then(serde_json::Value::as_str).unwrap_or("");
                    let output_proj = item
                        .get("output")
                        .map(project_responses_content_for_refusal)
                        .unwrap_or(serde_json::Value::Null);
                    messages.push(serde_json::json!({
                        "role": "user",
                        "content": [{
                            "type": kind,
                            "call_id": call_id,
                            "output": output_proj,
                        }],
                    }));
                    continue;
                }
                let role = item.get("role").and_then(serde_json::Value::as_str).unwrap_or("");
                match role {
                    // 回归(R5 P2-5): 对话中穿插的 `developer`/`system` 消息必须留在 `messages` 原位置，
                    // 保持相对顺序（不再全部提到 `system_blocks` 顶部），防止不同顺序请求撞指纹。
                    "developer" | "system" | "user" | "assistant" => {
                        let projected = item
                            .get("content")
                            .map(project_responses_content_for_refusal)
                            .unwrap_or(serde_json::Value::Null);
                        messages.push(serde_json::json!({
                            "role": role,
                            "content": projected,
                        }));
                    }
                    _ => {
                        let serialized = serde_json::to_string(item).unwrap_or_default();
                        messages.push(serde_json::json!({
                            "role": "other",
                            "content": [{
                                "type": kind,
                                "digest": sha256_hex_str(&serialized),
                            }],
                        }));
                    }
                }
            }
        }
        _ => {}
    }

    let mut body = serde_json::Map::new();
    body.insert("model".into(), serde_json::json!(req.model));
    if !system_blocks.is_empty() {
        body.insert("system".into(), serde_json::Value::Array(system_blocks));
    }
    body.insert("messages".into(), serde_json::Value::Array(messages));
    let mut out = ChatRequest::from_anthropic_body(serde_json::Value::Object(body));
    out.model = req.model.clone();
    out.stream = req.stream;
    out.end_user = end_user.to_owned();
    out
}

fn frame_is_response_created(frame: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(frame) else {
        return false;
    };
    for line in text.lines() {
        if let Some(ev) = line.strip_prefix("event:") {
            if ev.trim() == "response.created" {
                return true;
            }
        }
        if let Some(data) = line.strip_prefix("data:") {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(data.trim_start()) {
                if value.get("type").and_then(serde_json::Value::as_str) == Some("response.created")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// 从 Responses API `response` 对象中检测明确拒答（`incomplete_details.reason == "content_filter"`
/// 或 `output` 中含 `type == "refusal"` 项/内容块）。
fn response_contains_refusal(response: &serde_json::Value) -> Option<String> {
    if response
        .get("incomplete_details")
        .and_then(|d| d.get("reason"))
        .and_then(serde_json::Value::as_str)
        == Some("content_filter")
    {
        return Some("content_filter".to_owned());
    }
    if let Some(output) = response.get("output").and_then(serde_json::Value::as_array) {
        for item in output {
            if item.get("type").and_then(serde_json::Value::as_str) == Some("refusal") {
                let text = item
                    .get("refusal")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("content_refusal");
                return Some(text.to_owned());
            }
            if let Some(content) = item.get("content").and_then(serde_json::Value::as_array) {
                for part in content {
                    if part.get("type").and_then(serde_json::Value::as_str) == Some("refusal") {
                        let text = part
                            .get("refusal")
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("content_refusal");
                        return Some(text.to_owned());
                    }
                }
            }
        }
    }
    None
}

/// 检测流式 SSE 帧中的明确拒答事件（`response.refusal.delta` / `response.refusal.done`）。
fn parse_refusal_event_frame(frame: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(frame).ok()?;
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let value = serde_json::from_str::<serde_json::Value>(data.trim_start()).ok()?;
        let kind = value.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
        if kind == "response.refusal.done" || kind == "response.refusal.delta" {
            let reason = value
                .get("refusal")
                .or_else(|| value.get("delta"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("content_refusal");
            return Some(reason.to_owned());
        }
    }
    None
}

fn explicit_refusal_reason(
    diag: Option<&gw_core::provider::NativeDiagnostics>,
    response: Option<&serde_json::Value>,
    stream_refusal: Option<&str>,
) -> Option<String> {
    if let Some(r) = diag
        .and_then(|d| d.refusal_reason.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(r.to_owned());
    }
    if diag
        .and_then(|d| d.incomplete_reason.as_deref())
        == Some("content_filter")
    {
        return Some("content_filter".to_owned());
    }
    if let Some(r) = stream_refusal.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(r.to_owned());
    }
    response.and_then(response_contains_refusal)
}

/// 首包前 / 开场白阶段 `server_is_overloaded` 退避重试：先在原号短暂退避重试一次，
/// 避免偶发过载瞬间打碎会话粘性；若显式要求长等待（`retry-after > 10s`）或退避后仍过载，
/// 再交由外层解绑并切号（触发跨号消毒）。
const NATIVE_OVERLOAD_LONG_RETRY_AFTER_SECS: u64 = 10;

fn native_overload_backoff() -> std::time::Duration {
    #[cfg(test)]
    {
        std::time::Duration::from_millis(10)
    }
    #[cfg(not(test))]
    {
        std::time::Duration::from_millis(1500)
    }
}

/// 判断过载错误是否携带明确的较长退避提示（`> 10s`）：
/// 检查结构化 `quota_resets_at` 以及内部错误文本中的 `retry-after` / `retry_after` / `retry_after_ms` / `resets_in_seconds`。
fn overload_has_long_retry_after(error: &UpstreamError) -> bool {
    if let Some(resets_at) = error.quota_resets_at {
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if resets_at.saturating_sub(now_unix) > NATIVE_OVERLOAD_LONG_RETRY_AFTER_SECS as i64 {
            return true;
        }
    }
    let lower = error.message.to_ascii_lowercase();
    for (needle, is_ms) in [
        ("retry_after_ms", true),
        ("retry-after-ms", true),
        ("retry-after", false),
        ("retry_after", false),
        ("resets_in_seconds", false),
    ] {
        if let Some(idx) = lower.find(needle) {
            let rest = &lower[idx + needle.len()..];
            let rest = rest.trim_start_matches(['"', '\'', ' ', ':', '=']);
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(val) = digits.parse::<u64>() {
                let threshold = if is_ms {
                    NATIVE_OVERLOAD_LONG_RETRY_AFTER_SECS * 1000
                } else {
                    NATIVE_OVERLOAD_LONG_RETRY_AFTER_SECS
                };
                if val > threshold {
                    return true;
                }
            }
        }
    }
    false
}

async fn native_chat_with_overload_backoff(
    st: &Arc<WorkerState>,
    req: &NativeRequest,
    ctx: &CallCtx,
    account_id: &str,
    view: Option<&scheduler::GroupView>,
) -> (Result<NativeStream, UpstreamError>, bool) {
    match st.provider.chat_native(req.clone(), ctx).await {
        Err(err)
            if !err.local_capacity
                && err.kind == UpstreamErrorKind::Overloaded
                && err.delivery == gw_core::error::RequestDelivery::NotSubmitted
                && !overload_has_long_retry_after(&err) =>
        {
            let backoff = native_overload_backoff();
            tracing::info!(
                account = %account_id,
                backoff_ms = backoff.as_millis() as u64,
                "原生 Responses 首包前过载(NotSubmitted)，原号短暂退避重试一次（保持粘性）"
            );
            tokio::time::sleep(backoff).await;
            if !st.scheduler.note_upstream_call(account_id, view) {
                return (Err(err), true);
            }
            (st.provider.chat_native(req.clone(), ctx).await, true)
        }
        other => (other, false),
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
            ("x-oai-attestation", "must-drop"),
            ("x-codex-turn-state", "must-drop"),
            ("x-codex-test", "unknown-must-drop"),
            ("x-random-client-header", "unknown-must-drop"),
            ("session_id", "session"),
            ("x-codex-window-id", "win-1"),
        ]);
        let filtered = native_headers(&headers);
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().any(|(name, val)| name == "session-id" && val == "session"));
        assert!(filtered.iter().any(|(name, val)| name == "x-codex-window-id" && val == "win-1"));
        assert!(!filtered.iter().any(|(name, _)| name == "x-codex-test"));
        assert!(!filtered.iter().any(|(name, _)| name == "x-random-client-header"));
        assert!(!filtered.iter().any(|(name, _)| name == "x-oai-attestation"));
        assert!(!filtered.iter().any(|(name, _)| name == "x-codex-turn-state"));
    }

    #[test]
    fn native_guard_request_projects_responses_payload() {
        let req = NativeRequest::from_responses_body(
            serde_json::json!({
                "model": "gpt-6.3-astra",
                "instructions": "You are helpful",
                "input": [
                    {"role": "user", "content": [{"type": "input_text", "text": "hello"}]},
                    {"type": "additional_tools", "tools": [{"type": "function", "name": "shell"}]}
                ]
            })
            .to_string(),
            vec![],
        )
        .unwrap();
        let projected = native_guard_request(&req, "u1");
        assert_eq!(projected.end_user, "u1");
        assert_eq!(projected.body["system"], "You are helpful");
        assert_eq!(projected.body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(projected.body["tools"].as_array().unwrap().len(), 1);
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
        /// 多步脚本流队列（按 FIFO 消费，适合验证多次重试行为）。
        scripts: parking_lot::Mutex<std::collections::VecDeque<NativeStream>>,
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
            if let Some(script) = self.scripts.lock().pop_front() {
                return Ok(script);
            }
            let completed = serde_json::json!({
                "type": "response.completed",
                "response": {"id": "resp-native", "model": req.model, "output": []}
            });
            let items = vec![
                Ok(NativeItem::ResponseHeaders(vec![
                    ("x-codex-plan-type".into(), "plus".into()),
                    ("x-codex-request-id".into(), "unknown-must-drop".into()),
                    ("x-codex-turn-state".into(), "must-not-echo".into()),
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
            breaker: None,
            third_party: ThirdPartySlot::none(),
            extra_write_prefix: None,
            third_party_policy: Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy::default())),
            control_routes_enabled: true,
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
            group_views: Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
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
                scripts: parking_lot::Mutex::new(std::collections::VecDeque::new()),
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
            ("x-codex-test", "unknown-must-not-pass"),
            ("x-codex-window-id", "win-pass"),
        ]);
        let response = native_entry(st, headers, bytes::Bytes::from(compressed)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-codex-plan-type"], "plus");
        assert!(!response.headers().contains_key("x-codex-request-id"));
        assert!(!response.headers().contains_key("x-codex-turn-state"));
        assert_eq!(response.headers()["x-request-id"], "request-id");
        assert!(!response.headers().contains_key("set-cookie"));
        let body = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("event: response.completed"));
        let seen = seen_headers.lock();
        assert!(seen.iter().any(|(name, val)| name == "x-codex-window-id" && val == "win-pass"));
        assert!(!seen.iter().any(|(name, _)| name == "x-codex-test"));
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

    /// 2026-11-24 codex + R4 P1 #1: 收到 `response.created` 后上游过载（已提交推理）→
    /// 绝不静默重放原号造成双倍计费；直接回 529 并放弃会话亲和，外部重试落到另一个号。
    #[tokio::test]
    async fn native_overload_before_content_returns_529_and_retry_switches_account() {
        let (provider, _, _) = native_mock(false);
        let mut script = preamble();
        script.push(Err(UpstreamError::new(
            UpstreamErrorKind::Overloaded,
            "server_is_overloaded",
        )
        .with_delivery(gw_core::error::RequestDelivery::Submitted)));
        provider.scripts.lock().push_back(Box::pin(futures::stream::iter(script)));
        let st = native_state(provider.clone(), 2);
        let (status, body) = post_stream(st.clone(), "sess-1").await;
        assert_eq!(status.as_u16(), 529, "response.created 后过载必须立即回 529 不重放: {body}");
        assert!(!body.contains("response.created"), "扣住的开场白不能漏给客户端");
        let (status, body) = post_stream(st, "sess-1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("response.completed"));
        let seen = provider.seen_accounts.lock().clone();
        assert_eq!(seen.len(), 2, "已提交的 response.created 过载绝不原号重放: {seen:?}");
        assert_ne!(seen[0], seen[1], "过载释放亲和后，同会话重试必须换号: {seen:?}");
    }

    /// Gap #10 + R4 P1 #1: `response.created` 之前且显式 `NotSubmitted` 的偶发过载在原号短暂退避
    /// 重试一次即可成功并保持粘性；若已收到 `response.created` 或携带 >10s 显式 `retry-after`，
    /// 则绝不原号重放，直接回 529 并切号。
    #[tokio::test]
    async fn native_preamble_transient_overload_retries_once_and_preserves_sticky_affinity() {
        let (provider, _, _) = native_mock(false);
        let pre_created_script = vec![
            Ok(NativeItem::ResponseHeaders(vec![("x-request-id".into(), "rid".into())])),
            sse("codex.rate_limits", serde_json::json!({"type": "codex.rate_limits"})),
            Err(UpstreamError::new(
                UpstreamErrorKind::Overloaded,
                "server_is_overloaded",
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)),
        ];
        provider
            .scripts
            .lock()
            .push_back(Box::pin(futures::stream::iter(pre_created_script)));
        let st = native_state(provider.clone(), 2);
        let (status, body) = post_stream(st.clone(), "sess-transient-ol").await;
        assert_eq!(status, StatusCode::OK, "response.created 之前的 NotSubmitted 过载退避重试应成功: {body}");
        assert!(body.contains("response.completed"));
        let seen = provider.seen_accounts.lock().clone();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], seen[1], "偶发过载同号退避应保持粘性: {seen:?}");

        // 带 retry-after: 30s 的长过载不得原号睡等重试，直接返回 529 并换号
        let (provider2, _, _) = native_mock(false);
        let long_script = vec![
            Ok(NativeItem::ResponseHeaders(vec![("x-request-id".into(), "rid".into())])),
            Err(UpstreamError::new(
                UpstreamErrorKind::Overloaded,
                "server_is_overloaded; retry-after: 30",
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)),
        ];
        provider2
            .scripts
            .lock()
            .push_back(Box::pin(futures::stream::iter(long_script)));
        let st2 = native_state(provider2.clone(), 2);
        let (status2, _) = post_stream(st2.clone(), "sess-long-ol").await;
        assert_eq!(status2.as_u16(), 529, "长 retry-after 过载应立即回 529");
        let (status3, _) = post_stream(st2, "sess-long-ol").await;
        assert_eq!(status3, StatusCode::OK);
        let seen2 = provider2.seen_accounts.lock().clone();
        assert_eq!(seen2.len(), 2, "长 retry-after 不得做原号重试: {seen2:?}");
        assert_ne!(seen2[0], seen2[1], "长 retry-after 释放亲和后应切号: {seen2:?}");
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

    #[tokio::test]
    async fn native_passes_client_group_session_scope_without_nul_wire_session() {
        struct ScopeCaptureProvider {
            seen_scope: parking_lot::Mutex<Option<String>>,
            seen_ctx_session: parking_lot::Mutex<String>,
            refresh_calls: std::sync::atomic::AtomicUsize,
            non_refreshable_reject: bool,
        }
        #[async_trait::async_trait]
        impl Provider for ScopeCaptureProvider {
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
                panic!("unused")
            }
            fn native_responses(&self) -> bool {
                true
            }
            async fn chat_native(
                &self,
                req: NativeRequest,
                ctx: &CallCtx,
            ) -> Result<NativeStream, UpstreamError> {
                *self.seen_scope.lock() = req.session_scope.clone();
                *self.seen_ctx_session.lock() = ctx.session_id.clone();
                if self.non_refreshable_reject {
                    return Err(
                        UpstreamError::new(UpstreamErrorKind::TokenInvalid, "deactivated_workspace")
                            .with_status(402)
                            .as_non_refreshable(),
                    );
                }
                let completed = serde_json::json!({
                    "type": "response.completed",
                    "response": {"id": "resp-ok", "model": req.model, "output": []}
                });
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(NativeItem::ResponseHeaders(vec![])),
                    Ok(NativeItem::Frame(bytes::Bytes::from(format!(
                        "event: response.completed\ndata: {completed}\n\n"
                    )))),
                ])))
            }
            async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
                self.refresh_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(account.clone())
            }
        }

        let mk_state = |provider: Arc<dyn Provider>| {
            let acc = Arc::new(Account {
                account_id: "cx-1".into(),
                provider: "codex".into(),
                max_concurrency: 1,
                disabled: false,
                created_at: 0,
                extra: [("access_token".into(), serde_json::json!("at"))].into(),
            });
            let mut views = std::collections::HashMap::new();
            views.insert(
                "grpA".to_string(),
                scheduler::GroupView::new("grpA", [("cx-1".to_string(), 100)].into()),
            );
            Arc::new(WorkerState {
                instance: 0,
                egress_desc: String::new(),
                group: "grpA".into(),
                provider,
                breaker: None,
                third_party: ThirdPartySlot::none(),
                extra_write_prefix: None,
                third_party_policy: Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy::default())),
                control_routes_enabled: true,
                settings_sync: parking_lot::RwLock::new(SettingsSync::default()),
                max_body_bytes: 16 * 1024 * 1024,
                scheduler: AccountScheduler::new(
                    vec![acc],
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
                group_views: Arc::new(parking_lot::RwLock::new(views)),
                _client: reqwest::Client::new(),
            })
        };

        // 1) 验证 session_scope 含 client + group，且 CallCtx.session_id 绝不含 NUL
        let p1 = Arc::new(ScopeCaptureProvider {
            seen_scope: parking_lot::Mutex::new(None),
            seen_ctx_session: parking_lot::Mutex::new(String::new()),
            refresh_calls: std::sync::atomic::AtomicUsize::new(0),
            non_refreshable_reject: false,
        });
        let st1 = mk_state(p1.clone());
        let resp = native_entry(
            st1,
            hdr_for_native(&[("x-gw-client-key", "sk-secret-cust-1"), ("x-gw-group", "grpA")]),
            bytes::Bytes::from(r#"{"model":"gpt-test","stream":false,"input":"hi"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let expected_tag = client_key_scope_tag("sk-secret-cust-1");
        assert!(expected_tag.starts_with("ck_") && expected_tag.len() == 19);
        let scope = p1.seen_scope.lock().clone().unwrap();
        assert_eq!(scope, format!("client={expected_tag};group=grpA"));
        assert!(
            !scope.contains("sk-secret-cust-1"),
            "原始 client_key 绝不能明文进入内部 scope / 调度日志"
        );
        assert!(
            !p1.seen_ctx_session.lock().contains('\0'),
            "CallCtx.session_id 绝不能携带 NUL 字节"
        );
        // 同一 session-id 下不同 thread-id（如 team/a vs team/b）必须生成不同调度器线程键
        let h_a = hdr_for_native(&[("session-id", "sess-shared"), ("thread-id", "team/a")]);
        let h_b = hdr_for_native(&[("session-id", "sess-shared"), ("thread-id", "team/b")]);
        assert_ne!(
            native_scheduler_session_key(&h_a, Some("sess-shared")),
            native_scheduler_session_key(&h_b, Some("sess-shared")),
            "同 session 下不同 thread-id 在调度器中不得合并"
        );

        // 2) 验证永久 402 non_refreshable 拒绝绝不触发 refresh_auth
        let p2 = Arc::new(ScopeCaptureProvider {
            seen_scope: parking_lot::Mutex::new(None),
            seen_ctx_session: parking_lot::Mutex::new(String::new()),
            refresh_calls: std::sync::atomic::AtomicUsize::new(0),
            non_refreshable_reject: true,
        });
        let st2 = mk_state(p2.clone());
        let _ = native_entry(
            st2,
            hdr_for_native(&[("x-gw-group", "grpA")]),
            bytes::Bytes::from(r#"{"model":"gpt-test","stream":false,"input":"hi"}"#),
        )
        .await;
        assert_eq!(
            p2.refresh_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "永久 402 workspace 拒绝绝不能调用 refresh_auth"
        );
    }

    #[test]
    fn codex_degradation_alert_is_rate_limited_per_account_and_reason() {
        let mut map = std::collections::HashMap::new();
        let t0 = std::time::Instant::now();
        assert!(should_emit_degradation_alert_at(&mut map, "cx-1", "user_risk", t0));
        assert!(
            !should_emit_degradation_alert_at(
                &mut map,
                "cx-1",
                "user_risk",
                t0 + std::time::Duration::from_secs(60)
            ),
            "30 分钟内同号同原因应去重"
        );
        assert!(
            should_emit_degradation_alert_at(
                &mut map,
                "cx-1",
                "watchlist_high_rate",
                t0 + std::time::Duration::from_secs(60)
            ),
            "同号不同降智原因应放行"
        );
        assert!(
            should_emit_degradation_alert_at(
                &mut map,
                "cx-1",
                "user_risk",
                t0 + CODEX_DEGRADATION_ALERT_COOLDOWN + std::time::Duration::from_secs(1)
            ),
            "超过 30 分钟冷却后应允许再次告警"
        );
    }

    #[tokio::test]
    async fn native_refusal_guard_pins_and_blocks_repeated_content_filtered_prompts() {
        struct ContentFilteredProvider {
            seen_accounts: parking_lot::Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl Provider for ContentFilteredProvider {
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
                unreachable!()
            }
            fn native_responses(&self) -> bool {
                true
            }
            async fn chat_native(
                &self,
                _req: NativeRequest,
                ctx: &CallCtx,
            ) -> Result<NativeStream, UpstreamError> {
                self.seen_accounts.lock().push(ctx.account.account_id.clone());
                Err(UpstreamError::content_filtered(
                    "upstream policy rejected prompt",
                    "prompt blocked by policy",
                ))
            }
            async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
                Ok(account.clone())
            }
        }

        let _serial = super::gates::refusal_guard::TEST_SERIAL
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev_cfg = super::gates::refusal_guard::current();
        let enforce_cfg = gw_core::config::refusal_guard::RefusalGuardConfig {
            mode: gw_core::config::refusal_guard::RefusalGuardMode::Enforce,
            retries: 1,
            ttl_secs: 600,
            ..Default::default()
        };
        super::gates::refusal_guard::set_config(&enforce_cfg).unwrap();

        let provider = Arc::new(ContentFilteredProvider {
            seen_accounts: parking_lot::Mutex::new(Vec::new()),
        });
        let accounts: Vec<Arc<Account>> = (0..2)
            .map(|i| {
                Arc::new(Account {
                    account_id: format!("cx-refusal-{i}"),
                    provider: "codex".into(),
                    max_concurrency: 2,
                    disabled: false,
                    created_at: 0,
                    extra: [(
                        "access_token".into(),
                        serde_json::json!("tok-fresh"),
                    )]
                    .into_iter()
                    .collect(),
                })
            })
            .collect();
        let st = Arc::new(WorkerState {
            instance: 0,
            egress_desc: String::new(),
            group: "default".into(),
            provider: provider.clone(),
            breaker: None,
            third_party: ThirdPartySlot::none(),
            extra_write_prefix: None,
            third_party_policy: Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy::default())),
            control_routes_enabled: true,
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
            group_views: Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
            _client: reqwest::Client::new(),
        });

        let payload = bytes::Bytes::from(
            r#"{"model":"gpt-refusal-test","stream":false,"input":[{"type":"message","role":"user","content":"blocked-unique-prompt-xyz-13b"}]}"#,
        );
        // 第 1 次：落到首个号并被拒（strikes=1）
        let r1 = native_entry(st.clone(), hdr_for_native(&[("session-id", "s-r1")]), payload.clone()).await;
        assert_eq!(r1.status(), StatusCode::BAD_REQUEST);
        // 第 2 次（换不同 session-id）：strikes=1 <= retries=1，必须钉回同一个号，绝不扩散到第二个号
        let r2 = native_entry(st.clone(), hdr_for_native(&[("session-id", "s-r2")]), payload.clone()).await;
        assert_eq!(r2.status(), StatusCode::BAD_REQUEST);
        // 第 3 次：strikes=2 > retries=1，本地直接拒答，不再调用任何上游号
        let r3 = native_entry(st, hdr_for_native(&[("session-id", "s-r3")]), payload).await;
        assert_eq!(r3.status(), StatusCode::BAD_REQUEST);

        let seen = provider.seen_accounts.lock().clone();
        assert_eq!(seen.len(), 2, "第 3 次应本地拦截不再发往上游: {seen:?}");
        assert_eq!(seen[0], seen[1], "第 2 次必须钉回首个被拒账号，不扩散全池: {seen:?}");

        let _ = super::gates::refusal_guard::set_config(&prev_cfg);
    }

    #[test]
    fn native_refusal_projection_distinguishes_subsequent_blocks_images_and_tools() {
        let mk = |body: serde_json::Value| {
            let req = NativeRequest::from_responses_body(
                serde_json::to_string(&body).unwrap(),
                vec![],
            )
            .unwrap();
            let projected = native_refusal_guard_request(&req, "");
            super::gates::refusal_guard::fingerprint(&projected.model, &projected.body)
        };

        // 1) 同首块文本、不同第二块文本必须生成不同指纹
        let fp_text_a = mk(serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [{"type":"message","role":"user","content":[
                {"type":"input_text","text":"same intro"},
                {"type":"input_text","text":"second block alpha"}
            ]}]
        }));
        let fp_text_b = mk(serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [{"type":"message","role":"user","content":[
                {"type":"input_text","text":"same intro"},
                {"type":"input_text","text":"second block beta"}
            ]}]
        }));
        assert_ne!(fp_text_a, fp_text_b);

        // 2) 同文本、不同图片必须生成不同指纹
        let fp_img_a = mk(serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [{"type":"message","role":"user","content":[
                {"type":"input_text","text":"inspect image"},
                {"type":"input_image","image_url":"data:image/png;base64,AAAA"}
            ]}]
        }));
        let fp_img_b = mk(serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [{"type":"message","role":"user","content":[
                {"type":"input_text","text":"inspect image"},
                {"type":"input_image","image_url":"data:image/png;base64,BBBB"}
            ]}]
        }));
        assert_ne!(fp_img_a, fp_img_b);

        // 3) 不同 tool_call 参数 / tool output 必须生成不同指纹
        let fp_tool_a = mk(serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"type":"message","role":"user","content":"run"},
                {"type":"function_call","name":"exec","arguments":"{\"cmd\":\"ls\"}"},
                {"type":"function_call_output","call_id":"c1","output":"file_a"}
            ]
        }));
        let fp_tool_b = mk(serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"type":"message","role":"user","content":"run"},
                {"type":"function_call","name":"exec","arguments":"{\"cmd\":\"pwd\"}"},
                {"type":"function_call_output","call_id":"c1","output":"file_b"}
            ]
        }));
        assert_ne!(fp_tool_a, fp_tool_b);

        // 4) R5 P2-5: 同 call_id 的 tool_search_output 仅变 tools 数组必须生成不同指纹
        let fp_tso_a = mk(serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"type":"message","role":"user","content":"find tool"},
                {"type":"tool_search_output","call_id":"ts-1","execution":"server","tools":[{"type":"function","name":"alpha"}]}
            ]
        }));
        let fp_tso_b = mk(serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"type":"message","role":"user","content":"find tool"},
                {"type":"tool_search_output","call_id":"ts-1","execution":"server","tools":[{"type":"function","name":"beta"}]}
            ]
        }));
        assert_ne!(fp_tso_a, fp_tso_b);

        // 5) R5 P2-5: developer 消息在对话中的相对位置不同必须生成不同指纹
        let fp_dev_pos_a = mk(serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"type":"message","role":"developer","content":"policy A"},
                {"type":"message","role":"user","content":"hello"},
                {"type":"message","role":"assistant","content":"hi"}
            ]
        }));
        let fp_dev_pos_b = mk(serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"type":"message","role":"user","content":"hello"},
                {"type":"message","role":"developer","content":"policy A"},
                {"type":"message","role":"assistant","content":"hi"}
            ]
        }));
        assert_ne!(fp_dev_pos_a, fp_dev_pos_b);
    }

    #[tokio::test]
    async fn native_local_capacity_switches_account_without_penalizing_saturated_account() {
        struct LocalCapProvider {
            seen_accounts: parking_lot::Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl Provider for LocalCapProvider {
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
                unreachable!()
            }
            fn native_responses(&self) -> bool {
                true
            }
            async fn chat_native(
                &self,
                req: NativeRequest,
                ctx: &CallCtx,
            ) -> Result<NativeStream, UpstreamError> {
                let mut seen = self.seen_accounts.lock();
                seen.push(ctx.account.account_id.clone());
                if ctx.account.account_id == "cx-cap-0" {
                    return Err(UpstreamError::new(
                        UpstreamErrorKind::Overloaded,
                        "ws pool cap reached",
                    )
                    .local_capacity()
                    .with_delivery(gw_core::error::RequestDelivery::NotSubmitted));
                }
                let completed = serde_json::json!({
                    "type": "response.completed",
                    "response": {"id": "resp-cap-ok", "model": req.model, "output": []}
                });
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(NativeItem::ResponseHeaders(vec![])),
                    Ok(NativeItem::Frame(bytes::Bytes::from(format!(
                        "event: response.completed\ndata: {completed}\n\n"
                    )))),
                ])))
            }
            async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
                Ok(account.clone())
            }
        }

        let provider = Arc::new(LocalCapProvider {
            seen_accounts: parking_lot::Mutex::new(Vec::new()),
        });
        let accounts: Vec<Arc<Account>> = (0..2)
            .map(|i| {
                Arc::new(Account {
                    account_id: format!("cx-cap-{i}"),
                    provider: "codex".into(),
                    max_concurrency: 2,
                    disabled: false,
                    created_at: 0,
                    extra: [("access_token".into(), serde_json::json!("tok-fresh"))]
                        .into_iter()
                        .collect(),
                })
            })
            .collect();
        let st = Arc::new(WorkerState {
            instance: 0,
            egress_desc: String::new(),
            group: "default".into(),
            provider: provider.clone(),
            breaker: None,
            third_party: ThirdPartySlot::none(),
            extra_write_prefix: None,
            third_party_policy: Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy::default())),
            control_routes_enabled: true,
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
            group_views: Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
            _client: reqwest::Client::new(),
        });

        let resp = native_entry(
            st.clone(),
            hdr_for_native(&[("session-id", "sess-cap")]),
            bytes::Bytes::from(r#"{"model":"gpt-test","stream":false,"input":"hi"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "本地饱和应直接切到第二个可用号成功");
        let seen = provider.seen_accounts.lock().clone();
        assert_eq!(seen, vec!["cx-cap-0", "cx-cap-1"], "不得在饱和号上退避重试，必须立即切换");
        let snap = st.scheduler.status_snapshot();
        let cap0 = snap.iter().find(|r| r.account_id == "cx-cap-0").unwrap();
        assert!(!cap0.disabled && cap0.failure_count == 0, "饱和号不应被扣健康分");
    }

    #[test]
    fn explicit_refusal_reason_ignores_safety_buffering_and_catches_refusal_blocks() {
        // safety_buffering / user_risk 绝不误判为拒答
        let sb_only = gw_core::provider::NativeDiagnostics {
            sb_engaged: 2,
            is_user_risk: true,
            observed_terminal: true,
            ..Default::default()
        };
        let ok_resp = serde_json::json!({
            "id": "r1",
            "output": [{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}]
        });
        assert_eq!(explicit_refusal_reason(Some(&sb_only), Some(&ok_resp), None), None);

        // 明确 refusal content block 必须识别
        let refusal_resp = serde_json::json!({
            "id": "r2",
            "output": [{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"I cannot assist"}]}]
        });
        assert_eq!(
            explicit_refusal_reason(Some(&sb_only), Some(&refusal_resp), None).as_deref(),
            Some("I cannot assist")
        );

        // incomplete_details.reason == content_filter 必须识别
        let cf_resp = serde_json::json!({
            "id": "r3",
            "incomplete_details": {"reason": "content_filter"},
            "output": []
        });
        assert_eq!(
            explicit_refusal_reason(None, Some(&cf_resp), None).as_deref(),
            Some("content_filter")
        );
    }

    /// 回归(R5 P2-6): 非流式响应收到显式拒答事件/诊断后遇到传输断连或缺失 response.completed，
    /// 仍须在 `native_terminal_error` 路径记入拒答记忆（单次），且保留原传输错误返回。
    #[tokio::test]
    async fn native_nonstream_refusal_followed_by_disconnect_records_refusal_once() {
        struct RefusalThenDropProvider {
            seen_accounts: parking_lot::Mutex<Vec<String>>,
        }
        #[async_trait::async_trait]
        impl Provider for RefusalThenDropProvider {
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
                unreachable!()
            }
            fn native_responses(&self) -> bool {
                true
            }
            async fn chat_native(
                &self,
                _req: NativeRequest,
                ctx: &CallCtx,
            ) -> Result<NativeStream, UpstreamError> {
                self.seen_accounts.lock().push(ctx.account.account_id.clone());
                let items = vec![
                    Ok(NativeItem::ResponseHeaders(vec![])),
                    sse(
                        "response.refusal.done",
                        serde_json::json!({
                            "type": "response.refusal.done",
                            "refusal": "disallowed request"
                        }),
                    ),
                    Err(UpstreamError::new(
                        UpstreamErrorKind::Network,
                        "connection reset before completed",
                    )),
                ];
                Ok(Box::pin(futures::stream::iter(items)))
            }
            fn take_native_diagnostics(
                &self,
                _req: &NativeRequest,
                _account: &Account,
            ) -> Option<gw_core::provider::NativeDiagnostics> {
                Some(gw_core::provider::NativeDiagnostics {
                    observed_terminal: true,
                    refusal_reason: Some("disallowed request".into()),
                    ..Default::default()
                })
            }
            async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
                Ok(account.clone())
            }
        }

        let _serial = super::gates::refusal_guard::TEST_SERIAL
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev_cfg = super::gates::refusal_guard::current();
        let enforce_cfg = gw_core::config::refusal_guard::RefusalGuardConfig {
            mode: gw_core::config::refusal_guard::RefusalGuardMode::Enforce,
            retries: 0,
            ttl_secs: 600,
            ..Default::default()
        };
        super::gates::refusal_guard::set_config(&enforce_cfg).unwrap();

        let provider = Arc::new(RefusalThenDropProvider {
            seen_accounts: parking_lot::Mutex::new(Vec::new()),
        });
        let accounts: Vec<Arc<Account>> = (0..2)
            .map(|i| {
                Arc::new(Account {
                    account_id: format!("cx-rdrop-{i}"),
                    provider: "codex".into(),
                    max_concurrency: 2,
                    disabled: false,
                    created_at: 0,
                    extra: [("access_token".into(), serde_json::json!("tok-fresh"))]
                        .into_iter()
                        .collect(),
                })
            })
            .collect();
        let st = Arc::new(WorkerState {
            instance: 0,
            egress_desc: String::new(),
            group: "default".into(),
            provider: provider.clone(),
            breaker: None,
            third_party: ThirdPartySlot::none(),
            extra_write_prefix: None,
            third_party_policy: Arc::new(parking_lot::RwLock::new(ThirdPartyPolicy::default())),
            control_routes_enabled: true,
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
            group_views: Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
            _client: reqwest::Client::new(),
        });

        let payload = bytes::Bytes::from(
            r#"{"model":"gpt-rdrop-test","stream":false,"input":[{"type":"message","role":"user","content":"unique-refusal-disconnect-prompt-r5"}]}"#,
        );
        // 第 1 次：显式拒答后遇网络断开 -> 返回 502 原始传输错误，但拒答记忆必须已记下 1 次
        let r1 = native_entry(st.clone(), hdr_for_native(&[("session-id", "s-rd1")]), payload.clone()).await;
        assert_eq!(r1.status(), StatusCode::BAD_GATEWAY);
        // 第 2 次（retries=0）：命中拒答记忆直接本地回 400，不再触碰任何上游号
        let r2 = native_entry(st, hdr_for_native(&[("session-id", "s-rd2")]), payload).await;
        assert_eq!(r2.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            provider.seen_accounts.lock().len(),
            1,
            "拒答后遇断连仍须记入拒答记忆，重发不得继续打上游"
        );

        let _ = super::gates::refusal_guard::set_config(&prev_cfg);
    }
}
