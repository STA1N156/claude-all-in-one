//! 请求入口策略(编排层):在**选号之前**对一条请求做处置 —— 本地直答、拦截、改写。
//!
//! 与上游无关的「要不要把这条请求放给号」都在这里;各上游自己的处理在各自的包里,
//! 调度在 `worker/scheduler.rs`。这些模块带进程级热应用状态(全局配置、计数表),
//! 所以放在 gw-app 而不是 gw-core(gw-core 只放无状态的通用件;配置类型在
//! `gw_core::config::{automode, batch_guard}`)。
//!
//! 入口顺序(见 `worker::handle_chat`):分组头校验 → [`automode`] 分类器直答 →
//! [`batch_guard`] 批量任务(模板)→ [`user_guard`] 按终端用户的批量检测 →
//! [`request_screen`] 逐条筛查 → [`conv_refusal`] 会话级拒答拦截(不看模型)→
//! [`refusal_guard`] 拒答记忆(本地拒答 / 钉号)→ 选号。
//! 拒答记忆、拒答暂停、会话级拦截的记账与拒答证据留存([`refusal_evidence`])都在请求日志收口
//! ([`refusal_guard_record`])。
//! 批量类拦截的文案与事件编号统一走 [`guard_notice`](下游据此记警告次数)。

pub mod automode;
pub mod batch_guard;
pub mod conv_refusal;
pub mod account_refusal;
pub mod guard_notice;
pub mod refusal_evidence;
pub mod refusal_guard;
pub mod request_screen;
pub mod user_guard;

// ───────── 闸门:命中即在选号前回 400(记请求日志,不落到任何号上) ─────────

use super::*;

/// 自算状态码的错误(入站校验失败、选号失败)→ wire-aware 响应体。
///
/// Anthropic 分支与手写 `json!({"type":"error", ...})` **完全等价**:
/// `error_type_for_status` 就是那些字面量的来源(400→invalid_request_error、
/// 500→api_error),换成它是为了让两种线缆共用同一张状态码→类型表,而不是各写一份。
/// 批量任务拦截闸门。放行返回 `None`;enforce 下命中返回已构造好的 400。
///
/// 为什么是 400:下游 new-api 默认对 401 自动禁用渠道、对 401–407/5xx 换渠道重试;400 两样
/// 都不触发 —— 既不会因为拦一个脚本把整条渠道下线,也不会被重试放大成多倍流量。
///
/// 带终端用户(`x-gw-end-user`)的请求按 (客户 key, 终端用户) 分开计数,不跨用户聚合;
/// 不带的保持老口径(按模板全局计数)。拦截文案带 `[GW-GUARD:template:<episode>]`。
pub(super) fn batch_guard_gate(
    st: &Arc<WorkerState>,
    req: &ChatRequest,
    client_key: &str,
    wire: Wire,
    started_at: std::time::Instant,
) -> Option<axum::response::Response> {
    let scope = guard_notice::Scope::of(client_key, &req.end_user);
    let batch_guard::Verdict::Batch { block, reason, head, count, newly_flagged, start_ms, remaining } =
        batch_guard::check(&req.body, scope, std::time::Instant::now())
    else {
        return None;
    };
    if newly_flagged {
        tracing::warn!(
            model = %req.model, reason = ?reason, count, enforce = block, head = %head,
            client_key = %client_key, end_user = %req.end_user,
            "批量任务拦截:判定一个提示词模板为批量任务"
        );
    }
    if !block {
        return None;
    }
    let rule = guard_notice::Rule::Template;
    let episode = guard_notice::episode_id(client_key, &req.end_user, rule, start_ms);
    let message = guard_notice::block_message(rule, &episode, remaining);
    Some(local_reject(st, req, client_key, wire, started_at, rule.log_kind(), &message))
}

/// 按终端用户的批量检测闸门(单轮量 / 新会话速率 / 拒答暂停,见 [`user_guard`])。
/// 不带终端用户的请求直接放行(老口径不变)。observe 只在判定那一刻打 warn。
///
/// 为什么是 400:同 [`batch_guard_gate`]。
pub(super) fn user_guard_gate(
    st: &Arc<WorkerState>,
    req: &ChatRequest,
    client_key: &str,
    wire: Wire,
    started_at: std::time::Instant,
) -> Option<axum::response::Response> {
    let scope = guard_notice::Scope::of(client_key, &req.end_user)?;
    let hits = user_guard::check(scope, user_guard::Shape::of(&req.body), std::time::Instant::now());
    for h in hits.iter().filter(|h| h.newly) {
        tracing::warn!(
            rule = h.rule.as_str(), client_key = %client_key, end_user = %req.end_user, count = h.count,
            enforce = h.block, episode = %h.episode, model = %req.model,
            "按用户批量检测:判定为批量调用{}", if h.block { ",暂停该类请求" } else { "(observe,放行)" }
        );
    }
    let hit = hits.into_iter().find(|h| h.block)?;
    let message = guard_notice::block_message(hit.rule, &hit.episode, hit.remaining);
    Some(local_reject(st, req, client_key, wire, started_at, hit.rule.log_kind(), &message))
}

/// 本地拦截的统一收尾:记请求日志(没有账号 —— 这条请求没有落到任何号上)+ 回 400。
fn local_reject(
    st: &Arc<WorkerState>,
    req: &ChatRequest,
    client_key: &str,
    wire: Wire,
    started_at: std::time::Instant,
    log_kind: &str,
    message: &str,
) -> axum::response::Response {
    let elapsed = started_at.elapsed().as_millis() as i64;
    spawn_request_log_blocking(
        st,
        req.clone(),
        None,
        client_key.to_string(),
        req.stream,
        false,
        Some(400),
        Some(log_kind.to_string()),
        Some(elapsed),
        None,
        None,
        ResponseLog::Error(serde_json::json!({"type":"error","error":{
            "type": error_type_for_status(StatusCode::BAD_REQUEST), "message": message}})),
    );
    error_response(wire, StatusCode::BAD_REQUEST, message)
}

/// 号池熔断闸门。熔断中(enforce)回 503 + 说明。
///
/// 为什么是 503:下游 new-api 对 5xx 换渠道重试,客户流量会转去别的渠道;400 不会换渠道,
/// 客户就只能干等。503 也不在 new-api 自动禁用渠道的状态码里(那是 401),恢复后无需人工启用渠道。
///
/// **不写请求日志**,只在内存计数(`/health` 的 `pool_breaker.blocked_total`):请求日志只留
/// 最新 2000 行,熔断后全量 503 加上 new-api 的重试几分钟就能把它冲满,而查「是哪个负载在封号」
/// 靠的正是熔断**之前**那批日志(审查 11-09)。
pub(super) fn pool_breaker_gate(wire: Wire) -> Option<axum::response::Response> {
    let message = super::pool_breaker::blocking_message()?;
    Some(error_response(wire, StatusCode::SERVICE_UNAVAILABLE, &message))
}

/// 逐条筛查闸门(探针 / 超大输入)。只筛带客户 key 的请求;observe 只记日志不拦。
pub(super) fn request_screen_gate(
    st: &Arc<WorkerState>,
    req: &ChatRequest,
    client_key: &str,
    wire: Wire,
    started_at: std::time::Instant,
) -> Option<axum::response::Response> {
    if client_key.is_empty() {
        return None;
    }
    let request_screen::Verdict::Hit { rule, block, est_tokens } =
        request_screen::check(&req.body, &gw_core::text_tokens::count_tokens)
    else {
        return None;
    };
    tracing::warn!(
        model = %req.model, rule = ?rule, enforce = block, est_tokens,
        max_tokens = ?req.body.get("max_tokens"),
        "逐条筛查:命中{}", if block { ",已拒绝" } else { "(observe,放行)" }
    );
    if !block {
        return None;
    }
    Some(local_reject(st, req, client_key, wire, started_at, rule.log_kind(), rule.message()))
}

// ───────── 会话级拒答拦截:同一会话被拒够次数,换什么模型都本地回拒答 ─────────

/// 会话级拒答拦截闸门(选号之前,见 [`conv_refusal`])。enforce 命中返回本地拒答;observe 只打日志。
///
/// 为什么是 400:与上游拒答本身同码,下游 new-api 对 400 既不换渠道重试、也不自动禁用渠道。
pub(super) fn conv_refusal_gate(
    st: &Arc<WorkerState>,
    req: &ChatRequest,
    client_key: &str,
    wire: Wire,
    started_at: std::time::Instant,
) -> Option<axum::response::Response> {
    let conv_refusal::Verdict::Block { strikes, remaining_secs, enforce } =
        conv_refusal::check(client_key, &req.end_user, &req.body, std::time::Instant::now())
    else {
        return None;
    };
    tracing::warn!(
        model = %req.model, strikes, remaining_secs, enforce, end_user = %req.end_user,
        "会话级拒答拦截:该会话已被拒答 {strikes} 次,{}", if enforce { "本地回拒答(任何模型)" } else { "本应本地回拒答(observe,放行)" }
    );
    if !enforce {
        return None;
    }
    let message = conv_refusal::reject_message(strikes, remaining_secs);
    Some(local_reject(st, req, client_key, wire, started_at, conv_refusal::LOG_KIND, &message))
}

// ───────── 拒答记忆:被上游拒答过的同一条请求,重发钉回原号、超次数本地回拒答 ─────────

/// 本次请求被拒答记忆钉在哪个号上(enforce 下才有)。
#[derive(Debug, Clone)]
pub(super) struct RefusalPin {
    pub account_id: String,
    pub strikes: u32,
    /// 上次的拒答原文:钉的号用不了时拿它本地回拒答。
    pub message: String,
}

/// 拒答记忆闸门(选号之前)。`Ok(None)` 照常选号;`Ok(Some(pin))` 只许用 `pin.account_id`;
/// `Err(resp)` 已构造好的本地拒答(装箱:响应体比放行结果大得多)。observe 只记日志,永远 `Ok(None)`。
pub(super) fn refusal_guard_gate(
    st: &Arc<WorkerState>,
    req: &ChatRequest,
    client_key: &str,
    wire: Wire,
    started_at: std::time::Instant,
) -> Result<Option<RefusalPin>, Box<axum::response::Response>> {
    match refusal_guard::check(&req.model, &req.body, std::time::Instant::now()) {
        refusal_guard::Verdict::Pass => Ok(None),
        refusal_guard::Verdict::Pin { account_id, strikes, message, enforce } => {
            tracing::warn!(
                model = %req.model, account = %account_id, strikes, enforce,
                "拒答记忆:同一条请求被拒答过,{}", if enforce { "钉回原号" } else { "本应钉回原号(observe,照常选号)" }
            );
            Ok(enforce.then_some(RefusalPin { account_id, strikes, message }))
        }
        refusal_guard::Verdict::Block { strikes, message, enforce } => {
            tracing::warn!(
                model = %req.model, strikes, enforce,
                "拒答记忆:同一条请求已被拒答 {strikes} 次,{}", if enforce { "本地回拒答" } else { "本应本地回拒答(observe,放行)" }
            );
            if !enforce {
                return Ok(None);
            }
            Err(Box::new(refusal_repeat_response(st, req, client_key, wire, started_at, &message, strikes)))
        }
    }
}

/// 拒答记忆的本地拒答:400 + 上游原文 + 网关说明,记请求日志(没有落到任何号上)。
///
/// 为什么是 400:与上游拒答本身同码(`UpstreamErrorKind::ContentFiltered` → 400),下游
/// new-api 对 400 既不换渠道重试、也不自动禁用渠道。
pub(super) fn refusal_repeat_response(
    st: &Arc<WorkerState>,
    req: &ChatRequest,
    client_key: &str,
    wire: Wire,
    started_at: std::time::Instant,
    upstream_message: &str,
    strikes: u32,
) -> axum::response::Response {
    let message = refusal_guard::reject_message(upstream_message, strikes);
    local_reject(st, req, client_key, wire, started_at, refusal_guard::LOG_KIND_REPEAT, &message)
}

/// 拒答记忆与拒答暂停的记账。请求收尾有两个收口,**两处都调**,且都在「库降级就跳过落库」之前
/// (库挂了记账照常):
/// - 请求日志收口 [`spawn_request_log_blocking`] —— 流式收尾、首包前失败、选号失败、本地拦截;
/// - 非流式收尾(`response.rs` 折叠完直接落库,不经过上面那个函数)。
///
/// 拒答 = `error_kind` 是 ContentFiltered:零产出拒答(失败),以及答到一半被分类器拦下
/// (`stop_reason=refusal`,成功收尾但打同一个标记)。后者以前记成「拿到了回复」,会把同一条
/// 请求的拒答记录清掉、拒答暂停也数不到它(2026-11-20 修)。
///
/// `client_message` = 客户收到的错误文案(拒答时就是上游类别 + 说明),本地拒答沿用它。
pub(super) fn refusal_guard_record(
    scheduler: &super::AccountScheduler,
    req: &ChatRequest,
    client_key: &str,
    account: Option<&Account>,
    success: bool,
    error_kind: Option<&str>,
    client_message: Option<&str>,
) {
    // 已知局限(审查 12-06 第 4 轮):若验签失败出现在**已开流之后**,这里要等流收尾才记账,
    // 客户端抢在收尾前重发同会话会漏拦一次。Kiro 的验签失败是 HTTP 400、发生在开流之前
    // (gw-kiro chat.rs `signature_rejection`),实际走的是首包前路径,不受影响。
    // 伪造签名(2026-12-06 用户定「假签名直接报错、拦截会话」):只拦会话 + 留证据,
    // 不算号的拒答(号没问题)、不进拒答风暴/拒答记忆(那两样是按拒答设计的)。
    if error_kind == Some(super::request_log::SIGNATURE_INVALID_KIND) {
        let account_id = account.map(|a| a.account_id.as_str()).unwrap_or("");
        let strikes = conv_refusal::on_forged(client_key, &req.end_user, &req.model, &req.body, std::time::Instant::now());
        tracing::warn!(model = %req.model, account = %account_id, end_user = %req.end_user, strikes = ?strikes, "伪造思考签名:拦截该会话(一次即拦)");
        save_refusal_evidence(req, client_key, account_id, client_message, true);
        return;
    }
    let refused = error_kind == Some(CONTENT_FILTERED_KIND);
    if refused {
        record_refusal_storm(req, client_key);
        record_refusal_conv(req, client_key, account, client_message);
        if let Some(acc) = account {
            record_refusal_account(scheduler, &acc.account_id, &req.model);
        }
    }
    let outcome = match (refused, account) {
        (true, Some(acc)) => {
            refusal_guard::Outcome::Refused { account_id: &acc.account_id, message: client_message }
        }
        (false, _) if success => refusal_guard::Outcome::Answered,
        _ => refusal_guard::Outcome::Other,
    };
    let change = refusal_guard::on_outcome(&req.model, &req.body, outcome, std::time::Instant::now());
    match change {
        Some(refusal_guard::RecordChange::Struck { account_id, strikes }) => {
            tracing::warn!(model = %req.model, account = %account_id, strikes, "拒答记忆:记下一次拒答");
        }
        Some(refusal_guard::RecordChange::Cleared { account_id, strikes }) => {
            tracing::info!(model = %req.model, account = %account_id, strikes, "拒答记忆:重发拿到回复,清除记录");
        }
        None => {}
    }
}

/// 会话级拦截记账 + 拒答证据留存(见 [`conv_refusal`] / [`refusal_evidence`];只 Kiro worker)。
fn record_refusal_conv(req: &ChatRequest, client_key: &str, account: Option<&Account>, client_message: Option<&str>) {
    let account_id = account.map(|a| a.account_id.as_str()).unwrap_or("");
    if let Some(strikes) =
        conv_refusal::on_refused(client_key, &req.end_user, &req.model, &req.body, std::time::Instant::now())
    {
        tracing::warn!(
            model = %req.model, account = %account_id, strikes, end_user = %req.end_user,
            "会话级拒答拦截:该会话又被上游拒答一次"
        );
    }
    save_refusal_evidence(req, client_key, account_id, client_message, false);
}

/// 拒答 / 伪造签名的报文留证(进「拦截审核」面板)。
fn save_refusal_evidence(
    req: &ChatRequest,
    client_key: &str,
    account_id: &str,
    client_message: Option<&str>,
    forged_signature: bool,
) {
    refusal_evidence::save(
        refusal_evidence::Meta {
            model: &req.model,
            account_id,
            end_user: &req.end_user,
            client_key,
            client_message,
            forged_signature,
        },
        &req.body,
    );
}

/// 号级拒答统计:一段时间内被拒太多次 → 冷却这个号(见 [`account_refusal`])。
fn record_refusal_account(scheduler: &super::AccountScheduler, account_id: &str, model: &str) {
    match account_refusal::on_refused(account_id, std::time::Instant::now()) {
        Some(account_refusal::Outcome::Trip { count, cooldown, enforce }) => {
            let cooled = enforce && scheduler.cool_for_refusals(account_id, cooldown);
            tracing::warn!(
                account = %account_id, model = %model, count, cooldown_secs = cooldown.as_secs(), enforce, cooled,
                "号级拒答冷却:该号短时间内被上游拒答次数过多,{}",
                if cooled { "已冷却" } else if enforce { "号已不在役,未改动" } else { "本应冷却(observe,放行)" }
            );
        }
        Some(account_refusal::Outcome::Counted { count }) => {
            tracing::info!(account = %account_id, model = %model, count, "号级拒答统计:记一次");
        }
        None => {}
    }
}

/// 拒答暂停计数(按终端用户,见 [`user_guard`])。不带终端用户的请求不计。
fn record_refusal_storm(req: &ChatRequest, client_key: &str) {
    let Some(scope) = guard_notice::Scope::of(client_key, &req.end_user) else {
        return;
    };
    if let Some(h) = user_guard::record_refusal(scope, std::time::Instant::now()) {
        tracing::warn!(
            rule = h.rule.as_str(), client_key = %client_key, end_user = %req.end_user, count = h.count,
            enforce = h.block, episode = %h.episode, model = %req.model,
            "按用户检测:短时间内多次被拒答,{}", if h.block { "暂停该用户全部请求" } else { "本应暂停该用户全部请求(observe,放行)" }
        );
    }
}
