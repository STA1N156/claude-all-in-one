//! 单号人工运维动作(2026-12-01):用重置卡、单号对话测试。
//!
//! 两个都是**人工点击**触发的写/发包动作,与 `/quota`、`/probe` 同走 `quota_sem`
//! (控制面对上游的并发压力边界只有这一处),失败**不计**入与真实流量共用的失败池。

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use futures::StreamExt;
use gw_core::provider::{CallCtx, ChatRequest, NativeItem, NativeRequest, StreamItem};

use super::errors::admin_error_response;
use super::{quota_has_headroom, quota_to_json, WorkerState};

/// 对话测试总时长上限(含首字等待)。推理模型首字可能要几十秒。
const TEST_CHAT_TIMEOUT: Duration = Duration::from_secs(120);
/// 回显给面板的最大字符数。
const TEST_CHAT_MAX_CHARS: usize = 8000;
/// 非原生通道(Anthropic 形态)的输出 token 上限。
const TEST_CHAT_MAX_TOKENS: u64 = 1024;
/// 单条测试消息的长度上限(字符):人工测试用不着长文,防止误贴大段内容。
const TEST_CHAT_MAX_PROMPT_CHARS: usize = 20_000;

fn not_found(id: &str) -> axum::response::Response {
    (StatusCode::NOT_FOUND, Json(serde_json::json!({"ok": false, "account_id": id}))).into_response()
}

fn busy(id: &str) -> axum::response::Response {
    (StatusCode::SERVICE_UNAVAILABLE, Json(serde_json::json!({"ok": false, "account_id": id})))
        .into_response()
}

fn bad_request(msg: &str) -> axum::response::Response {
    (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": {"message": msg}}))).into_response()
}

/// `POST /accounts/{id}/reset-credit` —— 用掉该号的**一张**重置卡(Codex)。
///
/// ⚠️ 不可逆的写操作:只由 admin 面板二次确认后的人工点击触发,绝不进任何轮询路径。
/// 成功后**强制回读**额度:额度已恢复就立刻解除「周额度满」的运行时停用,不用等下一轮轮询。
pub(super) async fn reset_credit_account(
    State(st): State<Arc<WorkerState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Option<Json<serde_json::Value>>,
) -> axum::response::Response {
    // 幂等键必须由面板给:同一次人工确认的所有重试复用它,上游才能对重复提交回
    // already_redeemed 而不是再扣一张(Kimi 审查 H1)。缺了就拒,绝不在这里自己生成。
    let redeem_request_id = body
        .as_ref()
        .and_then(|Json(v)| v.get("redeem_request_id"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if !gw_codex_free_redeem_id_ok(&redeem_request_id) {
        return bad_request("缺少或非法的 redeem_request_id(8~128 位字母、数字、- 或 _)");
    }
    if st.scheduler.account(&id).is_none() {
        return not_found(&id);
    }
    // 同一个号同时只允许一笔用卡在途(多标签页同一瞬间各生成一个键的兜底,Kimi 四审)。
    let Some(_slot) = AccountSlot::try_take(reset_busy(), &id) else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": {"message": "该号已有一笔用卡请求在进行,等它出结果再操作"}})),
        )
            .into_response();
    };
    if !st.provider.reset_credit_supported() {
        return bad_request(&format!("provider {} 不支持重置卡", st.provider.family()));
    }
    let Ok(_permit) = st.quota_sem.clone().acquire_owned().await else { return busy(&id) };
    let Some(account) = st.scheduler.account(&id) else { return not_found(&id) };
    if let Some(resp) = super::control::reject_disabled_codex_manual_op(&st, &account) {
        return resp;
    }
    let account = match st.ensure_credentialed(account).await {
        Ok(a) => a,
        Err(e) => return admin_error_response(&e),
    };
    invalidate_worker_quota(&st, &id);
    let consumed = st.provider.consume_reset_credit(&account, &redeem_request_id).await;
    invalidate_worker_quota(&st, &id);
    let outcome = match consumed {
        Ok(o) => o,
        // 上游拒绝按原文透出;不计失败池(与 chat 可用性无关)。
        Err(e) => return admin_error_response(&e),
    };
    // 回读一次:provider 用卡后已真打 wham/usage 写好新快照。回读失败不算用卡失败。
    let started = Instant::now();
    let epoch = quota_epoch(&id);
    let quota = match st.try_fetch_quota(&id).await {
        Ok(q) => {
            if !matches!(st.provider.family(), "google-plan" | "kilo") && q.as_ref().is_some_and(quota_has_headroom) {
                st.scheduler.lift_quota_window(&id, started);
            }
            store_worker_quota_if_current(&st, &id, epoch, q.clone());
            q
        }
        Err(e) => {
            tracing::warn!(account = %id, "重置卡已调用但回读额度失败: {e}");
            None
        }
    };
    Json(serde_json::json!({
        "ok": true,
        "account_id": id,
        "redeem_request_id": redeem_request_id,
        "code": outcome.code,
        "windows_reset": outcome.windows_reset,
        "quota": quota_to_json(quota),
    }))
    .into_response()
}

/// worker 配额缓存(`quota_cache`)的每号代际。用重置卡时递增;后台刷新 / 手动验活
/// 在开始时记下代际,写缓存时(持 `quota_cache` 锁)比对,变了就不写 —— 用卡前已在途的
/// 旧刷新晚到也盖不掉用卡后的新快照(Kimi 复审 Medium-2)。锁序 quota_cache → 本表。
fn quota_epochs() -> &'static Mutex<std::collections::HashMap<String, u64>> {
    static EPOCHS: OnceLock<Mutex<std::collections::HashMap<String, u64>>> = OnceLock::new();
    EPOCHS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// 该号 worker 配额缓存的当前代际。
pub(super) fn quota_epoch(account_id: &str) -> u64 {
    quota_epochs().lock().unwrap_or_else(|p| p.into_inner()).get(account_id).copied().unwrap_or(0)
}

/// 代际没变才写 worker 配额缓存(比对与写入同在 `quota_cache` 锁内)。返回是否写入。
pub(super) fn store_worker_quota_if_current(
    st: &WorkerState,
    account_id: &str,
    epoch: u64,
    value: Option<gw_core::provider::AccountQuota>,
) -> bool {
    let mut cache = st.quota_cache.lock();
    if quota_epoch(account_id) != epoch {
        return false;
    }
    cache.insert(account_id.to_string(), (value, Instant::now()));
    true
}

/// 作废该号的 worker 配额缓存:同一临界区内递增代际并删缓存。
pub(super) fn invalidate_worker_quota(st: &WorkerState, account_id: &str) {
    let mut cache = st.quota_cache.lock();
    *quota_epochs().lock().unwrap_or_else(|p| p.into_inner()).entry(account_id.to_string()).or_insert(0) += 1;
    cache.remove(account_id);
}

/// 幂等键形状(与 gw-codex `valid_redeem_request_id` 同口径;gw-app 不依赖 provider crate
/// 的内部函数,所以在这里重复一份最小判定)。
fn gw_codex_free_redeem_id_ok(id: &str) -> bool {
    (8..=128).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 正在做对话测试的号。同一个号同时只允许一条(Kimi 审查 M1):`quota_sem` 是 worker
/// 全局的 3 个许可,挡不住多开标签页对同一个号并发发测试。
fn test_chat_busy() -> &'static Mutex<HashSet<String>> {
    static BUSY: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    BUSY.get_or_init(|| Mutex::new(HashSet::new()))
}

/// 正在用卡的号(同号互斥)。
fn reset_busy() -> &'static Mutex<HashSet<String>> {
    static BUSY: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    BUSY.get_or_init(|| Mutex::new(HashSet::new()))
}

/// 同号占位;Drop 时释放(含超时被取消、客户端断开的情形)。
struct AccountSlot {
    set: &'static Mutex<HashSet<String>>,
    id: String,
}

impl AccountSlot {
    fn try_take(set: &'static Mutex<HashSet<String>>, id: &str) -> Option<Self> {
        let mut busy = set.lock().unwrap_or_else(|p| p.into_inner());
        busy.insert(id.to_string()).then(|| Self { set, id: id.to_string() })
    }
}

impl Drop for AccountSlot {
    fn drop(&mut self) {
        self.set.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.id);
    }
}

/// 对话测试请求体。
#[derive(Debug, serde::Deserialize)]
pub(super) struct TestChatBody {
    model: String,
    prompt: String,
}

/// 对话测试结果(面板直接展示)。
#[derive(Debug, Default, Clone, serde::Serialize)]
struct TestChatResult {
    ok: bool,
    account_id: String,
    model: String,
    text: String,
    /// 回显是否因超过 [`TEST_CHAT_MAX_CHARS`] 被截断。
    truncated: bool,
    ttfb_ms: Option<u64>,
    elapsed_ms: u64,
    input_tokens: u64,
    output_tokens: u64,
    stage: Option<&'static str>,
    error_kind: Option<String>,
    error: Option<String>,
}

/// 收集到的流结果。
#[derive(Default)]
struct Collected {
    text: String,
    truncated: bool,
    first_at: Option<Instant>,
    input_tokens: u64,
    output_tokens: u64,
    error: Option<(String, String)>,
}

impl Collected {
    fn push(&mut self, piece: &str) {
        if piece.is_empty() {
            return;
        }
        self.first_at.get_or_insert_with(Instant::now);
        let room = TEST_CHAT_MAX_CHARS.saturating_sub(self.text.chars().count());
        if room == 0 {
            self.truncated = true;
            return;
        }
        let taken: String = piece.chars().take(room).collect();
        if taken.chars().count() < piece.chars().count() {
            self.truncated = true;
        }
        self.text.push_str(&taken);
    }
}

/// `POST /accounts/{id}/test-chat` —— 钉住该号发一条人工测试消息,**走 caio 自己的上游通道**
/// (同号同出口、报文与身份规整和真实流量一致),不是直连上游接口。
///
/// - codex(原生 Responses 通道):构造最小 Responses 请求交给 `chat_native`;
/// - 其它 provider:Anthropic 形态交给 `chat`。
///
/// 护栏:同一个号同时只允许一条(冲突回 409);与 `/probe` 同走 `quota_sem` 与 RPM 定频闸门
/// (达限如实报、绝不硬发);从排队到收完流整段受 [`TEST_CHAT_TIMEOUT`] 约束;
/// **不上报账号健康**、不记客户计费;日志只记号/模型/耗时,不记内容。
/// 注意它**不占**该号的 `max_concurrency` 许可:人工测试与生产流量可能短暂并行一条。
pub(super) async fn test_chat_account(
    State(st): State<Arc<WorkerState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(body): Json<TestChatBody>,
) -> axum::response::Response {
    let model = body.model.trim().to_string();
    if model.is_empty() {
        return bad_request("model 不能为空");
    }
    if body.prompt.trim().is_empty() {
        return bad_request("prompt 不能为空");
    }
    if body.prompt.chars().count() > TEST_CHAT_MAX_PROMPT_CHARS {
        return bad_request("prompt 过长(上限 20000 字符)");
    }
    let Some(account) = st.scheduler.account(&id) else {
        return not_found(&id);
    };
    if super::control::is_agy_disabled_fresh(&st, &account) {
        return bad_request("AGY channel is disabled or has no AGY credentials");
    }
    let Some(_slot) = AccountSlot::try_take(test_chat_busy(), &id) else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": {"message": "该号已有一条对话测试在进行,等它结束再发"}})),
        )
            .into_response();
    };
    let started = Instant::now();
    let base = TestChatResult { account_id: id.clone(), model: model.clone(), ..Default::default() };
    // 排队、凭据、建流、收流整段一个总时限(Kimi 审查 M2):超时即 drop 整个 future,
    // 许可与占位随之释放,不会在后台继续打上游。
    let mut result = match tokio::time::timeout(
        TEST_CHAT_TIMEOUT,
        run_test_chat(&st, &id, &model, &body.prompt, started, base.clone()),
    )
    .await
    {
        Ok(TestChatOutcome::Done(r)) => r,
        Ok(TestChatOutcome::NotFound) => return not_found(&id),
        Ok(TestChatOutcome::AgyDisabled) => {
            return bad_request("AGY channel is disabled or has no AGY credentials")
        }
        Err(_) => TestChatResult {
            stage: Some("timeout"),
            error_kind: Some("Timeout".into()),
            error: Some(format!("测试 {}s 未完成(含排队与建连)", TEST_CHAT_TIMEOUT.as_secs())),
            ..base
        },
    };
    result.elapsed_ms = started.elapsed().as_millis() as u64;
    tracing::info!(
        account = %id, model = %model, ok = result.ok,
        elapsed_ms = result.elapsed_ms, ttfb_ms = ?result.ttfb_ms, stage = ?result.stage,
        "后台单号对话测试"
    );
    Json(result).into_response()
}

enum TestChatOutcome {
    Done(TestChatResult),
    NotFound,
    AgyDisabled,
}

/// 对话测试主体。`NotFound` = 账号在排队期间被移出本 worker；`AgyDisabled` = 排队期间 AGY 通道被关闭。
async fn run_test_chat(
    st: &Arc<WorkerState>,
    id: &str,
    model: &str,
    prompt: &str,
    started: Instant,
    mut result: TestChatResult,
) -> TestChatOutcome {
    let Ok(_permit) = st.quota_sem.clone().acquire_owned().await else {
        result.stage = Some("busy");
        result.error = Some("worker 控制面繁忙".into());
        return TestChatOutcome::Done(result);
    };
    let Some(account) = st.scheduler.account(id) else {
        return TestChatOutcome::NotFound;
    };
    if super::control::is_agy_disabled_fresh(st, &account) {
        return TestChatOutcome::AgyDisabled;
    }
    if matches!(st.provider.family(), "codex" | "kilo")
        && (account.disabled || st.scheduler.is_codex_invalid_refresh_token_latched(&account.account_id))
    {
        let label = if st.provider.family() == "kilo" {
            "Kilo"
        } else {
            "Codex"
        };
        result.stage = Some("disabled");
        result.error_kind = Some("AccountDisabled".into());
        result.error = Some(if account.disabled {
            format!("{label} 账号当前已禁用或因代理冲突隔离，禁止发起真实上游测试")
        } else {
            format!("{label} 账号 refresh_token 已永久失效且尚未更换凭据，禁止发起真实上游测试")
        });
        return TestChatOutcome::Done(result);
    }
    if let Some(breaker) = &st.breaker {
        if let Some(msg) = breaker.blocking_message() {
            result.stage = Some("pool_breaker");
            result.error_kind = Some("PoolBreaker".into());
            result.error = Some(msg);
            return TestChatOutcome::Done(result);
        }
    }
    if !st.provider.account_routable(&account) {
        result.stage = Some("guard_blocked");
        result.error_kind = Some("GuardBlocked".into());
        result.error = Some("该账号当前处于协议守卫隔离或不可路由状态，禁止发起真实上游测试".into());
        return TestChatOutcome::Done(result);
    }
    if !st.provider.account_supports_model(&account, model) {
        result.stage = Some("unsupported_model");
        result.error_kind = Some("ModelNotAvailable".into());
        result.error = Some(format!("该账号不支持模型 {model}（未报名或已下架）"));
        return TestChatOutcome::Done(result);
    }
    let account = match st.ensure_credentialed(account).await {
        Ok(a) => a,
        Err(e) => return TestChatOutcome::Done(failed(result, "credential", &e)),
    };
    let account = st.ensure_profile_arn(account).await;
    if !st.scheduler.note_manual_upstream_call(&account.account_id) {
        result.stage = Some("rpm_limited");
        result.error = Some("该号已达有效 RPM 上限(含暖机),测试未发出".into());
        return TestChatOutcome::Done(result);
    }
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let ctx = CallCtx {
        account: account.clone(),
        session_id: format!("test-{tag}"),
        cache_key: format!("test-{tag}"),
    };
    let collected = if st.provider.native_responses() {
        run_native(st, &ctx, model, prompt, &tag).await
    } else {
        run_chat(st, &ctx, model, prompt).await
    };
    let collected = match collected {
        Ok(c) => c,
        Err(e) => return TestChatOutcome::Done(failed(result, "connect", &e)),
    };
    result.ttfb_ms = collected.first_at.map(|t| t.duration_since(started).as_millis() as u64);
    result.input_tokens = collected.input_tokens;
    result.output_tokens = collected.output_tokens;
    result.truncated = collected.truncated;
    result.text = collected.text;
    match collected.error {
        Some((kind, msg)) => {
            result.stage = Some("stream");
            result.error_kind = Some(kind);
            result.error = Some(msg);
        }
        // 正常结束却一个字都没有:明确标成空回复,别只显示一个「失败」(Kimi 审查 L2)。
        None if result.text.trim().is_empty() => {
            result.stage = Some("stream");
            result.error_kind = Some("EmptyResponse".into());
            result.error = Some("上游正常结束但没有返回任何文本".into());
        }
        None => result.ok = true,
    }
    TestChatOutcome::Done(result)
}

fn failed(mut r: TestChatResult, stage: &'static str, e: &gw_core::error::UpstreamError) -> TestChatResult {
    r.stage = Some(stage);
    r.error_kind = Some(format!("{:?}", e.kind));
    r.error = Some(e.message.clone());
    r
}

/// 最小 Responses 请求体:单条 user 消息。其余字段(instructions、推理档、工具、
/// 键序、身份头)全部交给 provider 按真实 Codex 客户端规整,不在这里另起一套。
fn test_responses_body(model: &str, prompt: &str) -> String {
    serde_json::json!({
        "model": model,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": prompt}],
        }],
        "stream": true,
        "store": false,
    })
    .to_string()
}

async fn run_native(
    st: &WorkerState,
    ctx: &CallCtx,
    model: &str,
    prompt: &str,
    tag: &str,
) -> Result<Collected, gw_core::error::UpstreamError> {
    let mut req = NativeRequest::from_responses_body(test_responses_body(model, prompt), Vec::new())
        .map_err(|e| gw_core::error::UpstreamError::bad_request(format!("测试请求构造失败: {e}")))?;
    req.request_id = format!("test-{tag}");
    let req_for_drain = req.clone();
    let mut stream = match st.provider.chat_native(req, ctx).await {
        Ok(s) => s,
        Err(e) => {
            let _ = st.provider.render_native_upstream_payload(&req_for_drain, &ctx.account);
            let _ = st.provider.take_native_diagnostics(&req_for_drain, &ctx.account);
            super::flush_provider_guard_block_notifications(st);
            return Err(e);
        }
    };
    let mut out = Collected::default();
    // 读到 EOF 为止(总时限由外层兜):completed 帧之后 provider 还要收尾并产出 Usage,
    // 在终态帧处提前停读会丢用量、跳过会话正常收尾(Kimi 审查 M3)。
    while let Some(item) = stream.next().await {
        match item {
            Err(e) => {
                out.error = Some((format!("{:?}", e.kind), e.message.clone()));
                break;
            }
            Ok(NativeItem::Usage(u)) => {
                out.input_tokens = u.input_tokens;
                out.output_tokens = u.output_tokens;
            }
            Ok(NativeItem::ResponseHeaders(_)) => {}
            Ok(NativeItem::Frame(frame)) => {
                collect_responses_frame(&frame, &mut out);
            }
        }
    }
    drop(stream);
    // 回收测试请求留在 provider 内存中的 rendered_payload / diagnostics，并转发任何静默守卫告警
    let _ = st.provider.render_native_upstream_payload(&req_for_drain, &ctx.account);
    let _ = st.provider.take_native_diagnostics(&req_for_drain, &ctx.account);
    super::flush_provider_guard_block_notifications(st);
    Ok(out)
}

/// 从一帧 SSE 里抽文本增量与终态。返回 `true` = 已到终态(completed/incomplete/failed/error)。
fn collect_responses_frame(frame: &[u8], out: &mut Collected) -> bool {
    let Ok(text) = std::str::from_utf8(frame) else { return false };
    let mut done = false;
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(data.trim_start()) else { continue };
        match v.get("type").and_then(|t| t.as_str()) {
            Some("response.output_text.delta") => {
                if let Some(d) = v.get("delta").and_then(|d| d.as_str()) {
                    out.push(d);
                }
            }
            Some("response.completed" | "response.incomplete") => done = true,
            Some("response.failed" | "error") => {
                let msg = v
                    .pointer("/response/error/message")
                    .or_else(|| v.pointer("/error/message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("上游返回失败")
                    .to_string();
                out.error = Some(("Upstream".into(), msg));
                done = true;
            }
            _ => {}
        }
    }
    done
}

/// Anthropic 形态的一条 SSE:文本增量收进来;`error` 事件记错并返回 `true`(停读)。
/// 有的通道(如 dario)把 2xx 之后的上游 error 原样作为 SSE 透传,不转成 Err(Kimi 审查 M4)。
fn collect_anthropic_event(event: &str, data: &serde_json::Value, out: &mut Collected) -> bool {
    let is_error = event == "error" || data.get("type").and_then(|t| t.as_str()) == Some("error");
    if is_error {
        let kind = data.pointer("/error/type").and_then(|t| t.as_str()).unwrap_or("error");
        let msg = data
            .pointer("/error/message")
            .and_then(|m| m.as_str())
            .unwrap_or("上游返回 error 事件");
        out.error = Some((kind.to_string(), msg.to_string()));
        return true;
    }
    if let Some(t) = data.get("delta").and_then(|d| d.get("text")).and_then(|t| t.as_str()) {
        out.push(t);
    }
    false
}

async fn run_chat(
    st: &WorkerState,
    ctx: &CallCtx,
    model: &str,
    prompt: &str,
) -> Result<Collected, gw_core::error::UpstreamError> {
    let req = ChatRequest::from_anthropic_body(serde_json::json!({
        "model": model,
        "max_tokens": TEST_CHAT_MAX_TOKENS,
        "stream": true,
        "messages": [{"role": "user", "content": prompt}],
    }));
    let mut stream = st.provider.chat(req, ctx).await?;
    let mut out = Collected::default();
    while let Some(item) = stream.next().await {
        match item {
            Err(e) => {
                out.error = Some((format!("{:?}", e.kind), e.message.clone()));
                break;
            }
            Ok(StreamItem::Usage(u)) => {
                out.input_tokens = u.input_tokens;
                out.output_tokens = u.output_tokens;
            }
            Ok(StreamItem::UpstreamCut | StreamItem::UpstreamKeepAlive) => {}
            Ok(StreamItem::Sse(ev)) => {
                if collect_anthropic_event(&ev.event, &ev.data, &mut out) {
                    break;
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_body_is_minimal_user_message() {
        let v: serde_json::Value = serde_json::from_str(&test_responses_body("gpt-6.2-astra", "你好")).unwrap();
        assert_eq!(v["model"], "gpt-6.2-astra");
        assert_eq!(v["stream"], true);
        assert_eq!(v["input"][0]["role"], "user");
        assert_eq!(v["input"][0]["content"][0]["text"], "你好");
        assert!(v.get("instructions").is_none(), "instructions 交给 provider 按真 Codex 规整");
        let req = NativeRequest::from_responses_body(test_responses_body("m", "x"), Vec::new()).unwrap();
        assert_eq!((req.model.as_str(), req.stream), ("m", true));
    }

    #[test]
    fn responses_frames_collect_text_and_stop_at_terminal() {
        let mut out = Collected::default();
        let f1 = b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Hel\"}\n\n";
        let f2 = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"lo\"}\n\n";
        let f3 = b"data: {\"type\":\"response.completed\",\"response\":{}}\n\n";
        assert!(!collect_responses_frame(f1, &mut out));
        assert!(!collect_responses_frame(f2, &mut out));
        assert!(collect_responses_frame(f3, &mut out));
        assert_eq!(out.text, "Hello");
        assert!(out.first_at.is_some() && out.error.is_none());

        let mut bad = Collected::default();
        let f = b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"boom\"}}}\n\n";
        assert!(collect_responses_frame(f, &mut bad));
        assert_eq!(bad.error.unwrap().1, "boom");
    }

    #[test]
    fn anthropic_error_event_is_recorded_and_stops() {
        let mut out = Collected::default();
        let delta = serde_json::json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"部分"}});
        assert!(!collect_anthropic_event("content_block_delta", &delta, &mut out));
        let err = serde_json::json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}});
        assert!(collect_anthropic_event("error", &err, &mut out));
        assert_eq!(out.text, "部分");
        assert_eq!(out.error, Some(("overloaded_error".to_string(), "busy".to_string())));
        // 只看 data.type 也要认出来
        let mut out2 = Collected::default();
        assert!(collect_anthropic_event("", &serde_json::json!({"type":"error"}), &mut out2));
        assert!(out2.error.is_some());
    }

    #[test]
    fn account_slot_is_exclusive_per_account_and_released_on_drop() {
        let a = AccountSlot::try_take(test_chat_busy(), "acct-slot-a").expect("first take");
        assert!(AccountSlot::try_take(test_chat_busy(), "acct-slot-a").is_none(), "同号第二条被拒");
        assert!(AccountSlot::try_take(test_chat_busy(), "acct-slot-b").is_some(), "别的号不受影响");
        assert!(AccountSlot::try_take(reset_busy(), "acct-slot-a").is_some(), "用卡与测试互不占位");
        drop(a);
        assert!(AccountSlot::try_take(test_chat_busy(), "acct-slot-a").is_some(), "释放后可再发");
    }

    #[test]
    fn redeem_id_shape_matches_codex_rule() {
        assert!(gw_codex_free_redeem_id_ok("0f8c3b9e-6a1d-4c2e-9b7a-123456789abc"));
        assert!(!gw_codex_free_redeem_id_ok(""));
        assert!(!gw_codex_free_redeem_id_ok("bad id 123"));
    }

    #[test]
    fn worker_quota_epoch_bumps_per_account() {
        let before = quota_epoch("epoch-acct");
        *quota_epochs().lock().unwrap().entry("epoch-acct".into()).or_insert(0) += 1;
        assert_eq!(quota_epoch("epoch-acct"), before + 1);
        assert_eq!(quota_epoch("epoch-other"), 0);
    }

    #[test]
    fn collected_text_is_capped() {
        let mut out = Collected::default();
        out.push(&"字".repeat(TEST_CHAT_MAX_CHARS - 1));
        out.push("ab");
        assert_eq!(out.text.chars().count(), TEST_CHAT_MAX_CHARS);
        assert!(out.truncated);
        out.push("c");
        assert_eq!(out.text.chars().count(), TEST_CHAT_MAX_CHARS);
    }
}
