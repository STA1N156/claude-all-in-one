//! 请求主链路:Anthropic / OpenAI 入口 → 入口策略 → 选号 → 调 provider(换号重试、过载退避)。

use super::*;

/// 换号重试上限:按错误类别分档。
///
/// 良性冷却类错误(RateLimited/QuotaExhausted)自限流(命中即进冷却 → 后续请求的
/// `eligible_ids` 直接跳过该号、不再重复打上游)且不传播毒性,故解绑紧上限、允许沿
/// **优先级阶梯**下探到组内所有号(cap=total):高优先级层全限流/额度耗尽时,请求自动
/// 落到低优先级兜底池,而不是把限流错误抛回客户端。
///
/// 其余可换号错误(TokenInvalid/ServerError/Network/Other)仍守 `general_cap`(默认
/// max_switch_attempts=2)—— 2026-06 大面积封号雪崩正是这类「毒请求/高频重试」逐个打爆
/// 全池,绝不放开。(EmptyResponse/TemporarilyBlocked/BadRequest 更早被
/// `worth_switching_account()=false` 命中首个号即止,根本进不来这里。)
pub(super) fn switch_cap(kind: UpstreamErrorKind, total: usize, general_cap: usize) -> usize {
    if matches!(
        kind,
        UpstreamErrorKind::RateLimited
            | UpstreamErrorKind::QuotaExhausted
            // ModelNotAvailable 同属良性(不禁号/不传播毒性):需沿组内遍历到有该模型的号,
            // 且每失败一次即把该 (号,模型) 标记不可用、下一跳自动跳过,不会重复打同一个号。
            | UpstreamErrorKind::ModelNotAvailable
    ) {
        total.max(1)
    } else {
        general_cap
    }
}

/// 本请求里网络失败过的号:换号重试时不再选它。
///
/// 网络失败(出口代理断了、连不上上游)换个号就能好,同号重试只会再等一遍超时;而亲和键仍指着
/// 坏号,不排除就会两次机会都落在它身上(2026-12-22:每条请求等 10~30 秒后 502)。
/// 只管 `Network`:其它错误(5xx 等)保持在 `switch_cap` 内可同号重试的口径(审查 M3)。
struct NetTried {
    enabled: bool,
    /// 最近一次网络失败的时刻。
    last_failed: Option<std::time::Instant>,
    ids: std::collections::HashSet<String>,
}

impl NetTried {
    fn new(enabled: bool) -> Self {
        Self { enabled, last_failed: None, ids: std::collections::HashSet::new() }
    }

    fn excludes(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    fn note(&mut self, kind: UpstreamErrorKind, id: &str) {
        if self.enabled && kind == UpstreamErrorKind::Network {
            self.ids.insert(id.to_owned());
            self.last_failed = Some(std::time::Instant::now());
        }
    }

    /// 等号的截止时刻:原预算从请求开始算,坏号上的一次超时就能把它耗光;换号后从失败时刻
    /// 重新给一份,否则好号只是忙也会立刻报忙。总时限仍由 `RETRY_DEADLINE` 收口。
    fn wait_deadline(
        &self,
        original: Option<std::time::Instant>,
        budget: std::time::Duration,
    ) -> Option<std::time::Instant> {
        self.last_failed.filter(|_| !self.ids.is_empty()).map(|t| t + budget).or(original)
    }

    /// 选号失败是不是因为排除得一个不剩:是就清空名单并**关掉**排除(每个请求至多退一次,
    /// 之后靠换号上限收口,不会来回打转),返回 true 让调用方重新选号。
    /// 号都在忙(并发 / RPM 满)不算:那是有别的号可用,只是要等。
    fn fall_back(&mut self, e: &scheduler::AcquireError) -> bool {
        use scheduler::AcquireError as A;
        if self.ids.is_empty() || !matches!(e, A::NoModelSupport | A::AllDisabled | A::GroupEmpty) {
            return false;
        }
        self.ids.clear();
        self.enabled = false;
        true
    }
}

/// 解析 router 透传的**分组名**头。
///
/// - 头缺席 → `Ok(None)`:worker 用全量账号池(未分组请求 / 旧 router 滚动升级期间),
///   行为与本次重构之前逐字节相同。
/// - 头存在但为空 → `Err`:**必须拒绝而不是当成缺席**。当成缺席等于把一个本该受成员集
///   限制的请求以全量权限放行,且没有任何痕迹。头是内网自产的,畸形只可能是版本不匹配
///   或被篡改,两种情况都该硬失败。
pub(super) fn parse_group_header(headers: &HeaderMap) -> Result<Option<String>, String> {
    let Some(raw) = headers.get(crate::GROUP_HEADER) else {
        return Ok(None);
    };
    let name = raw.to_str().map_err(|_| "分组头含非 ASCII 字符".to_string())?.trim();
    if name.is_empty() {
        return Err("分组头为空".into());
    }
    Ok(Some(name.to_string()))
}

/// 该 provider 的 worker 是否赋予最优控制调度能力:只给标定过计价模型的上游(kiro;
/// 2026-12-11 起 agy,见 `cost_index::CostModel`),且未被环境变量急停。
pub(super) fn cost_index_allowed(provider: &dyn Provider) -> bool {
    provider.cost_index_capable() && cost_index_env_enabled()
}

/// 本 worker 是否允许最优控制调度器(环境变量急停开关)。`KIRO_COST_INDEX` 取
/// `0/false/off/no`(大小写不敏感)即关闭;不设或其它值 = 允许(真正生效还看设置)。
pub(super) fn cost_index_env_enabled() -> bool {
    !matches!(
        std::env::var("KIRO_COST_INDEX")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// 会话亲和键**按分组分命名空间**。
///
/// 必须这么做的原因:scheduler 的亲和表是全 worker 共用、按会话键索引的,而会话键由
/// **请求内容**派生(`Provider::affinity_key`),不含分组。两组若共用一个条目:某个正常
/// 客户的会话若钉在只属于正常组的号上,一个键名碰撞的低价请求会因该号不是自己组的成员
/// 而把它判为不合格 → 落进 `select_id` 的"primary 不可用 → 改选并当场转正、永不迁回"
/// 分支 → **永久改写正常客户的钉扎**,上游前缀缓存冷启动。分了命名空间,低价流量就只能
/// 动自己那一份条目。组名与会话键都不含 NUL,用 NUL 分隔。
///
/// `client` 非空时**再按客户 key 分一层**,见 `Provider::affinity_scoped_by_client`。
pub(super) fn group_scoped_affinity_key(
    group: Option<&str>,
    client: Option<&str>,
    key: Option<String>,
) -> Option<String> {
    let key = key?;
    let scoped = match client.filter(|c| !c.is_empty()) {
        Some(c) => format!("{c}\u{0}{key}"),
        None => key,
    };
    Some(match group {
        Some(g) => format!("{g}\u{0}{scoped}"),
        None => scoped,
    })
}

/// Dario 的身份与会话分开处理。
pub(super) fn dario_affinity_key(
    group: Option<&str>,
    client_key: &str,
    key: Option<String>,
) -> String {
    let scope = if client_key.is_empty() {
        uuid::Uuid::new_v4().simple().to_string()
    } else {
        gw_core::routing::client_namespace(client_key, None)
    };
    let key = key.unwrap_or_else(|| format!("dario-request-{}", uuid::Uuid::new_v4()));
    group_scoped_affinity_key(group, Some(&scope), Some(key)).unwrap()
}

fn retry_cap_reached(
    dario: bool,
    kind: UpstreamErrorKind,
    attempts: usize,
    total: usize,
    general_cap: usize,
) -> bool {
    // Dario 普通限速只会等原号，不消耗换号名额；仍受请求绝对截止约束。
    !(dario && kind == UpstreamErrorKind::RateLimited)
        && attempts >= switch_cap(kind, total, general_cap)
}


/// 一条消息的 `content` 是否为空。
///
/// 空的判定与 Anthropic 官方 API 对齐:空串、纯空白、空数组、以及**含有空 text 块**的数组
/// 都会被上游拒。注意最后一种——`[{"type":"text","text":""}]` 看起来"有内容",但上游同样拒收。
///
/// 非文本块(image / tool_use / tool_result / thinking …)不参与判空:一条只带图片、
/// 没有文字的消息是合法的。
/// 空 text 块判定:空串/纯空白/缺 text 字段(上游按块校验,不是按整条消息)。
pub(super) fn is_empty_text_block(b: &serde_json::Value) -> bool {
    b.get("type").and_then(|t| t.as_str()) == Some("text")
        && b.get("text")
            .and_then(|t| t.as_str())
            .is_none_or(|t| t.trim().is_empty())
}

/// 空内容占位符 —— **不能用纯空白**:2026-08-19 线上实测 Kiro 对纯空白 user content
/// 确定性 400 REQUEST_BODY_INVALID(assistant 纯空白则放行)。用可见的「(空)」,
/// 与 kiro converter 的 EMPTY_USER_CONTENT_PLACEHOLDER 同文,日志里一眼可辨。
pub(super) const EMPTY_MSG_PLACEHOLDER: &str = "(空)";
/// 仅 `google-plan` 通道使用的英文中性空内容占位符，避免在英文流中注入中文字符指纹；
/// 其余既有通道（kiro/agy/dario/codex/cursor）继续沿用原 `EMPTY_MSG_PLACEHOLDER`。
pub(super) const NEUTRAL_EMPTY_MSG_PLACEHOLDER: &str = ".";

/// 入站自愈:清掉 `messages` 里的空 content,而不是整条请求打回去。
///
/// 返回 `Ok(修复记录)` —— 空 Vec 表示报文本来就干净;`Err(人话)` 表示无法修复。
///
/// 为什么不再硬拒(2026-08-19):旧版在此 400 并点名下标(当时实测零假阳性),但空块的
/// 头号来源是**被掐断的流** —— 流在 text 块开头后零增量就断,Claude Code 会把带空
/// `{"type":"text","text":""}` 的 assistant 轮写进本地会话历史,之后该会话每个请求都被拦,
/// 永久变砖。自动修复让会话自愈;每条修复落 warn 日志,发垃圾的客户端照样看得见。
///
/// 修复动作(保序、不动消息条数 —— 会话亲和键与计费口径不漂移):
/// - content 数组里的空 text 块:删除,其余块原样保留;
/// - 整条 content 因此变空(或本来就是空串/null/缺字段):按角色选占位符顶替 ——
///   `google-plan` user 用英文中性「.」,其余既有通道(Kiro/AGY 等)保持原可见「(空)」,
///   assistant 用单空格(上游放行纯空白 assistant;不给模型塞可见文本);
/// - **例外仍拒**:最后一条当前轮 user 消息为空(不能替用户编造输入),报错点名下标。
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn sanitize_message_contents(body: &mut serde_json::Value) -> Result<Vec<String>, String> {
    sanitize_message_contents_for_provider(body, "kiro")
}

pub(super) fn sanitize_message_contents_for_provider(
    body: &mut serde_json::Value,
    provider_family: &str,
) -> Result<Vec<String>, String> {
    let Some(msgs) = body.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        // 缺 messages / 类型不对:交给下游既有路径处理,这里只管空 content 这一件事。
        return Ok(Vec::new());
    };
    let user_placeholder = if provider_family == "google-plan" {
        NEUTRAL_EMPTY_MSG_PLACEHOLDER
    } else {
        EMPTY_MSG_PLACEHOLDER
    };
    let mut repairs = Vec::new();
    let last = msgs.len().saturating_sub(1);
    for (i, m) in msgs.iter_mut().enumerate() {
        let role = m
            .get("role")
            .and_then(|r| r.as_str())
            .unwrap_or("?")
            .to_string();
        // 非对象消息本就不合法,留给下游/上游报错,这里不猜。
        let Some(obj) = m.as_object_mut() else {
            continue;
        };
        let whole_empty = match obj.get_mut("content") {
            None | Some(serde_json::Value::Null) => true,
            Some(serde_json::Value::String(s)) => s.trim().is_empty(),
            Some(serde_json::Value::Array(blocks)) => {
                let before = blocks.len();
                blocks.retain(|b| !is_empty_text_block(b));
                if blocks.len() != before {
                    repairs.push(format!(
                        "messages[{i}] (role={role}) 删除 {} 个空 text 块",
                        before - blocks.len()
                    ));
                }
                blocks.is_empty()
            }
            // 其余类型(数字/布尔/对象)本就不是合法 content,交给上游报错,这里不动。
            Some(_) => false,
        };
        if whole_empty {
            if i == last && role == "user" {
                return Err(format!(
                    "messages[{i}] (role=user) 的 content 为空且是当前轮,无法自动修复\
                     (不能替用户编造输入)。请填入非空内容。"
                ));
            }
            let placeholder = if role == "user" {
                user_placeholder
            } else {
                " "
            };
            obj.insert(
                "content".into(),
                serde_json::json!([{"type": "text", "text": placeholder}]),
            );
            repairs.push(format!(
                "messages[{i}] (role={role}) content 为空,已用占位符顶替"
            ));
        }
    }
    Ok(repairs)
}

/// 未挂 OpenAI 入口的 worker 对 `/v1/chat/completions`、`/v1/responses` 的明确拒绝
/// (哪些上游挂入口由 `Provider::openai_wire` 声明)。
pub(super) async fn unsupported_openai_endpoint() -> axum::response::Response {
    (
        StatusCode::NOT_FOUND,
        [(crate::ENDPOINT_UNAVAILABLE_HEADER, "1")],
        Json(serde_json::json!({"error":{"message":"当前入口不可用","type":"invalid_request_error"}})),
    ).into_response()
}

/// 未挂 Anthropic `/v1/messages` 入口的 worker（如纯原生 `/v1/responses` 的 `kilo`）的明确拒绝：
/// 零账号租约与零上游刷新，并返回 `x-gw-endpoint-unavailable: 1` 供 router 安全执行 capability_failover。
pub(super) async fn unsupported_anthropic_endpoint() -> axum::response::Response {
    (
        StatusCode::NOT_FOUND,
        [(crate::ENDPOINT_UNAVAILABLE_HEADER, "1")],
        Json(serde_json::json!({
            "type": "error",
            "error": {
                "type": "not_found_error",
                "message": "当前入口不可用",
            }
        })),
    )
        .into_response()
}

/// `POST /v1/messages` —— 原生 Anthropic 入口(全部非 cursor 流量走这条)。
pub(super) async fn messages(
    State(st): State<Arc<WorkerState>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    handle_chat(st, headers, body, Wire::Anthropic).await
}

/// `POST /v1/chat/completions` —— OpenAI ChatCompletions 入口(**仅 `openai_wire` 上游挂载**)。
///
/// 入站转成 Anthropic body 后走的就是 [`messages`] 那条链路,一个分支都不分:
/// 选号、会话亲和、租约、重试、计费、请求日志全部共用。
pub(super) async fn chat_completions(
    State(st): State<Arc<WorkerState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    openai_entry(st, headers, body, gw_core::openai::chat_req::convert_request).await
}

/// `POST /v1/responses` —— OpenAI Responses 入口(**仅 `openai_wire` 上游挂载**)。
pub(super) async fn responses(
    State(st): State<Arc<WorkerState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    if st.provider.native_responses() {
        return native_entry(st, headers, body).await;
    }
    openai_entry(st, headers, body, gw_core::openai::resp_req::convert_request).await
}

/// 两条 OpenAI 入口的共同前半段:解析 → 转换 → 交给 `handle_chat`。
///
/// **收 `Bytes` 而不是 `Json<Value>`**:后者的 extractor 在畸形 JSON 上直接返回 axum 的
/// 默认拒绝体(纯文本 / 非 OpenAI 形状),而那是在我方 handler 之前发生的,wire-aware
/// 的错误壳根本来不及套上 —— OpenAI SDK / NewAPI 按 `error` schema 解不出来
/// (对抗评审 Minimalist#4)。自己解就能保证**这条路径上每一个错误**都是 OpenAI 形状。
pub(super) async fn openai_entry(
    st: Arc<WorkerState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
    convert: fn(
        &serde_json::Value,
    ) -> Result<gw_core::openai::Converted, gw_core::openai::ConvertError>,
) -> axum::response::Response {
    let parsed: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return openai_convert_error(&gw_core::openai::ConvertError::new(format!(
                "无效 JSON: {e}"
            )))
        }
    };
    // 原始字节与 OpenAI 形状的解析树都不必陪整个请求(含流式响应)活着。
    drop(body);
    let converted = convert(&parsed);
    drop(parsed);
    match converted {
        Ok(c) => {
            // 静默降级留痕:客户端声明了我方没有的托管工具(web_search 等),
            // 我方丢掉后照常回答 —— 响应里几乎看不出来,不打日志就永远查不到。
            if !c.dropped_tools.is_empty() {
                tracing::warn!(
                    dropped = ?c.dropped_tools,
                    "OpenAI 入站请求声明了本通道不支持的托管工具,已丢弃(其余照常处理)"
                );
            }
            handle_chat(st, headers, c.body, c.wire).await
        }
        Err(e) => openai_convert_error(&e),
    }
}

/// 入站转换失败 → OpenAI 形状的 400。
///
/// **不占账号、不消耗配额**:与 `sanitize_message_contents` 同样的「在门口处理」思路,
/// 而且 `param` 会点名出问题的字段,客户端能直接定位。
pub(super) fn openai_convert_error(e: &gw_core::openai::ConvertError) -> axum::response::Response {
    tracing::debug!("OpenAI 入站请求非法,本地拒绝: {e}");
    (
        StatusCode::BAD_REQUEST,
        Json(gw_core::openai::openai_error_body(
            400,
            &e.message,
            e.param.as_deref(),
            None,
        )),
    )
        .into_response()
}

/// 检查嵌入式 3P 池在当前分组视图内是否至少存在一个可路由的已绑定且未配置禁用账号。
fn third_party_has_routable_account_in_view(
    tp: &WorkerState,
    view: Option<&scheduler::GroupView>,
) -> bool {
    tp.scheduler.accounts_snapshot().iter().any(|acc| {
        !acc.disabled
            && tp.provider.account_routable(acc.as_ref())
            && view.is_none_or(|v| v.contains(&acc.account_id))
    })
}

/// 本请求是否具备进入 AGY 嵌入式第三方 (`google-plan`) 双通道的资格：
/// 1. 严格仅限 Anthropic `/v1/messages` 线缆（OpenAI `/v1/chat/completions` & `/v1/responses` 仅走 AGY）；
/// 2. 宿主 worker 挂载了嵌入式 `third_party` 且全局热开关 `agy_third_party_enabled == true`；
/// 3. 模型属于 `gw_google_plan` 白名单（仅 `gemini-4-{hydrogen,neon,carbon}` 及其后缀）；
/// 4. 请求不含 Anthropic 服务端 `web_search` 工具（含 `web_search` 的请求留在 AGY/原生通道，避免被 3P 丢弃工具）；
/// 5. 当前分组视图内本组 3P 池至少有一个可路由的已绑定账号（无绑定号时完全走旧单通道路径，零副作用）。
pub(super) fn is_third_party_eligible(
    st: &WorkerState,
    wire: Wire,
    model: &str,
    body: &serde_json::Value,
    view: Option<&scheduler::GroupView>,
) -> bool {
    if !matches!(wire, Wire::Anthropic)
        || !st.third_party_policy.read().enabled
        || !gw_google_plan::models::is_model_supported(model)
        || crate::websearch::detect_web_search(body).is_some()
    {
        return false;
    }
    st.third_party_state()
        .is_some_and(|tp| third_party_has_routable_account_in_view(&tp, view))
}

pub(super) async fn handle_chat(
    st: Arc<WorkerState>,
    headers: HeaderMap,
    body: serde_json::Value,
    wire: Wire,
) -> axum::response::Response {
    let body_model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
    if is_third_party_eligible(&st, wire, body_model, &body, None) {
        // 潜在双通道请求：不在最外层一刀切挡死，待 handle_chat_inner 解析分组视图后再按本组
        // 是否真有可路由 3P 号决定进双通道，或在单通道入口补套外层 breaker.run 与 conv_refusal。
        return handle_chat_inner(st, headers, body, wire, false).await;
    }
    let Some(breaker) = st.breaker.clone() else {
        return handle_chat_inner(st, headers, body, wire, false).await;
    };
    match breaker
        .run(handle_chat_inner(st.clone(), headers, body, wire, true))
        .await
    {
        Ok(response) => response,
        Err(_) => error_response(
            wire,
            StatusCode::SERVICE_UNAVAILABLE,
            pool_breaker::CLIENT_BREAKER_MESSAGE,
        ),
    }
}

fn make_tenant_key(client_key: &str, end_user: &str) -> Option<String> {
    if !end_user.is_empty() {
        Some(format!("{client_key}\0{end_user}"))
    } else if !client_key.is_empty() {
        Some(client_key.to_string())
    } else {
        None
    }
}

fn should_gp_replay_backoff(kind: UpstreamErrorKind) -> bool {
    matches!(
        kind,
        UpstreamErrorKind::RateLimited
            | UpstreamErrorKind::ServerError
            | UpstreamErrorKind::Network
            | UpstreamErrorKind::Overloaded
            | UpstreamErrorKind::QuotaExhausted
    )
}

async fn sleep_google_plan_replay_backoff(
    lane_st: &WorkerState,
    deadline: std::time::Instant,
) {
    let cfg = lane_st.scheduler.google_plan_config();
    let (min_ms, max_ms) = cfg.normalized_replay_backoff_ms();
    if max_ms == 0 {
        return;
    }
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    if left.is_zero() {
        return;
    }
    let wait_ms = random_range_u64(min_ms, max_ms);
    if wait_ms > 0 {
        tracing::debug!(
            lane = lane_st.provider.family(),
            wait_ms,
            "3P 切号/跨轨重放前拟人随机退避"
        );
        tokio::time::sleep(std::time::Duration::from_millis(wait_ms).min(left)).await;
    }
}

/// 统一的流式收尾分发（单通道与双通道共用）：若请求声明 `web_search_20250305` 则走搜索执行回环，否则直接进入流式输出。
#[allow(clippy::too_many_arguments)]
async fn finish_chat_stream(
    lane_st: Arc<WorkerState>,
    lease: scheduler::AccountLease,
    stream: gw_core::provider::ChatStream,
    req: ChatRequest,
    client_key: &str,
    ctx: CallCtx,
    started_at: std::time::Instant,
    view: Option<scheduler::GroupView>,
    wire: Wire,
) -> axum::response::Response {
    // 原请求按值交给收尾(#5:流式首包后由后台准备日志摘要并释放请求树,不再另克隆一份)。
    if let Some(spec) = crate::websearch::detect_web_search(&req.body) {
        return finish_web_search_response(
            lane_st,
            lease,
            stream,
            req,
            client_key,
            ctx,
            spec,
            started_at,
            view,
            wire,
        )
        .await;
    }
    finish_response(lane_st, lease, stream, req, client_key, ctx, started_at, wire).await
}

/// 统一的首包前单次尝试失败记账（单通道与双通道共用）：
/// 1. 非连带失败上报调度器健康（按 `suspend_gen` / `cred_gen` / `at_gen` 过滤迟到回声）；
/// 2. 可选按 `cred_gen` 登记 `(account, model)` 不可用标记；
/// 3. `GuardBlocked` 记入运行态快照并加入本请求 `guard_skipped`。
#[allow(clippy::too_many_arguments)]
fn record_attempt_failure(
    lane_st: &WorkerState,
    account_id: &str,
    error: &UpstreamError,
    suspend_gen: u64,
    cred_gen: u64,
    at_gen: u64,
    model_for_unavail: Option<&str>,
    guard_skipped: &mut std::collections::HashSet<String>,
) {
    if !error.collateral_failure {
        lane_st.scheduler.report_upstream_failure_for_gens(
            account_id,
            error,
            suspend_gen,
            cred_gen,
            at_gen,
        );
    }
    if let Some(model) = model_for_unavail {
        lane_st
            .scheduler
            .note_model_unavailable_for_cred_gen(account_id, model, error, cred_gen);
    }
    if error.kind == UpstreamErrorKind::GuardBlocked {
        record_guard_blocked(lane_st, account_id, error);
        guard_skipped.insert(account_id.to_string());
    }
}

enum PreparedCallCtx {
    Ready(CallCtx),
    RefreshFailed(UpstreamError),
    LeaseAborted {
        tp_disabled_by_policy: bool,
        error: UpstreamError,
    },
}

/// 统一的选号后凭证准备（单通道与双通道共用）：
/// `ensure_credentialed_with_gens` → `ensure_profile_arn` → 策略/租约有效性复核 → 构造 `CallCtx`。
#[allow(clippy::too_many_arguments)]
async fn prepare_lease_call_ctx(
    lane_st: &Arc<WorkerState>,
    host_tp_policy: Option<&parking_lot::RwLock<ThirdPartyPolicy>>,
    lease: &mut scheduler::AccountLease,
    affinity_key: Option<&str>,
    cred_gen: &mut u64,
    at_gen: &mut u64,
    guard_skipped: &mut std::collections::HashSet<String>,
) -> PreparedCallCtx {
    let account_id = lease.account_id().to_string();
    let suspend_gen = lease.suspend_gen;
    let account = match lane_st
        .ensure_credentialed_with_gens(lease.account.clone(), *cred_gen, *at_gen)
        .await
    {
        Ok((a, new_cred_gen, new_at_gen)) => {
            *cred_gen = new_cred_gen;
            *at_gen = new_at_gen;
            lease.credential_gen = new_cred_gen;
            lease.at_gen = new_at_gen;
            a
        }
        Err(e) => {
            tracing::warn!(
                lane = lane_st.provider.family(),
                account = %account_id,
                kind = ?e.kind,
                "凭证刷新失败: {e}"
            );
            record_attempt_failure(
                lane_st,
                &account_id,
                &e,
                suspend_gen,
                *cred_gen,
                *at_gen,
                None,
                guard_skipped,
            );
            return PreparedCallCtx::RefreshFailed(e);
        }
    };
    let account = lane_st.ensure_profile_arn(account).await;
    let tp_disabled_by_policy = is_embedded_tp_disabled_by_policy(lane_st, host_tp_policy);
    if tp_disabled_by_policy
        || !lane_st
            .scheduler
            .is_lease_still_valid(&account.account_id, lease.credential_gen)
    {
        tracing::info!(
            lane = lane_st.provider.family(),
            account = %account_id,
            cred_gen = lease.credential_gen,
            tp_disabled_by_policy,
            "凭证刷新后账号已解绑、停用、变更配置或通道已关闭，中止旧租约"
        );
        let aborted = UpstreamError::new(
            UpstreamErrorKind::Other,
            "账号或通道已在刷新期间被停用、解绑或变更配置",
        )
        .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
        .as_collateral_failure();
        return PreparedCallCtx::LeaseAborted {
            tp_disabled_by_policy,
            error: aborted,
        };
    }
    let session_id = affinity_key.unwrap_or_default().to_string();
    PreparedCallCtx::Ready(CallCtx {
        account,
        cache_key: session_id.clone(),
        session_id,
    })
}

enum RejectionRetryPrep {
    Ready(CallCtx),
    RefreshFailed(UpstreamError),
    LeaseAborted {
        tp_disabled_by_policy: bool,
        error: UpstreamError,
    },
    RpmBlocked(CallCtx),
}

/// 统一的 401/403 TokenInvalid 同号刷新与二次调用准入准备（单通道与双通道共用）：
/// `refresh_after_rejection_with_gens` → 租约/策略校验 → `note_upstream_call_paced` → 节奏等待后二次租约校验。
#[allow(clippy::too_many_arguments)]
async fn prepare_rejection_retry_ctx(
    lane_st: &Arc<WorkerState>,
    host_tp_policy: Option<&parking_lot::RwLock<ThirdPartyPolicy>>,
    lease: &mut scheduler::AccountLease,
    prev_ctx: &CallCtx,
    affinity_key: Option<&str>,
    view: Option<&scheduler::GroupView>,
    retry_deadline: std::time::Instant,
    cred_gen: &mut u64,
    at_gen: &mut u64,
    guard_skipped: &mut std::collections::HashSet<String>,
) -> RejectionRetryPrep {
    let account_id = lease.account_id().to_string();
    let suspend_gen = lease.suspend_gen;
    let rejected = prev_ctx.account.extra_str("access_token").map(|s| s.to_string());
    let refreshed = match lane_st
        .refresh_after_rejection_with_gens(prev_ctx.account.clone(), rejected.as_deref(), *cred_gen)
        .await
    {
        Ok((refreshed, new_cred_gen, new_at_gen)) => {
            *cred_gen = new_cred_gen;
            *at_gen = new_at_gen;
            lease.credential_gen = new_cred_gen;
            lease.at_gen = new_at_gen;
            refreshed
        }
        Err(re) => {
            tracing::warn!(
                lane = lane_st.provider.family(),
                account = %account_id,
                kind = ?re.kind,
                "同号刷新失败: {re}"
            );
            record_attempt_failure(
                lane_st,
                &account_id,
                &re,
                suspend_gen,
                *cred_gen,
                *at_gen,
                None,
                guard_skipped,
            );
            return RejectionRetryPrep::RefreshFailed(re);
        }
    };
    let session_id = affinity_key.unwrap_or_default().to_string();
    let retry_ctx = CallCtx {
        account: refreshed,
        cache_key: session_id.clone(),
        session_id,
    };
    let check_aborted = |msg: &str| -> Option<RejectionRetryPrep> {
        let tp_disabled_by_policy = is_embedded_tp_disabled_by_policy(lane_st, host_tp_policy);
        if tp_disabled_by_policy
            || !lane_st
                .scheduler
                .is_lease_still_valid(&retry_ctx.account.account_id, *cred_gen)
        {
            tracing::info!(
                lane = lane_st.provider.family(),
                account = %account_id,
                tp_disabled_by_policy,
                "{msg}"
            );
            let aborted = UpstreamError::new(UpstreamErrorKind::Other, msg)
                .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
                .as_collateral_failure();
            Some(RejectionRetryPrep::LeaseAborted {
                tp_disabled_by_policy,
                error: aborted,
            })
        } else {
            None
        }
    };
    if let Some(aborted) = check_aborted("刷新后重试前账号已解绑、停用、变更配置或通道已关闭")
    {
        return aborted;
    }
    if !lane_st
        .scheduler
        .note_upstream_call_paced(
            &retry_ctx.account.account_id,
            view,
            Some(retry_deadline),
        )
        .await
    {
        tracing::info!(
            lane = lane_st.provider.family(),
            account = %account_id,
            "刷新后重试被 RPM/节奏准入拦住(含暖机),换号"
        );
        return RejectionRetryPrep::RpmBlocked(retry_ctx);
    }
    if let Some(aborted) =
        check_aborted("账号或通道已在节奏等待期间被停用、解绑或变更配置")
    {
        return aborted;
    }
    RejectionRetryPrep::Ready(retry_ctx)
}

async fn handle_chat_inner(
    st: Arc<WorkerState>,
    headers: HeaderMap,
    body: serde_json::Value,
    wire: Wire,
    outer_breaker_active: bool,
) -> axum::response::Response {
    // Dario provider 是 OAuth 订阅通道；在翻译、选号或凭据检查之前拒绝 Desktop 网关接入。
    // UA 来源只信 Router 白名单自产标记，body 判据必须看尚未改形的原始 system。
    if st.provider.family() == "claude-dario"
        && (headers
            .get(crate::DESKTOP_GATEWAY_HEADER)
            .is_some_and(|v| v == "1")
            || gw_core::clients::is_desktop_gateway_body(&body))
    {
        return error_response(
            wire,
            StatusCode::FORBIDDEN,
            "Claude Desktop 第三方网关请求不支持此订阅通道，请改用 Claude Code 或 API Key 通道",
        );
    }
    let mut req = ChatRequest::from_anthropic_body(body);
    if matches!(wire, Wire::Anthropic) && st.provider.family() == "claude-dario" {
        req.set_anthropic_beta(
            headers
                .get_all("anthropic-beta")
                .iter()
                .filter_map(|v| v.to_str().ok()),
        );
    }
    // 终端用户(下游 `x-gw-end-user`,已清洗;没带 = 空串):批量检测按它分开计数,请求日志 /
    // 用量按它落库。不进上游报文。
    req.end_user = crate::end_user_from_headers(&headers);
    // 请求日志(#③)采集:进入即计时。报文序列化(client/kiro)推迟到收尾的 blocking 任务里做,
    // 不在热路径(handler 入口)同步跑(审查 Skeptic#1)。
    let started_at = std::time::Instant::now();
    // 客户 key 归属:router 鉴权后经内网头透传(对外 Authorization 不到 worker)。
    let client_key = headers
        .get(crate::CLIENT_KEY_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    // 租户隔离命名空间（M8）：经 SHA-256 脱敏摘要后写入 ChatRequest.client_scope，
    // 供 GooglePlanProvider 的 CallSigCache 与会话指纹隔离，原始 client_key 绝不入缓存键或日志。
    req.client_scope = gw_core::routing::short_hash(&[
        "caio-client-v1",
        &serde_json::to_string(&(client_key.as_str(), Option::<&str>::None)).unwrap_or_default(),
    ]);
    // 入站空 content 自愈:断流会在 Claude Code 会话历史里留下空 text 块,硬拒会让该会话
    // 永久变砖(2026-08-19 起由 400 改为修复;旧实测依据:失败样本命中 8/173、成功样本
    // 0/400)。修复不打断请求、不占账号;无法修复(当前轮 user 为空)才拒,报错点名下标。
    match sanitize_message_contents_for_provider(&mut req.body, st.provider.family()) {
        Ok(repairs) if !repairs.is_empty() => {
            tracing::warn!(
                model = %req.model,
                client_key = %gates::refusal_evidence::key_log_tag(&client_key),
                ?repairs,
                "入站请求含空 content,已自动修复"
            );
        }
        Ok(_) => {}
        Err(msg) => {
            tracing::warn!(model = %req.model, client_key = %gates::refusal_evidence::key_log_tag(&client_key), "入站请求空 content 无法修复,拒绝: {msg}");
            return error_response(wire, StatusCode::BAD_REQUEST, &msg);
        }
    }
    // 客户 key 归属:router 鉴权后经内网头透传(对外 Authorization 不到 worker)。
    // 请求所属分组:头由 router 依据 key 的分组生成、经内网白名单转发(客户端伪造的
    // 同名头在白名单转发时被丢弃)。头缺席 = 未分组请求 → 全量池,与重构前逐字节相同。
    // 畸形头**拒绝而非忽略**:忽略等于把受限分组的请求当全量放行,静默提权。
    let group = match parse_group_header(&headers) {
        Ok(g) => g,
        Err(msg) => {
            tracing::error!("分组头非法,拒绝请求: {msg}");
            // `error.type` 必填,少了它严格校验的客户端解析不了(见 anthropic_error_type)。
            return error_response(wire, StatusCode::INTERNAL_SERVER_ERROR, &msg);
        }
    };
    // 组名 → 成员视图。**查不到的组给空视图**(→ GroupEmpty/503),绝不回落全量池:
    // 那等于让一个成员边还没同步过来的分组瞬间拿到全部账号。
    let view = group
        .as_deref()
        .map(|g| st.group_views.read().get(g).cloned().unwrap_or_default());
    if let Some(resp) = stdin_contamination_gate(&st, &req, &client_key, wire, started_at) {
        return resp;
    }
    // CC 自动模式的安全分类器(见 gates::automode):按热开关处理,默认 allow。
    //   allow:caio 本地按分类器语法直接放行(不占号、不走上游);
    //   haiku:改写模型(安全闸还在,只是便宜);off:原样走上游。
    // 位置:在**分组头校验之后、选号之前**。分组之后 —— allow 也要受「畸形分组头拒绝」
    // 约束,不能因为本地直答就绕过提权保护(2026-10-11 评审项,10-23 重建时丢失、10-27 补回);
    // 选号之前 —— haiku 要在 `account_supports_model` 过滤前改掉模型,否则选出来的号是按
    // 老模型挑的。只认 Anthropic 线缆:分类器是 CC 自己发的,OpenAI 入口不会有这种请求。
    // 改写前的原模型:改写后若这一组没有号能服务 haiku,必须退回原模型重选一次 —— 否则
    // 对外是 400「换模型」,而 CC 对分类器的任何非正常回答都按「拦截」处理。
    let mut automode_original_model: Option<String> = None;
    if matches!(wire, Wire::Anthropic) {
        match gates::automode::decide(&req.body) {
            gates::automode::Action::Pass => {}
            gates::automode::Action::Answer { kind } => {
                return gates::automode::answer::answer(&st, &req, &client_key, kind, started_at);
            }
            gates::automode::Action::Rewrite { model, kind } => {
                tracing::info!(
                    from = %req.model, to = %model, kind = %kind.as_str(),
                    "自动模式分类器:改写成便宜模型"
                );
                automode_original_model = Some(req.model.clone());
                // body 是权威源,两处必须一起改(见 ChatRequest 文档)。
                req.body["model"] = serde_json::json!(model);
                req.model = model;
            }
        }
    }
    let dual_lane_eligible =
        is_third_party_eligible(&st, wire, &req.model, &req.body, view.as_ref());
    // 号池熔断(见 worker::pool_breaker):短时间内多个号被封 / 掉 FREE → 整池暂停接单,
    // 等管理员手动恢复。放在自动模式分类器之后:分类器本地直答不占号、不碰上游,没必要拦
    // (CC 把分类器的任何异常回答都当「拦截」);其余一切选号之前都挡掉。
    // 双通道合格请求跳过外层预检，交由双通道分发器按各通道独立熔断器决策。
    if !dual_lane_eligible {
        if let Some(resp) = pool_breaker_gate(&st, wire) {
            return resp;
        }
    }
    // 批量任务拦截(见 gates::batch_guard):放在分类器之后(分类器本地直答的请求不计数)、
    // 选号之前(被拦的请求不占号、不碰上游)。两种线缆都看:批量脚本走 OpenAI 入口一样会封号。
    if let Some(resp) = batch_guard_gate(&st, &req, &client_key, wire, started_at) {
        return resp;
    }
    // 按终端用户的批量检测(见 gates::user_guard):单轮量 / 新会话速率 / 拒答暂停。只看带
    // `x-gw-end-user` 的请求;同在选号之前。拒答暂停命中后暂停该用户全部请求。
    if let Some(resp) = user_guard_gate(&st, &req, &client_key, wire, started_at) {
        return resp;
    }
    // 逐条筛查(见 gates::request_screen):测试探针 / 超大输入。同在选号之前,跟随
    // batch_guard_mode。10-14 上线、10-23 重建时丢失、10-28 补回。
    if let Some(resp) = request_screen_gate(&st, &req, &client_key, wire, started_at) {
        return resp;
    }
    // 会话级拒答拦截(见 gates::conv_refusal):同一会话被上游拒答够次数 → 任何模型都本地回拒答。
    // 拒答记忆按模型精确匹配、换模型就放行;11-29 有人换着模型重发被拒的会话,打掉 10 个企业号。
    // 双通道合格请求跳过宿主单轨预检，交由 handle_dual_lane_chat 按各通道独立命名空间与阈值拦截（P2-H7）。
    if !dual_lane_eligible {
        if let Some(resp) = conv_refusal_gate(&st, &req, &client_key, wire, started_at) {
            return resp;
        }
    }
    // 拒答记忆(见 gates::refusal_guard):同一条请求被上游分类器拒答过 → 超次数本地回拒答;
    // 没超就**只许用第一次被拒的那个号**(下面选号的过滤闭包),钉的号用不了也本地回拒答,
    // 绝不换号 —— 客户端原样重发 + 每次重新选号,正是一条违规内容打满整个池的原因。
    let refusal_pin = match refusal_guard_gate(&st, &req, &client_key, wire, started_at) {
        Ok(pin) => pin,
        Err(resp) => return *resp,
    };
    if dual_lane_eligible {
        if let Some(tp) = st.third_party_state() {
            return handle_dual_lane_chat(
                st,
                tp,
                req,
                wire,
                group,
                view,
                client_key,
                started_at,
                refusal_pin,
            )
            .await;
        }
    }
    if !outer_breaker_active {
        if let Some(breaker) = st.breaker.clone() {
            return match breaker
                .run(handle_single_lane_chat(
                    st,
                    headers,
                    req,
                    wire,
                    group,
                    view,
                    client_key,
                    started_at,
                    refusal_pin,
                    automode_original_model,
                ))
                .await
            {
                Ok(response) => response,
                Err(_) => error_response(
                    wire,
                    StatusCode::SERVICE_UNAVAILABLE,
                    pool_breaker::CLIENT_BREAKER_MESSAGE,
                ),
            };
        }
    }
    handle_single_lane_chat(
        st,
        headers,
        req,
        wire,
        group,
        view,
        client_key,
        started_at,
        refusal_pin,
        automode_original_model,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_single_lane_chat(
    st: Arc<WorkerState>,
    _headers: HeaderMap,
    mut req: ChatRequest,
    wire: Wire,
    group: Option<String>,
    view: Option<scheduler::GroupView>,
    client_key: String,
    started_at: std::time::Instant,
    refusal_pin: Option<gates::RefusalPin>,
    mut automode_original_model: Option<String>,
) -> axum::response::Response {
    // 会话亲和键 = provider 派生的 conversationId(Kiro)。None → 无亲和按负载选号。
    // cursor 还要再按客户 key 分一层 —— 不分就是跨客户串话,见 `affinity_scoped_by_client`。
    let client_scope = st.provider.affinity_scoped_by_client().then_some(client_key.as_str());
    let dario = st.provider.family() == "claude-dario";
    // 嵌入式/独立 3P 通道(google-plan)专属的换号语义(本请求排除已失败号、失败回显)只在本通道生效;
    // 其余号池保持 main 口径:tier_hold 可等同一高优号的节流窗口、单号组在 switch_cap 内同号重试(审查 M3)。
    let gp_lane = st.provider.family() == "google-plan";
    let affinity_key = if dario {
        Some(dario_affinity_key(
            group.as_deref(),
            &client_key,
            st.provider.affinity_key(&req),
        ))
    } else {
        group_scoped_affinity_key(
            group.as_deref(),
            client_scope,
            st.provider.affinity_key(&req),
        )
    };

    // 选号 + 发起 chat 的重试循环:token 失效(403/401)时刷新该号并对账号生命周期上报,
    // 换号重试;首包前的可重试错误最多走 total 个账号。committed(首包已出)后不重试。
    let total = st.scheduler.total().max(1);
    // 换号重试上限按错误类别分档(见 `switch_cap`):
    // - 良性冷却类(限速/额度耗尽):沿优先级阶梯下探到组内所有号(cap=total),落低优先级兜底池;
    // - 其余可换号错误:守 general_cap(默认 max_switch_attempts=2),防换号雪崩封号
    //   (2026-06 大面积封号根因正是让一个毒请求逐个打爆全池)。
    let general_cap = st.scheduler.max_switch_attempts().min(total).max(1);
    // Dario 的限流/额度类也不沿全组下探:一条请求最多触达 general_cap 个账号。
    let total = if dario { general_cap } else { total };
    // **请求级重试总时限**。限流类错误的 switch_cap 是 `total`(全组),配上「排队等冷却」
    // 后每轮取号还各有一份 queue_wait 预算 —— 两者相乘,一个一直撞 429 的请求理论上能
    // 循环好几分钟。而下游 yapi 是 **300s 无 event 即中止**,超了客户只会看到一个
    // 更难查的中断。故在此处硬封顶:到点就把当前错误返回,让客户拿到明确结果。
    const RETRY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);
    let retry_started = std::time::Instant::now();
    let retry_deadline = retry_started + RETRY_DEADLINE;
    // 最优控制调度器的选号提示。钉号键细到「会话 + 线程」(子代理各有各的热号);
    // 它只影响选号 —— `affinity_key` 照旧进 CallCtx,计费 / cache_sim / cursor 续聊不受影响。
    // 具备能力就传(两种算法下都据此维护热度表,切换算法时不会一波冷启动)。
    let pin_key = if st.scheduler.cost_index_capable() {
        group_scoped_affinity_key(group.as_deref(), client_scope, st.provider.thread_key(&req))
    } else {
        None
    };
    let tenant_key = make_tenant_key(&client_key, &req.end_user);
    let pick_hints = scheduler::PickHints {
        pin_key: pin_key.as_deref(),
        // 输入量粗估只在新算法生效时算(一次遍历正文;不含 tool_result/图片,偏低)。
        // 该线程有实测值时调度器取两者较大者 —— 真正起作用的场景(有热号可选)必有实测值。
        input_tokens_est: if st.scheduler.cost_index_active() {
            gw_core::text_tokens::count_request_tokens(&req.body)
        } else {
            0
        },
        // 等热号的预算从请求开始算,跨换号重试不叠加。
        ci_wait_deadline: Some(retry_started + st.scheduler.cost_index_max_wait()),
        preferred_os: None,
        tenant_key: tenant_key.as_deref(),
        disable_whole_pool_heal: false,
    };
    let mut attempts = 0;
    let mut touched_accounts = std::collections::HashSet::new();
    // 本轮选号是否有号因「此刻不可用」(所在子机离线/排空)被排除。用于把全滤空时的
    // NoModelSupport(400「换模型」)改报 503:那是我方运行态问题,不是客户的模型选错了。
    let unroutable_seen = std::sync::atomic::AtomicBool::new(false);
    // 仅本请求内存生效的协议守卫跳过集:不写 6h 负缓存、不写 SQLite,下次控制面恢复后立即可用。
    let mut guard_skipped: std::collections::HashSet<String> = std::collections::HashSet::new();
    // P2-M8(仅 google-plan 通道):记录本请求已失败切换过的账号，避免换号退避结束后因亲和键仍健康又切回同一个失败账号。
    let mut tried_accounts: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut last_switch_err: Option<(Option<CallCtx>, UpstreamError)> = None;
    // 本请求里网络失败过的号(见 NetTried)。3P 有自己的 tried_accounts;dario 锚定单号;钉号重试不许换号。
    let mut net_tried = NetTried::new(!dario && !gp_lane && refusal_pin.is_none());

    loop {
        if !dario {
            attempts += 1;
        }
        // 1. 按会话亲和取并发租约(持有到流结束)。合格账号须支持本次模型
        //    (FREE 订阅不支持 opus,过滤掉避免 403 误杀,对齐 kiro.rs supports_opus);
        //    并剔除已知对本模型返 INVALID_MODEL_ID 的号(区域/档位未上线),路由到有该
        //    模型的号——否则亲和会反复选中同一不支持的号(ModelNotAvailable 不禁号)死循环。
        // 排除网络失败的号之后「没号可用」不等于全池停用:不许据此把别的已停用号自愈放出来。
        let round_hints = scheduler::PickHints {
            disable_whole_pool_heal: pick_hints.disable_whole_pool_heal || !net_tried.is_empty(),
            ci_wait_deadline: net_tried.wait_deadline(pick_hints.ci_wait_deadline, st.scheduler.cost_index_max_wait()),
            ..pick_hints
        };
        let can_serve = |a: &Account| {
            if dario
                && touched_accounts.len() >= general_cap
                && !touched_accounts.contains(&a.account_id)
            {
                return false;
            }
            if gp_lane && refusal_pin.is_none() && tried_accounts.contains(&a.account_id) {
                return false;
            }
            if net_tried.excludes(&a.account_id) {
                return false;
            }
            if refusal_pin
                .as_ref()
                .is_some_and(|p| !p.matches(&a.account_id, st.provider.family()))
            {
                return false;
            }
            let supported = st.provider.account_supports_model(a, &req.model);
            if supported && guard_skipped.contains(&a.account_id) {
                unroutable_seen.store(true, std::sync::atomic::Ordering::Relaxed);
                return false;
            }
            supported && !st.scheduler.is_model_unavailable(&a.account_id, &req.model)
        };
        let routable = |a: &Account| {
            let ok = !(st.provider.family() == "agy"
                && gw_core::account::is_agy_channel_disabled(a))
                && st.provider.account_routable(a);
            if !ok {
                unroutable_seen.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            ok
        };
        // Dario:会话锚定一个号,RPM/并发/短冷却都在原号排队到请求总截止,
        // 只有额度耗尽、凭据失效这类等不好的状态才改锚(见 acquire_anchored)。
        let picked = if let (true, Some(session)) = (dario, affinity_key.as_deref()) {
            st.scheduler
                .acquire_anchored(
                    session,
                    &req.model,
                    can_serve,
                    routable,
                    view.as_ref(),
                    retry_deadline,
                )
                .await
        } else {
            st.scheduler
                .acquire_with_hints(
                    affinity_key.as_deref(),
                    &round_hints,
                    |a| can_serve(a) && routable(a),
                    view.as_ref(),
                    // 「降层前先等高优先层的节流窗口」只在**请求开头的一小段时间窗**内允许。
                    // 高优先层挂的是自购速刷号,被 429 节流那几百毫秒里降层 = 把量白送给低优先级
                    // 兜底池(实测占比 14%)。但**必须封顶**:限流类错误的 switch_cap 是全组
                    // (见 `switch_cap`),不封的话一个持续撞 429 的请求能在同一个号上来回弹到
                    // 180s 总时限,省钱变成客户干等。窗口外照常降层 —— 结果与开关关闭时一致,
                    // 绝不把错误抛给客户;窗口远小于 RETRY_DEADLINE,等待也就够不到那条硬线。
                    //
                    // ⚠️ 用**墙上时钟**而不是 `attempts`:后者对所有失败类别共用(凭证刷新失败、
                    // ModelNotAvailable 都在消耗它),拿它当等待额度会出现「前两轮被无关错误吃掉、
                    // 真撞上 429 时反而不许等」——正好是本开关要治的那个病。
                    {
                        let w = st.scheduler.tier_hold_window();
                        !w.is_zero() && retry_started.elapsed() < w
                    },
                    // 请求级绝对截止:把 `RETRY_DEADLINE` 一路传进选号里的四条等待分支。
                    // 不传的话每次 acquire 都重开一份本地预算,「两次换号各等一轮」就能
                    // 越过 180s(对抗评审 [高])——而下游 yapi 是 300s 无 event 即中止,
                    // 越线的代价是客户拿到一个比明确报错更难查的中断。
                    Some(retry_deadline),
                )
                .await
        };
        let mut lease = match picked {
            Ok(l) => l,
            Err(e) => {
                // 排除网络失败的号之后没有别的号可用(单号组 / 其余号都停用):放回来同号重试一次,
                // 不能把「一次网络抖动」变成 400 / 503。
                if net_tried.fall_back(&e) {
                    continue;
                }
                // 拒答记忆钉的号用不了(被封 / 禁用 / 不在本组 / 等到时限):本地回拒答,不换号。
                // 必须排在 haiku 回退之前 —— 那条分支会 `continue` 重新选号。
                if let Some(p) = &refusal_pin {
                    tracing::warn!(
                        model = %req.model, account = %p.account_id, strikes = p.strikes,
                        "拒答记忆:钉的号此刻用不了({e}),本地回拒答"
                    );
                    return refusal_repeat_response(&st, &req, &client_key, wire, started_at, &p.message, p.strikes);
                }
                // 分类器改写成 haiku 后这一组没号能服务它(白名单/不可用窗口):退回原模型
                // 再选一次,而不是对外报 400 —— 对 CC 来说 400 和被拦截是一回事。
                if matches!(e, scheduler::AcquireError::NoModelSupport) {
                    if let Some(orig) = automode_original_model.take() {
                        tracing::warn!(
                            haiku = %req.model, back_to = %orig,
                            "自动模式分类器:改写后无号可服务,退回原模型"
                        );
                        req.body["model"] = serde_json::json!(orig.clone());
                        req.model = orig;
                        tried_accounts.clear();
                        last_switch_err = None;
                        continue;
                    }
                    // P2-M8：若因排除了已失败账号而无其余候选账号可切，回显最后一次真实上游错误，不误报 400 NoModelSupport。
                    if let Some((prev_ctx, prev_err)) = last_switch_err.take() {
                        let final_err = if prev_err.kind == UpstreamErrorKind::ModelNotAvailable
                            && !guard_skipped.is_empty()
                        {
                            UpstreamError::new(
                                UpstreamErrorKind::GuardBlocked,
                                "候选账号处于协议守卫保护中,请稍后重试",
                            )
                            .with_status(503)
                        } else {
                            prev_err
                        };
                        let final_kind = final_err.kind;
                        let status = Some(upstream_status(final_kind).as_u16() as i64);
                        let is_stream = req.stream;
                        spawn_request_log_blocking(
                            &st,
                            req,
                            prev_ctx.as_ref().map(|c| c.account.clone()),
                            client_key.clone(),
                            is_stream,
                            false,
                            status,
                            Some(format!("{final_kind:?}")),
                            Some(started_at.elapsed().as_millis() as i64),
                            None,
                            None,
                            ResponseLog::Error(upstream_error_payload(&final_err)),
                        );
                        return upstream_error_response_wire(wire, &final_err);
                    }
                }
                let e = if dario
                    && touched_accounts.len() >= general_cap
                    && matches!(e, scheduler::AcquireError::NoModelSupport)
                {
                    scheduler::AcquireError::AllDisabled
                } else {
                    remap_unroutable(e, unroutable_seen.load(std::sync::atomic::Ordering::Relaxed))
                };
                let code = acquire_error_status(&e);
                // 内部原因(哪一档耗尽 / 组里压根没成员)只进日志:它描述的是账号池形态,
                // 对客户既没用又泄底。客户端只拿到"换模型"还是"稍后重试"。
                tracing::warn!(
                    group = %group.as_deref().unwrap_or("-"),
                    model = %req.model,
                    "选号失败: {e}"
                );
                return error_response(wire, code, e.client_message());
            }
        };
        let account_id = lease.account_id().to_string();
        if dario {
            touched_accounts.insert(account_id.clone());
            attempts = touched_accounts.len();
        }
        // 选号时的 suspend / 凭据世代快照:本 lease 后续所有成功/失败上报都带它,
        // 调度器据此丢弃「状态转换/凭据续签前就在途」的迟到回声(见 suspend_gen / credential_gen)。
        let suspend_gen = lease.suspend_gen;
        let mut cred_gen = lease.credential_gen;
        let mut at_gen = lease.at_gen;

        // 2. 确保该号有未过期 access_token + profileArn + 租约有效（单/双通道共用）。
        let ctx = match prepare_lease_call_ctx(
            &st,
            None,
            &mut lease,
            affinity_key.as_deref(),
            &mut cred_gen,
            &mut at_gen,
            &mut guard_skipped,
        )
        .await
        {
            PreparedCallCtx::Ready(ctx) => ctx,
            PreparedCallCtx::RefreshFailed(e) => {
                drop(lease);
                let lane_wide_guard = e.kind == UpstreamErrorKind::GuardBlocked
                    && st.provider.family() == "google-plan";
                if lane_wide_guard
                    || !e.kind.worth_switching_account()
                    || retry_started.elapsed() >= RETRY_DEADLINE
                    || retry_cap_reached(dario, e.kind, attempts, total, general_cap)
                {
                    return upstream_error_response_wire(wire, &e);
                }
                if st.provider.family() == "google-plan" && should_gp_replay_backoff(e.kind) {
                    sleep_google_plan_replay_backoff(&st, retry_deadline).await;
                }
                net_tried.note(e.kind, &account_id);
                if gp_lane {
                    tried_accounts.insert(account_id);
                    last_switch_err = Some((None, e));
                }
                continue;
            }
            PreparedCallCtx::LeaseAborted { error: aborted, .. } => {
                drop(lease);
                if retry_started.elapsed() >= RETRY_DEADLINE
                    || retry_cap_reached(dario, aborted.kind, attempts, total, general_cap)
                {
                    return upstream_error_response_wire(wire, &aborted);
                }
                continue;
            }
        };

        // 3. 发起上游 chat。首包前错误(committed=false)可处理:
        //    - TokenInvalid(403):access_token 失效 → **同号强制刷新一次并重试同号**
        //      (refresh-then-retry,不立刻换号,保住会话亲和/缓存);刷新或重试仍失败才换号。
        //    - BadRequest:请求本身问题,换号无益,直接返回。
        //    - Overloaded(模型级容量不足):**同号退避重试**(见 chat_with_overload_backoff),
        //      不换号、不记账号失败;退避用尽才透出 → 对外 529。
        //    - 其他可重试错误:上报失败、换号重试。
        let result = chat_with_overload_backoff(
            &st,
            &req,
            &ctx,
            &account_id,
            cred_gen,
            view.as_ref(),
            retry_deadline,
        )
        .await;
        match result {
            // 上游已给出成功流:已受理(已计费)的流绝不因随后的熔断跳闸被丢弃(审查 M3c)。
            Ok(stream) => {
                return finish_chat_stream(
                    st.clone(),
                    lease,
                    stream,
                    req,
                    &client_key,
                    ctx,
                    started_at,
                    view.clone(),
                    wire,
                )
                .await;
            }
            // API Key 403:ksk_ 无可刷新,同号刷新是空操作、retry 同 key 必再 403 且放大上游
            // (审查 Skeptic#3/Architect#2)。故 apikey 的 403 **不走**同号刷新重试,直接落到下方
            // 通用失败分支:report_failure(TokenInvalid) 禁用该号 + 换号(误伤可 admin reset 复活)。
            Err(e) if e.delivery.may_have_executed() => {
                // 这条分支以前不落日志:上游已收下请求后回的错(如谷歌 INVALID_ARGUMENT)
                // 原文只剩对外的中性文案,排查时什么都看不到(2026-11-28 工具 schema 400)。
                tracing::warn!(account = %account_id, kind = ?e.kind, "chat 失败(上游已受理): {e}");
                return fail_pre_first_byte(&st, lease, &req, &client_key, &ctx.account,
                    started_at, wire, &e, None, true);
            }
            Err(e)
                if e.kind == UpstreamErrorKind::TokenInvalid
                    && !st.provider.refresh_exempt(&ctx.account) =>
            {
                tracing::info!(account = %account_id, "chat 403 token 失效,尝试同号刷新后重试");
                match prepare_rejection_retry_ctx(
                    &st,
                    None,
                    &mut lease,
                    &ctx,
                    affinity_key.as_deref(),
                    view.as_ref(),
                    retry_deadline,
                    &mut cred_gen,
                    &mut at_gen,
                    &mut guard_skipped,
                )
                .await
                {
                    RejectionRetryPrep::Ready(retry_ctx) => {
                        match st.guarded_chat(&req, &retry_ctx).await {
                            Ok(stream) => {
                                return finish_chat_stream(
                                    st.clone(),
                                    lease,
                                    stream,
                                    req,
                                    &client_key,
                                    retry_ctx,
                                    started_at,
                                    view.clone(),
                                    wire,
                                )
                                .await;
                            }
                            Err(e2) => {
                                // 刷新已成功(rt 证明有效)。若重试仍是 403 TokenInvalid,极可能
                                // profileArn 套错——付费 builderid 号被免费层固定共享 ARN 短路。
                                let (e2, final_ctx) = if e2.kind == UpstreamErrorKind::TokenInvalid
                                    && !e2.delivery.may_have_executed() {
                                    match st
                                        .discover_paid_profile_arn(
                                            &retry_ctx.account,
                                            "profileArn(chat 403 兜底强制发现)",
                                        )
                                        .await
                                    {
                                        Some(healed) => {
                                            let heal_ctx = CallCtx {
                                                account: healed,
                                                session_id: affinity_key
                                                    .clone()
                                                    .unwrap_or_default(),
                                                cache_key: affinity_key
                                                    .clone()
                                                    .unwrap_or_default(),
                                            };
                                            if !st.scheduler.is_lease_still_valid(
                                                &heal_ctx.account.account_id,
                                                cred_gen,
                                            ) || !st.scheduler.note_upstream_call_paced(
                                                &heal_ctx.account.account_id,
                                                view.as_ref(),
                                                Some(retry_deadline),
                                            ).await
                                            {
                                                tracing::info!(account = %account_id,
                                                    "profileArn 修复验证被 RPM 准入拦住(含暖机),换号(不上报失败)");
                                                drop(lease);
                                                if retry_started.elapsed() >= RETRY_DEADLINE
                                                    || attempts
                                                        >= switch_cap(e2.kind, total, general_cap)
                                                {
                                                    return upstream_error_response_wire(wire, &e2);
                                                }
                                                net_tried.note(e2.kind, &account_id);
                                                if gp_lane {
                                                    tried_accounts.insert(account_id);
                                                    last_switch_err = Some((Some(heal_ctx), e2));
                                                }
                                                continue;
                                            }
                                            match st.guarded_chat(&req, &heal_ctx).await {
                                                Ok(stream) => {
                                                    return finish_chat_stream(
                                                        st.clone(),
                                                        lease,
                                                        stream,
                                                        req,
                                                        &client_key,
                                                        heal_ctx,
                                                        started_at,
                                                        view.clone(),
                                                        wire,
                                                    )
                                                    .await;
                                                }
                                                Err(e3) => (e3, heal_ctx),
                                            }
                                        }
                                        None => (e2, retry_ctx),
                                    }
                                } else {
                                    (e2, retry_ctx)
                                };
                                let e2 = st.provider.reclassify_retry_error(e2);
                                tracing::warn!(account = %account_id, kind = ?e2.kind, "刷新后重试仍失败: {e2}");
                                record_attempt_failure(
                                    &st,
                                    &account_id,
                                    &e2,
                                    suspend_gen,
                                    cred_gen,
                                    at_gen,
                                    Some(&req.model),
                                    &mut guard_skipped,
                                );
                                let lane_wide_guard = e2.kind == UpstreamErrorKind::GuardBlocked
                                    && st.provider.family() == "google-plan";
                                if lane_wide_guard
                                    || e2.delivery.may_have_executed()
                                    || !e2.kind.worth_switching_account()
                                    || retry_started.elapsed() >= RETRY_DEADLINE
                                    || attempts >= switch_cap(e2.kind, total, general_cap)
                                {
                                    return fail_pre_first_byte(
                                        &st,
                                        lease,
                                        &req,
                                        &client_key,
                                        &final_ctx.account,
                                        started_at,
                                        wire,
                                        &e2,
                                        None,
                                        false,
                                    );
                                }
                                drop(lease);
                                // 换号前看一眼熔断(同通用失败分支,M3c)。
                                if let Some(resp) = pool_breaker_gate(&st, wire) {
                                    return resp;
                                }
                                if st.provider.family() == "google-plan"
                                    && should_gp_replay_backoff(e2.kind)
                                {
                                    sleep_google_plan_replay_backoff(&st, retry_deadline).await;
                                }
                                net_tried.note(e2.kind, &account_id);
                                if gp_lane {
                                    tried_accounts.insert(account_id);
                                    last_switch_err = Some((Some(final_ctx), e2));
                                }
                                continue;
                            }
                        }
                    }
                    RejectionRetryPrep::LeaseAborted { error: aborted, .. } => {
                        drop(lease);
                        if retry_started.elapsed() >= RETRY_DEADLINE
                            || attempts >= switch_cap(e.kind, total, general_cap)
                        {
                            return upstream_error_response_wire(wire, &aborted);
                        }
                        continue;
                    }
                    RejectionRetryPrep::RpmBlocked(retry_ctx) => {
                        drop(lease);
                        if retry_started.elapsed() >= RETRY_DEADLINE
                            || attempts >= switch_cap(e.kind, total, general_cap)
                        {
                            return upstream_error_response_wire(wire, &e);
                        }
                        if gp_lane {
                            tried_accounts.insert(account_id);
                            last_switch_err = Some((Some(retry_ctx), e));
                        }
                        continue;
                    }
                    RejectionRetryPrep::RefreshFailed(re) => {
                        drop(lease);
                        let lane_wide_guard = re.kind == UpstreamErrorKind::GuardBlocked
                            && st.provider.family() == "google-plan";
                        if lane_wide_guard
                            || !re.kind.worth_switching_account()
                            || retry_started.elapsed() >= RETRY_DEADLINE
                            || attempts >= switch_cap(re.kind, total, general_cap)
                        {
                            return upstream_error_response_wire(wire, &re);
                        }
                        if st.provider.family() == "google-plan"
                            && should_gp_replay_backoff(re.kind)
                        {
                            sleep_google_plan_replay_backoff(&st, retry_deadline).await;
                        }
                        net_tried.note(re.kind, &account_id);
                        if gp_lane {
                            tried_accounts.insert(account_id);
                            last_switch_err = Some((Some(ctx), re));
                        }
                        continue;
                    }
                }
            }
            Err(e) => {
                let kind = e.kind;
                tracing::warn!(account = %account_id, kind = ?kind, "chat 失败: {e}");
                if let Some(wait) = e
                    .quota_retry_after
                    .filter(|_| dario && kind == UpstreamErrorKind::QuotaExhausted)
                {
                    if !e.collateral_failure {
                        st.scheduler
                            .report_quota_window(&account_id, &req.model, wait);
                    }
                } else {
                    record_attempt_failure(
                        &st,
                        &account_id,
                        &e,
                        suspend_gen,
                        cred_gen,
                        at_gen,
                        (kind == UpstreamErrorKind::ModelNotAvailable).then_some(req.model.as_str()),
                        &mut guard_skipped,
                    );
                }
                drop(lease);
                let lane_wide_guard = kind == UpstreamErrorKind::GuardBlocked
                    && st.provider.family() == "google-plan";
                if lane_wide_guard
                    || (kind == UpstreamErrorKind::GuardBlocked && e.delivery.may_have_executed())
                    || !kind.worth_switching_account()
                    || retry_started.elapsed() >= RETRY_DEADLINE
                    || retry_cap_reached(dario, kind, attempts, total, general_cap)
                {
                    // 终态失败(首包前):落一条失败请求日志,让"失败"筛选能看到上游 400/耗尽
                    // (生产 400 风暴正是此类)。无 usage/ttfb;detach 到 blocking 线程池。
                    // 与客户端实收状态码同源(见 upstream_status):
                    // BadRequest/ModelNotAvailable→400、Overloaded→529、其余 502。
                    let status = Some(upstream_status(kind).as_u16() as i64);
                    spawn_request_log_blocking(
                        &st,
                        req.clone(),
                        Some(ctx.account.clone()),
                        client_key.clone(),
                        req.stream,
                        false,
                        status,
                        Some(format!("{kind:?}")),
                        Some(started_at.elapsed().as_millis() as i64),
                        None,
                        None,
                        ResponseLog::None, // 首包前失败:无模型回复。
                    );
                    return upstream_error_response_wire(wire, &e);
                }
                // 换号重试之前再看一眼熔断:本请求期间号池熔断已跳闸就别再拿下一个号去撞(M3c:
                // 只在失败换号前检查,成功流不受影响)。
                if let Some(resp) = pool_breaker_gate(&st, wire) {
                    return resp;
                }
                if st.provider.family() == "google-plan" && should_gp_replay_backoff(kind) {
                    sleep_google_plan_replay_backoff(&st, retry_deadline).await;
                }
                net_tried.note(e.kind, &account_id);
                if gp_lane {
                    tried_accounts.insert(account_id);
                    last_switch_err = Some((Some(ctx), e));
                }
                continue;
            }
        }
    }
}

/// 终态首包前失败的统一出口(零产出/上游拒答/web search 回环失败):
/// 可选上报 + 失败请求日志 + 释放 lease + 对外错误响应,四处口径一致。
///
/// - `report_failure=true`:与主 handler「chat 失败」分支及流内 Err 分支同口径
///   (report_failure_with_gen);账号健康隔离纪律由 scheduler 按 kind 自担
///   (BadRequest/ModelNotAvailable/Overloaded 不扣健康,见 spares_account_health)。
/// - `report_failure=false`:零产出流,刻意**既不报成功也不报失败**(旧路径
///   StreamCtx::Drop 会 report_success_observed(false) 顺带清 429 连击,这里保守不动)。
#[allow(clippy::too_many_arguments)]
pub(super) fn fail_pre_first_byte(
    st: &Arc<WorkerState>,
    lease: scheduler::AccountLease,
    req: &ChatRequest,
    client_key: &str,
    account: &Arc<Account>,
    started_at: std::time::Instant,
    wire: Wire,
    e: &gw_core::error::UpstreamError,
    // 窥探缓冲里抢救出的 Usage(若有)。失败请求上游已产出的 token 该计还得计
    // (口径同 StreamCtx::drop 的 #130 块,account_ok=false)。
    usage: Option<ChatUsage>,
    report_failure: bool,
) -> axum::response::Response {
    if report_failure && should_report_inference_failure(st.provider.as_ref(), account, e) {
        st.scheduler.report_upstream_failure_for_gens(
            lease.account_id(),
            e,
            lease.suspend_gen,
            lease.credential_gen,
            lease.at_gen,
        );
    }
    // 流式请求的「模型不可用」多半从这里出去(正文形态的限制提示在流开头才认得出来):
    // 同样要记 (号,模型) 不可用,否则这个号会被一直派到同一个模型上(12-06 八个号反复撞)。
    // 不看 report_failure:零产出流也要登记。不是 ModelNotAvailable 时是空操作;
    // 额度池范围 / 重置时刻(agy)由 note_model_unavailable 一并处理。
    st.scheduler.note_model_unavailable(lease.account_id(), &req.model, e);
    if report_failure && e.kind == UpstreamErrorKind::GuardBlocked {
        record_guard_blocked(st, lease.account_id(), e);
    }
    if let (Some(sink), Some(u)) = (st.usage_sink.clone(), usage.clone()) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let guard = st.pending_writes.enter();
            let account_id = account.account_id.clone();
            let model = req.model.clone();
            let client_key = client_key.to_string();
            let end_user = req.end_user.clone();
            let lane = st.provider.family();
            handle.spawn(async move {
                let _guard = guard;
                finalize_usage(Some(&sink), &account_id, &model, &client_key, &end_user, lane, Some(&u), false)
                    .await;
            });
        }
    }
    spawn_request_log_blocking(
        st,
        req.clone(),
        Some(account.clone()),
        client_key.to_string(),
        req.stream,
        false,
        Some(upstream_status(e.kind).as_u16() as i64),
        Some(format!("{:?}", e.kind)),
        Some(started_at.elapsed().as_millis() as i64),
        None,
        usage,
        ResponseLog::Error(upstream_error_payload(e)),
    );
    drop(lease);
    upstream_error_response_wire(wire, e)
}

/// 停止重放不等于已证明 refresh token 永久失效；续收鉴权失败保留诊断而不判死。
/// API key 无可刷新凭据，维持既有判定。
///
/// provider 标了「已处置故障的连带回声」(`collateral_failure`)的报错一律不上报:
/// 同一个根因只该扣一次账号健康(见 [`UpstreamError::as_collateral_failure`])。
pub(super) fn should_report_inference_failure(provider: &dyn Provider, account: &Account, error: &UpstreamError) -> bool {
    if error.collateral_failure {
        return false;
    }
    !(error.delivery.may_have_executed()
        && error.kind == UpstreamErrorKind::TokenInvalid
        && !provider.refresh_exempt(account))
}

/// `Overloaded` 的同号退避梯度(毫秒)。长度即重试次数上限。
///
/// 只覆盖"上游容量秒级抖动"这一种场景,故总等待封顶约 3s——再长客户端体感就不如直接
/// 吐 529 让它自己重试。2026-07-25 实测尖峰持续约 10 分钟但**单点**空窗在秒级。
pub(super) const OVERLOAD_BACKOFF_MS: &[u64] = &[250, 750, 2_000];

/// 0~40% 的正向抖动。**必需**:并发请求会在同一波容量抖动里齐刷刷失败,无抖动会同步重撞,
/// 把重试变成新的尖峰。熵沿用 uuid v4 的一个字节(workspace 已依赖 uuid+fast-rng)。
pub(super) fn jittered(base_ms: u64) -> std::time::Duration {
    // 先把熵字节(0..=255)折成百分比 0..=40,再按百分比加成——直接拿字节做系数容易算错倍率。
    let pct = uuid::Uuid::new_v4().as_bytes()[0] as u64 * MAX_JITTER_PCT / 255;
    std::time::Duration::from_millis(base_ms + base_ms * pct / 100)
}

/// 抖动上限(百分比)。测试 `overload_backoff_is_bounded_and_jittered_upward` 据此断言区间。
pub(super) const MAX_JITTER_PCT: u64 = 40;

/// 发一次上游 chat,并按**模型级过载窗口**校正错误类型(见 [`correct_overload_kind`])。
///
/// 校正放在这一个点上,让下游(退避判定、`report_failure`、状态码、请求日志)全部看到
/// 同一个已校正的 kind,不必各自重算。
pub(super) async fn chat_once_corrected(
    st: &Arc<WorkerState>,
    req: &ChatRequest,
    ctx: &CallCtx,
) -> Result<gw_core::provider::ChatStream, gw_core::error::UpstreamError> {
    // 原请求留给同号/换号重试及终态原文日志;provider 只在确实要改写报文时自己复制。
    // 成功后由 finish_response 按值接走原请求,不再为响应收尾另克隆一份。
    match st.guarded_chat(req, ctx).await {
        Ok(s) => Ok(s),
        Err(mut e) => {
            // 本机容量排满(如 cursor CLI 进程名额)不是上游信号:不开模型过载窗口,
            // 否则别的号在这个模型上的普通 5xx 也会被改判成过载(见 local_capacity)。
            if !e.local_capacity {
                e.kind = correct_overload_kind(&st.scheduler, &req.model, e.kind);
            }
            Err(e)
        }
    }
}

/// 按模型级过载窗口校正错误类型。
///
/// - 收到**显式**过载(`Overloaded`,即上游给了 `MODEL_TEMPORARILY_UNAVAILABLE`)→ 开窗并原样返回。
/// - 窗口内的通用 `ServerError` → 升级为 `Overloaded`。依据:2026-07-25 实测 176 条
///   `reason:null` 的通用 5xx 中 **84.7% 与显式过载落在同一分钟**,是同一波容量抖动;
///   上游只是有时不填 `reason`。
/// - 其余一律原样返回。**窗口外绝不升级**——重分类必须有上游显式信号背书,不靠猜。
///
/// 只在**首包前**的错误上调用(2026-07-25 观测到的 276 次 5xx 全部 `ttfb=NULL`,即都发生在
/// 首包前)。流中途冒出的 5xx 仍走 `finish_response` 的原路径,不做校正。
pub(super) fn correct_overload_kind(
    scheduler: &AccountScheduler,
    model: &str,
    kind: UpstreamErrorKind,
) -> UpstreamErrorKind {
    if kind == UpstreamErrorKind::Overloaded {
        scheduler.mark_model_overloaded(model);
        return kind;
    }
    if kind == UpstreamErrorKind::ServerError && scheduler.is_model_overloaded(model) {
        tracing::info!(
            model = %model,
            "通用 5xx 落在该模型的过载窗口内,按过载处理(不惩罚账号/不换号)"
        );
        return UpstreamErrorKind::Overloaded;
    }
    kind
}

/// 发起上游 chat,遇 [`UpstreamErrorKind::Overloaded`] 时**在同一个号上**退避重试。
///
/// 与上方 TokenInvalid 的 refresh-then-retry 同构:握着同一枚 lease、同一个 `ctx` 重发。
/// 这样做的三个理由:
/// 1. 上游说的是"这个**模型**现在没容量",与用哪个号无关——换号打的还是同一个模型端点。
/// 2. 保住会话 cache 亲和。实测一次 opus-5 请求 `cache_read` 可达 10.7 万 token,换号全部重算。
/// 3. **爆炸半径 = 1 个号**,比换号重试(默认 2 个号)更小,故与 2026-06 防雪崩的
///    `max_switch_attempts` 硬上限不冲突,**无需放开后者**。
///
/// 退避用尽仍过载 → 原样返回 `Err`,由调用方走终态路径(`worth_switching_account()=false`
/// → 不换号,直接对外 529)。
/// 追加调用与选号共用绝对截止;只限制重试,不截断已开始的调用或正常长流。
/// 集中校验嵌入式 3P (`google-plan`) 全局热开关是否已关闭（P2-M2）。
/// 独立 `google-plan` worker（`extra_write_prefix.is_none()`）不受 `agy_third_party_enabled` 影响。
pub(super) fn is_embedded_tp_disabled_by_policy(
    st: &WorkerState,
    host_tp_policy: Option<&parking_lot::RwLock<ThirdPartyPolicy>>,
) -> bool {
    host_tp_policy.is_some_and(|p| !p.read().enabled)
        || (st.extra_write_prefix.is_some()
            && st.provider.family() == "google-plan"
            && !st.third_party_policy.read().enabled)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn chat_with_overload_backoff(
    st: &Arc<WorkerState>,
    req: &ChatRequest,
    ctx: &CallCtx,
    account_id: &str,
    expected_cred_gen: u64,
    // 成员视图:追加调用的 RPM 准入与选号同口径(见 note_upstream_call)。
    view: Option<&scheduler::GroupView>,
    deadline: std::time::Instant,
) -> Result<gw_core::provider::ChatStream, gw_core::error::UpstreamError> {
    chat_with_overload_backoff_with_policy(
        st,
        None,
        req,
        ctx,
        account_id,
        expected_cred_gen,
        view,
        deadline,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn chat_with_overload_backoff_with_policy(
    st: &Arc<WorkerState>,
    host_tp_policy: Option<&parking_lot::RwLock<ThirdPartyPolicy>>,
    req: &ChatRequest,
    ctx: &CallCtx,
    account_id: &str,
    expected_cred_gen: u64,
    view: Option<&scheduler::GroupView>,
    deadline: std::time::Instant,
) -> Result<gw_core::provider::ChatStream, gw_core::error::UpstreamError> {
    let mut last = match chat_once_corrected(st, req, ctx).await {
        Ok(s) => return Ok(s),
        Err(e) if !e.delivery.may_have_executed() && e.kind.worth_same_account_backoff() => e,
        Err(e) => return Err(e),
    };
    for (i, base_ms) in OVERLOAD_BACKOFF_MS.iter().enumerate() {
        let wait = jittered(*base_ms);
        tracing::info!(
            account = %account_id, model = %req.model, attempt = i + 1,
            wait_ms = wait.as_millis() as u64,
            "上游模型过载,同号退避重试(不换号/不记账号失败)"
        );
        tokio::time::sleep(wait).await;
        if std::time::Instant::now() >= deadline {
            return Err(last);
        }
        if is_embedded_tp_disabled_by_policy(st, host_tp_policy) {
            tracing::info!(
                account = %account_id,
                model = %req.model,
                "全局 3P 通道已在过载退避期间关闭，立即中止退避重试"
            );
            return Err(UpstreamError::new(
                UpstreamErrorKind::Other,
                "全局 3P 通道已关闭",
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
            .as_collateral_failure());
        }
        if !st
            .scheduler
            .is_lease_still_valid(&ctx.account.account_id, expected_cred_gen)
        {
            tracing::info!(
                account = %account_id,
                model = %req.model,
                expected_cred_gen,
                "账号已在过载退避期间被解绑、停用或轮换凭据，立即中止退避重试"
            );
            return Err(UpstreamError::new(
                UpstreamErrorKind::Other,
                "账号已在退避期间被解绑、停用或轮换凭据",
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
            .as_collateral_failure());
        }
        // 定频准入在退避**完成之后、发出之前**(对抗审查复审 [中]):先记账再睡的话,
        // 任务在睡眠期被取消会留下从未发送的假 hit,且滑动窗口按预留时刻过期,
        // 窗口边界会提前放出名额。首发名额已在 select_id 预留,这里拦的是追加调用;
        // 检查+记账原子(见 note_upstream_call_paced, 同时遵守 google-plan start_spacing — P2-M9)。
        // 达限(含暖机)不再硬发:按退避用尽处理,返回最近一次过载错误 → 对外 529。
        if !st
            .scheduler
            .note_upstream_call_paced(account_id, view, Some(deadline))
            .await
        {
            tracing::info!(account = %account_id, model = %req.model,
                "过载退避重试被 RPM/节奏准入拦住(含暖机),按退避用尽处理");
            return Err(last);
        }
        if is_embedded_tp_disabled_by_policy(st, host_tp_policy) {
            tracing::info!(
                account = %account_id,
                model = %req.model,
                "全局 3P 通道已在节奏等待期间关闭，立即中止退避重试"
            );
            return Err(UpstreamError::new(
                UpstreamErrorKind::Other,
                "全局 3P 通道已关闭",
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
            .as_collateral_failure());
        }
        if !st
            .scheduler
            .is_lease_still_valid(&ctx.account.account_id, expected_cred_gen)
        {
            return Err(UpstreamError::new(
                UpstreamErrorKind::Other,
                "账号已在退避期间被解绑、停用或轮换凭据",
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
            .as_collateral_failure());
        }
        if std::time::Instant::now() >= deadline {
            return Err(last);
        }
        match chat_once_corrected(st, req, ctx).await {
            Ok(s) => {
                tracing::info!(account = %account_id, model = %req.model, attempt = i + 1,
                    "同号退避重试成功");
                return Ok(s);
            }
            // 退避期间错误类型可能变(如容量恢复但换成 403):非过载即刻透出,别用过载预算硬打。
            Err(e) if !e.delivery.may_have_executed() && e.kind.worth_same_account_backoff() => last = e,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DualLane {
    ThirdParty,
    Agy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PriorityFilter {
    Matches(gw_core::account::GlobalThirdPartyPriority),
    Differs(gw_core::account::GlobalThirdPartyPriority),
}

impl PriorityFilter {
    fn allows(self, a: &Account, global: gw_core::account::GlobalThirdPartyPriority) -> bool {
        let resolved = gw_core::account::ThirdPartyPriority::from_account(a).resolve(global);
        match self {
            Self::Matches(target) => resolved == target,
            Self::Differs(target) => resolved != target,
        }
    }
}

/// 预提交阶段遇错是否允许回退到另一条通道：
/// - 任何 `may_have_executed`（上游已受理）绝不跨通道重放；
/// - 明确的客户端 4xx（BadRequest / ContentFiltered / SignatureInvalid）立即终止，不换通道。
fn can_fallthrough_upstream_error(e: &UpstreamError) -> bool {
    if e.delivery.may_have_executed() {
        return false;
    }
    !matches!(
        e.kind,
        UpstreamErrorKind::BadRequest
            | UpstreamErrorKind::ContentFiltered
            | UpstreamErrorKind::SignatureInvalid
    )
}

fn account_effective_rank(a: &Account, view: Option<&scheduler::GroupView>) -> Option<i64> {
    match view {
        Some(v) => v.rank_of(&a.account_id),
        None => Some(
            a.extra
                .get("priority")
                .and_then(|v| v.as_i64())
                .unwrap_or(100),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn account_matches_lane_static_in_tier(
    lane_st: &WorkerState,
    a: &Account,
    filter: PriorityFilter,
    global: gw_core::account::GlobalThirdPartyPriority,
    view: Option<&scheduler::GroupView>,
    refusal_pin: Option<&gates::RefusalPin>,
    model: &str,
    tier_rank: Option<i64>,
) -> bool {
    if !filter.allows(a, global) {
        return false;
    }
    let Some(rank) = account_effective_rank(a, view) else {
        return false;
    };
    if let Some(target_tier) = tier_rank {
        if rank != target_tier {
            return false;
        }
    }
    if refusal_pin.is_some_and(|p| !p.matches(&a.account_id, lane_st.provider.family())) {
        return false;
    }
    if a.disabled {
        return false;
    }
    if lane_st.provider.family() == "agy" && gw_core::account::is_agy_channel_disabled(a) {
        return false;
    }
    lane_st.provider.account_routable(a) && lane_st.provider.account_supports_model(a, model)
}

#[allow(clippy::too_many_arguments)]
fn lane_has_static_candidates_in_tier(
    lane_st: &WorkerState,
    filter: PriorityFilter,
    global: gw_core::account::GlobalThirdPartyPriority,
    view: Option<&scheduler::GroupView>,
    refusal_pin: Option<&gates::RefusalPin>,
    model: &str,
    tier_rank: Option<i64>,
) -> bool {
    lane_st.scheduler.accounts_snapshot().into_iter().any(|a| {
        account_matches_lane_static_in_tier(
            lane_st,
            &a,
            filter,
            global,
            view,
            refusal_pin,
            model,
            tier_rank,
        )
    })
}

fn lane_protocol_guard_tripped(lane_st: &WorkerState) -> bool {
    lane_st.provider.feature_config_health().is_some_and(|h| {
        h.get("tripped").and_then(|v| v.as_bool()) == Some(true)
            || h.get("blocked").and_then(|v| v.as_bool()) == Some(true)
    })
}

#[derive(Debug, Clone)]
struct DualLanePass {
    lane: DualLane,
    filter: PriorityFilter,
    tier_rank: i64,
    /// Delta H1：仅用于热会话亲和提升 pass——只允许尝试该主号 `pid`，
    /// 绝不把整个低优层的无关账号提权到高优层之前。
    only_account: Option<String>,
}

/// Delta H2 + M6 + M7：跨双通道多 pass 共享的请求级重试与状态预算。
struct DualLaneRetryBudget {
    max_switch: usize,
    pool_total: usize,
    /// 按 `(lane_family, account_id)` 记录本请求已失败尝试过的 `(通道, 账号)`，跨 pass 防重打。
    tried_lane_accounts: std::collections::HashSet<(&'static str, String)>,
    /// 非良性（非 `switch_cap` 全池例外）失败触达过的独立账号集合，严格守住 `max_switch_attempts`。
    general_failed_accounts: std::collections::HashSet<String>,
    /// 累计跨 pass 失败切换次数（用于良性全池例外 429/额度耗尽/ModelNotAvailable/GuardBlocked 封顶）。
    total_failed_lane_attempts: usize,
    /// Delta M6：本请求中 3P 已触发通道级 `GuardBlocked`，跳过后续全部 3P pass。
    tp_guard_blocked: bool,
    /// Delta M7：最近一次 3P 失败是否已在 pass 内执行过 replay backoff，防止外层二次睡眠。
    replay_backoff_applied: bool,
}

impl DualLaneRetryBudget {
    fn new(max_switch: usize, pool_total: usize) -> Self {
        Self {
            max_switch: max_switch.max(1),
            pool_total: pool_total.max(1),
            tried_lane_accounts: std::collections::HashSet::new(),
            general_failed_accounts: std::collections::HashSet::new(),
            total_failed_lane_attempts: 0,
            tp_guard_blocked: false,
            replay_backoff_applied: false,
        }
    }

    fn is_full_pool_exception(kind: UpstreamErrorKind) -> bool {
        matches!(
            kind,
            UpstreamErrorKind::RateLimited
                | UpstreamErrorKind::QuotaExhausted
                | UpstreamErrorKind::ModelNotAvailable
                | UpstreamErrorKind::GuardBlocked
        )
    }

    fn record_failure(
        &mut self,
        lane: &'static str,
        account_id: &str,
        kind: UpstreamErrorKind,
        collateral: bool,
    ) {
        self.tried_lane_accounts
            .insert((lane, account_id.to_string()));
        self.total_failed_lane_attempts += 1;
        if !collateral && !Self::is_full_pool_exception(kind) {
            self.general_failed_accounts.insert(account_id.to_string());
        }
    }

    fn cap_reached(&self, kind: UpstreamErrorKind) -> bool {
        if Self::is_full_pool_exception(kind) {
            self.total_failed_lane_attempts >= self.pool_total
        } else {
            self.general_failed_accounts.len() >= self.max_switch
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn lane_has_immediately_healthy_candidates(
    lane_st: &WorkerState,
    filter: PriorityFilter,
    global: gw_core::account::GlobalThirdPartyPriority,
    view: Option<&scheduler::GroupView>,
    refusal_pin: Option<&gates::RefusalPin>,
    model: &str,
) -> bool {
    lane_has_immediately_healthy_candidates_in_tier(
        lane_st,
        filter,
        global,
        view,
        refusal_pin,
        model,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn lane_has_immediately_healthy_candidates_in_tier(
    lane_st: &WorkerState,
    filter: PriorityFilter,
    global: gw_core::account::GlobalThirdPartyPriority,
    view: Option<&scheduler::GroupView>,
    refusal_pin: Option<&gates::RefusalPin>,
    model: &str,
    tier_rank: Option<i64>,
    only_account: Option<&str>,
    tried_lane_accounts: Option<&std::collections::HashSet<(&'static str, String)>>,
) -> bool {
    if lane_protocol_guard_tripped(lane_st) {
        return false;
    }
    let lane_family = lane_st.provider.family();
    // Delta M3：使用非预留只读就绪探测（`entry_gate == Gate::Ok && available_permits() > 0`），
    // 并发满 / 429 节流 / RPM 满 / 3P 间隔中 / 复活观察期在途的账号不视为“立刻可用备选”。
    lane_st.scheduler.has_immediately_ready_candidate(
        |a| {
            only_account.is_none_or(|pid| a.account_id == pid)
                && tried_lane_accounts
                    .is_none_or(|set| !set.contains(&(lane_family, a.account_id.clone())))
                && account_matches_lane_static_in_tier(
                    lane_st,
                    a,
                    filter,
                    global,
                    view,
                    refusal_pin,
                    model,
                    tier_rank,
                )
        },
        view,
        Some(model),
    )
}

pub(super) enum LaneOutcome {
    Responded(axum::response::Response),
    Fallthrough {
        last_upstream_err: Option<(Arc<WorkerState>, Option<CallCtx>, UpstreamError)>,
        last_acquire_err: Option<scheduler::AcquireError>,
        last_breaker_msg: Option<(Arc<WorkerState>, String)>,
    },
}

#[allow(clippy::too_many_arguments)]
async fn handle_dual_lane_chat(
    st: Arc<WorkerState>,
    tp: Arc<WorkerState>,
    req: ChatRequest,
    wire: Wire,
    group: Option<String>,
    view: Option<scheduler::GroupView>,
    client_key: String,
    started_at: std::time::Instant,
    refusal_pin: Option<gates::RefusalPin>,
) -> axum::response::Response {
    let tp_policy = *st.third_party_policy.read();
    let global = tp_policy.priority;
    let (primary_lane, opposite_lane) = match global {
        gw_core::account::GlobalThirdPartyPriority::ThirdPartyFirst => {
            (DualLane::ThirdParty, DualLane::Agy)
        }
        gw_core::account::GlobalThirdPartyPriority::AgyFirst => {
            (DualLane::Agy, DualLane::ThirdParty)
        }
    };

    // 每条通道的熔断器、会话级拒答与协议守卫预检均使用只读 peek，仅在最终返回拒绝时才递增 blocked_total。
    let agy_breaker_msg = st.breaker.as_ref().and_then(|b| b.blocking_message_peek());
    let tp_breaker_msg = tp.breaker.as_ref().and_then(|b| b.blocking_message_peek());
    let agy_conv_blocked = conv_refusal_lane_blocked_peek(st.provider.family(), &req, &client_key);
    let tp_conv_blocked = conv_refusal_lane_blocked_peek(tp.provider.family(), &req, &client_key);
    let agy_guard_tripped = lane_protocol_guard_tripped(&st);
    let tp_guard_tripped = lane_protocol_guard_tripped(&tp);

    let lane_breaker_msg = |lane: DualLane| match lane {
        DualLane::Agy => agy_breaker_msg.as_deref(),
        DualLane::ThirdParty => tp_breaker_msg.as_deref(),
    };
    let lane_conv_blocked = |lane: DualLane| match lane {
        DualLane::Agy => agy_conv_blocked,
        DualLane::ThirdParty => tp_conv_blocked,
    };
    let lane_guard_tripped = |lane: DualLane| match lane {
        DualLane::Agy => agy_guard_tripped,
        DualLane::ThirdParty => tp_guard_tripped,
    };
    let lane_state = |lane: DualLane| match lane {
        DualLane::Agy => &st,
        DualLane::ThirdParty => &tp,
    };

    // 严格按主号分组优先级分层（0 -> 1 -> 49 -> 100，数值越小越优先）：
    // `agy_third_party_priority` / `google_plan_priority` 仅在同一优先级层内决定 3P vs AGY，
    // 绝不允许低优层（如 priority=100）的 3P 账号抢在高优层（如 priority=0/1/49）的 AGY 账号之前。
    let mut tiers = std::collections::BTreeSet::<i64>::new();
    for lane_st in [&st, &tp] {
        for a in lane_st.scheduler.accounts_snapshot() {
            let Some(rank) = account_effective_rank(&a, view.as_ref()) else {
                continue;
            };
            if refusal_pin
                .as_ref()
                .is_some_and(|p| !p.matches(&a.account_id, lane_st.provider.family()))
            {
                continue;
            }
            if a.disabled {
                continue;
            }
            if lane_st.provider.family() == "agy"
                && gw_core::account::is_agy_channel_disabled(&a)
            {
                continue;
            }
            if lane_st.provider.account_routable(&a)
                && lane_st.provider.account_supports_model(&a, &req.model)
            {
                tiers.insert(rank);
            }
        }
    }

    // 每层最多 4 个不相交分区：同层内每个账号先走自身偏好通道，再走同层对侧兜底通道，
    // 全部用尽后再顺延至下一优先级层；同号同通道绝不重复尝试。
    let mut raw_passes: Vec<(DualLane, PriorityFilter, i64)> = Vec::with_capacity(tiers.len() * 4);
    for tier_rank in tiers {
        raw_passes.push((primary_lane, PriorityFilter::Matches(global), tier_rank));
        raw_passes.push((opposite_lane, PriorityFilter::Differs(global), tier_rank));
        raw_passes.push((opposite_lane, PriorityFilter::Matches(global), tier_rank));
        raw_passes.push((primary_lane, PriorityFilter::Differs(global), tier_rank));
    }

    let mut conv_filtered: Option<(DualLane, u32, u64)> = None;
    let mut breaker_filtered: Option<(DualLane, &str)> = None;
    let mut guard_filtered = false;
    let mut active_passes: Vec<DualLanePass> = raw_passes
        .into_iter()
        .filter_map(|(lane, filter, tier_rank)| {
            if !lane_has_static_candidates_in_tier(
                lane_state(lane),
                filter,
                global,
                view.as_ref(),
                refusal_pin.as_ref(),
                &req.model,
                Some(tier_rank),
            ) {
                return None;
            }
            if let Some((strikes, rem)) = lane_conv_blocked(lane) {
                if conv_filtered.is_none() {
                    conv_filtered = Some((lane, strikes, rem));
                }
                return None;
            }
            if let Some(msg) = lane_breaker_msg(lane) {
                if breaker_filtered.is_none() {
                    breaker_filtered = Some((lane, msg));
                }
                return None;
            }
            if lane_guard_tripped(lane) {
                guard_filtered = true;
                return None;
            }
            Some(DualLanePass {
                lane,
                filter,
                tier_rank,
                only_account: None,
            })
        })
        .collect();

    // Delta H1：当 `affinity_migrate_up == false` 时，若本会话在某条合格通道的某个低优层上已有
    // 未过期且健康的亲和主号 `pid`，仅向队首插入一条「主号定向 pass（`only_account: Some(pid)`）」，
    // 常规低优层 pass 仍留在正常升序位置；若 `pid` 并发满/间隔超限/失败，立即回退到正常升序优先级层
    // （绝不顺带把同低优层的其它无关账号提权到健康高优层之前）。
    if !active_passes.is_empty() && !st.scheduler.affinity_migrate_up() {
        let tenant_key = make_tenant_key(&client_key, &req.end_user);
        let mut best_warm: Option<(usize, String, std::time::Instant)> = None;
        for (idx, pass) in active_passes.iter().enumerate() {
            let lane_st = lane_state(pass.lane);
            if lane_st.scheduler.affinity_migrate_up() {
                continue;
            }
            let client_scope = lane_st
                .provider
                .affinity_scoped_by_client()
                .then_some(client_key.as_str());
            let base_key = group_scoped_affinity_key(
                group.as_deref(),
                client_scope,
                lane_st.provider.affinity_key(&req),
            );
            let sched_key = match pass.filter {
                PriorityFilter::Matches(_) => base_key,
                PriorityFilter::Differs(_) => base_key.map(|k| format!("{k}:d")),
            };
            if let Some((pid, p_rank, last_access)) = lane_st.scheduler.active_healthy_affinity_primary(
                sched_key.as_deref(),
                tenant_key.as_deref(),
                |a| {
                    account_matches_lane_static_in_tier(
                        lane_st,
                        a,
                        pass.filter,
                        global,
                        view.as_ref(),
                        refusal_pin.as_ref(),
                        &req.model,
                        Some(pass.tier_rank),
                    )
                },
                view.as_ref(),
                Some(&req.model),
            ) {
                if p_rank == pass.tier_rank
                    && best_warm.as_ref().is_none_or(|(_, _, prev_at)| last_access > *prev_at)
                {
                    best_warm = Some((idx, pid, last_access));
                }
            }
        }
        if let Some((warm_idx, pid, _)) = best_warm {
            if warm_idx > 0 {
                let target = active_passes[warm_idx].clone();
                active_passes.insert(
                    0,
                    DualLanePass {
                        lane: target.lane,
                        filter: target.filter,
                        tier_rank: target.tier_rank,
                        only_account: Some(pid),
                    },
                );
            }
        }
    }

    if active_passes.is_empty() {
        if let Some(p) = &refusal_pin {
            return refusal_repeat_response(
                &st,
                &req,
                &client_key,
                wire,
                started_at,
                &p.message,
                p.strikes,
            );
        }
        if let Some((lane, strikes, rem)) = conv_filtered {
            tracing::warn!(
                lane = lane_state(lane).provider.family(),
                model = %req.model,
                strikes,
                remaining_secs = rem,
                end_user = %req.end_user,
                "双通道全部候选均被会话级拒答拦截"
            );
            return conv_refusal_reject_response(
                lane_state(lane),
                &req,
                &client_key,
                wire,
                started_at,
                strikes,
                rem,
            );
        }
        if let Some((lane, msg)) = breaker_filtered {
            tracing::debug!(
                lane = lane_state(lane).provider.family(),
                reason = %msg,
                "双通道全部候选均被熔断器拦截"
            );
            if let Some(b) = lane_state(lane).breaker.as_ref() {
                b.note_blocked();
            }
            return error_response(
                wire,
                StatusCode::SERVICE_UNAVAILABLE,
                pool_breaker::CLIENT_BREAKER_MESSAGE,
            );
        }
        if guard_filtered {
            return error_response(
                wire,
                StatusCode::SERVICE_UNAVAILABLE,
                UpstreamErrorKind::GuardBlocked.client_message(),
            );
        }
        if let Some(v) = &view {
            let any_in_group = st
                .scheduler
                .accounts_snapshot()
                .iter()
                .any(|a| v.contains(&a.account_id))
                || tp
                    .scheduler
                    .accounts_snapshot()
                    .iter()
                    .any(|a| v.contains(&a.account_id));
            if !any_in_group {
                return error_response(
                    wire,
                    StatusCode::SERVICE_UNAVAILABLE,
                    scheduler::AcquireError::GroupEmpty.client_message(),
                );
            }
        }
        // 组内存在启用且可路由的账号（忽略模型支持过滤），说明是模型不支持而非全号停用 -> 400 NoModelSupport。
        let lane_has_routable_account = |lane_st: &WorkerState| {
            lane_st.scheduler.accounts_snapshot().into_iter().any(|a| {
                view.as_ref().is_none_or(|v| v.contains(&a.account_id))
                    && refusal_pin
                        .as_ref()
                        .is_none_or(|p| p.matches(&a.account_id, lane_st.provider.family()))
                    && !a.disabled
                    && !(lane_st.provider.family() == "agy"
                        && gw_core::account::is_agy_channel_disabled(&a))
                    && lane_st.provider.account_routable(&a)
            })
        };
        if lane_has_routable_account(&st) || (tp_policy.enabled && lane_has_routable_account(&tp)) {
            let err = scheduler::AcquireError::NoModelSupport;
            return error_response(wire, acquire_error_status(&err), err.client_message());
        }
        return error_response(
            wire,
            StatusCode::SERVICE_UNAVAILABLE,
            scheduler::AcquireError::AllDisabled.client_message(),
        );
    }

    const RETRY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);
    let retry_started = std::time::Instant::now();
    let retry_deadline = retry_started + RETRY_DEADLINE;
    let mut req_slot = Some(req);
    let mut last_upstream_err: Option<(Arc<WorkerState>, Option<CallCtx>, UpstreamError)> = None;
    let mut last_acquire_err: Option<scheduler::AcquireError> = None;
    let mut last_breaker_msg: Option<(Arc<WorkerState>, String)> = None;
    let mut retry_budget = DualLaneRetryBudget::new(
        st.scheduler.max_switch_attempts().max(1),
        st.scheduler.total().saturating_add(tp.scheduler.total()).max(1),
    );

    for (idx, pass) in active_passes.iter().enumerate() {
        // Delta H2：进入下一 pass 前强制校验请求级绝对截止与累计换号上限。
        if std::time::Instant::now() >= retry_deadline {
            break;
        }
        if let Some((_, _, ref err)) = last_upstream_err {
            if retry_budget.cap_reached(err.kind) {
                break;
            }
        }
        // Delta M6：前面 3P pass 触发通道级 GuardBlocked 后，跳过后续全部 3P pass（不白占槽/RPM/间隔）。
        if pass.lane == DualLane::ThirdParty
            && (retry_budget.tp_guard_blocked || lane_protocol_guard_tripped(&tp))
        {
            retry_budget.tp_guard_blocked = true;
            guard_filtered = true;
            continue;
        }
        let remaining_runnable = |next: &DualLanePass| -> bool {
            !(next.lane == DualLane::ThirdParty
                && (retry_budget.tp_guard_blocked || lane_protocol_guard_tripped(&tp)))
        };
        let has_fallback = active_passes[idx + 1..].iter().any(remaining_runnable);
        let lane_st = lane_state(pass.lane);
        let model_snapshot = match req_slot.as_ref() {
            Some(r) => r.model.clone(),
            None => break,
        };
        // 若后续可运行 pass 存在当前立刻可用（有空并发位且 entry_gate==Ok）的账号，
        // 当前 pass 不长时间排队等待，一旦本 pass 无立刻可用号便迅速回退到下一 pass。
        let skip_acquire_wait = has_fallback
            && active_passes[idx + 1..]
                .iter()
                .filter(|next| remaining_runnable(next))
                .any(|next| {
                    lane_has_immediately_healthy_candidates_in_tier(
                        lane_state(next.lane),
                        next.filter,
                        global,
                        view.as_ref(),
                        refusal_pin.as_ref(),
                        &model_snapshot,
                        Some(next.tier_rank),
                        next.only_account.as_deref(),
                        Some(&retry_budget.tried_lane_accounts),
                    )
                });

        let host_tp_policy =
            (pass.lane == DualLane::ThirdParty).then_some(st.third_party_policy.as_ref());
        let outcome = run_lane_pass_with_breaker_inner(
            lane_st,
            host_tp_policy,
            &mut req_slot,
            wire,
            group.as_deref(),
            view.as_ref(),
            &client_key,
            started_at,
            refusal_pin.as_ref(),
            pass.filter,
            global,
            Some(pass.tier_rank),
            pass.only_account.as_deref(),
            &mut retry_budget,
            has_fallback,
            skip_acquire_wait,
            retry_started,
            retry_deadline,
        )
        .await;

        match outcome {
            LaneOutcome::Responded(resp) => return resp,
            LaneOutcome::Fallthrough {
                last_upstream_err: ue,
                last_acquire_err: ae,
                last_breaker_msg: bm,
            } => {
                if let Some((_, _, ref err)) = ue {
                    let has_next_after = active_passes[idx + 1..].iter().any(|next| {
                        !(next.lane == DualLane::ThirdParty
                            && (retry_budget.tp_guard_blocked || lane_protocol_guard_tripped(&tp)))
                    });
                    // Delta M7：仅当 pass 内未睡过 replay backoff、且后面确有可运行的下一 pass 且未触及重试上限时才睡一次。
                    if pass.lane == DualLane::ThirdParty
                        && has_next_after
                        && !retry_budget.replay_backoff_applied
                        && !retry_budget.cap_reached(err.kind)
                        && std::time::Instant::now() < retry_deadline
                        && should_gp_replay_backoff(err.kind)
                    {
                        sleep_google_plan_replay_backoff(lane_st, retry_deadline).await;
                        retry_budget.replay_backoff_applied = true;
                    }
                }
                if ue.is_some() {
                    last_upstream_err = ue;
                    // 后续 pass 实际走到了上游尝试，清除更早 pass 的熔断残留，防覆盖与误增 blocked_total。
                    last_breaker_msg = None;
                }
                if let Some(ae) = ae {
                    // Delta M8：低优层运行时 `is_model_unavailable` 产生的 NoModelSupport(400)
                    // 绝不得覆盖更高层已经观测到的容量类错误（AllBusy/AllRpmLimited/AllDisabled/WaitTimeout）。
                    let should_update = match (&last_acquire_err, &ae) {
                        (Some(prev), scheduler::AcquireError::NoModelSupport)
                            if !matches!(prev, scheduler::AcquireError::NoModelSupport) =>
                        {
                            false
                        }
                        _ => true,
                    };
                    if should_update {
                        last_acquire_err = Some(ae);
                    }
                    // 后续 pass 实际走到选号（如 Pass 3 AllBusy），清除 Pass 1 熔断残留，防覆盖 AllBusy 或误增 blocked_total。
                    last_breaker_msg = None;
                }
                if bm.is_some() {
                    last_breaker_msg = bm;
                }
                tracing::debug!(
                    from_lane = lane_st.provider.family(),
                    pass_idx = idx,
                    remaining_passes = active_passes.len().saturating_sub(idx + 1),
                    "双通道当前 pass 未提交，回退到下一通道"
                );
            }
        }
    }

    if let Some((err_st, err_ctx, err)) = last_upstream_err {
        if let Some(req) = req_slot.take() {
            let is_stream = req.stream;
            let status = Some(upstream_status(err.kind).as_u16() as i64);
            spawn_request_log_blocking(
                &err_st,
                req,
                err_ctx.as_ref().map(|c| c.account.clone()),
                client_key,
                is_stream,
                false,
                status,
                Some(format!("{:?}", err.kind)),
                Some(started_at.elapsed().as_millis() as i64),
                None,
                None,
                ResponseLog::Error(upstream_error_payload(&err)),
            );
        }
        return upstream_error_response_wire(wire, &err);
    }
    if let Some(p) = &refusal_pin {
        if let Some(req) = req_slot.take() {
            return refusal_repeat_response(
                &st,
                &req,
                &client_key,
                wire,
                started_at,
                &p.message,
                p.strikes,
            );
        }
    }
    if let Some(e) = last_acquire_err {
        return error_response(wire, acquire_error_status(&e), e.client_message());
    }
    if let Some((b_st, msg)) = last_breaker_msg {
        tracing::debug!(
            lane = b_st.provider.family(),
            reason = %msg,
            "双通道终态被熔断器拦截"
        );
        if let Some(b) = b_st.breaker.as_ref() {
            b.note_blocked();
        }
        return error_response(
            wire,
            StatusCode::SERVICE_UNAVAILABLE,
            pool_breaker::CLIENT_BREAKER_MESSAGE,
        );
    }
    if guard_filtered {
        return error_response(
            wire,
            StatusCode::SERVICE_UNAVAILABLE,
            UpstreamErrorKind::GuardBlocked.client_message(),
        );
    }
    error_response(
        wire,
        StatusCode::SERVICE_UNAVAILABLE,
        scheduler::AcquireError::AllDisabled.client_message(),
    )
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) async fn run_lane_pass_with_breaker(
    lane_st: &Arc<WorkerState>,
    req_slot: &mut Option<ChatRequest>,
    wire: Wire,
    group: Option<&str>,
    view: Option<&scheduler::GroupView>,
    client_key: &str,
    started_at: std::time::Instant,
    refusal_pin: Option<&gates::RefusalPin>,
    filter: PriorityFilter,
    global: gw_core::account::GlobalThirdPartyPriority,
    has_fallback: bool,
    skip_acquire_wait: bool,
    retry_started: std::time::Instant,
    retry_deadline: std::time::Instant,
) -> LaneOutcome {
    let mut retry_budget = DualLaneRetryBudget::new(
        lane_st.scheduler.max_switch_attempts().max(1),
        lane_st.scheduler.total().max(1),
    );
    run_lane_pass_with_breaker_inner(
        lane_st,
        None,
        req_slot,
        wire,
        group,
        view,
        client_key,
        started_at,
        refusal_pin,
        filter,
        global,
        None,
        None,
        &mut retry_budget,
        has_fallback,
        skip_acquire_wait,
        retry_started,
        retry_deadline,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_lane_pass_with_breaker_inner(
    lane_st: &Arc<WorkerState>,
    host_tp_policy: Option<&parking_lot::RwLock<ThirdPartyPolicy>>,
    req_slot: &mut Option<ChatRequest>,
    wire: Wire,
    group: Option<&str>,
    view: Option<&scheduler::GroupView>,
    client_key: &str,
    started_at: std::time::Instant,
    refusal_pin: Option<&gates::RefusalPin>,
    filter: PriorityFilter,
    global: gw_core::account::GlobalThirdPartyPriority,
    tier_rank: Option<i64>,
    only_account: Option<&str>,
    retry_budget: &mut DualLaneRetryBudget,
    has_fallback: bool,
    skip_acquire_wait: bool,
    retry_started: std::time::Instant,
    retry_deadline: std::time::Instant,
) -> LaneOutcome {
    let mut in_flight_or_submitted = false;
    let Some(breaker) = lane_st.breaker.clone() else {
        return try_lane_pass(
            lane_st,
            host_tp_policy,
            req_slot,
            wire,
            group,
            view,
            client_key,
            started_at,
            refusal_pin,
            filter,
            global,
            tier_rank,
            only_account,
            retry_budget,
            has_fallback,
            skip_acquire_wait,
            retry_started,
            retry_deadline,
            &mut in_flight_or_submitted,
        )
        .await;
    };
    let outcome_or_cancelled = {
        let fut = try_lane_pass(
            lane_st,
            host_tp_policy,
            req_slot,
            wire,
            group,
            view,
            client_key,
            started_at,
            refusal_pin,
            filter,
            global,
            tier_rank,
            only_account,
            retry_budget,
            has_fallback,
            skip_acquire_wait,
            retry_started,
            retry_deadline,
            &mut in_flight_or_submitted,
        );
        breaker.run_peek(fut).await.ok()
    };
    match outcome_or_cancelled {
        Some(outcome) => outcome,
        None => {
            if has_fallback && req_slot.is_some() && !in_flight_or_submitted {
                LaneOutcome::Fallthrough {
                    last_upstream_err: None,
                    last_acquire_err: None,
                    last_breaker_msg: Some((
                        lane_st.clone(),
                        pool_breaker::CLIENT_BREAKER_MESSAGE.into(),
                    )),
                }
            } else {
                breaker.note_blocked();
                LaneOutcome::Responded(error_response(
                    wire,
                    StatusCode::SERVICE_UNAVAILABLE,
                    pool_breaker::CLIENT_BREAKER_MESSAGE,
                ))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn try_lane_pass(
    lane_st: &Arc<WorkerState>,
    host_tp_policy: Option<&parking_lot::RwLock<ThirdPartyPolicy>>,
    req_slot: &mut Option<ChatRequest>,
    wire: Wire,
    group: Option<&str>,
    view: Option<&scheduler::GroupView>,
    client_key: &str,
    started_at: std::time::Instant,
    refusal_pin: Option<&gates::RefusalPin>,
    filter: PriorityFilter,
    global: gw_core::account::GlobalThirdPartyPriority,
    tier_rank: Option<i64>,
    only_account: Option<&str>,
    retry_budget: &mut DualLaneRetryBudget,
    has_fallback: bool,
    skip_acquire_wait: bool,
    retry_started: std::time::Instant,
    retry_deadline: std::time::Instant,
    in_flight_or_submitted: &mut bool,
) -> LaneOutcome {
    let client_scope = lane_st
        .provider
        .affinity_scoped_by_client()
        .then_some(client_key);
    let (affinity_key, tenant_key, agy_pin_key, agy_input_tokens_est) = {
        let req = req_slot.as_ref().expect("req_slot populated before lane pass");
        let pin = if lane_st.provider.family() == "agy" && lane_st.scheduler.cost_index_capable() {
            group_scoped_affinity_key(group, client_scope, lane_st.provider.thread_key(req))
        } else {
            None
        };
        let est = if lane_st.provider.family() == "agy" && lane_st.scheduler.cost_index_active() {
            gw_core::text_tokens::count_request_tokens(&req.body)
        } else {
            0
        };
        (
            group_scoped_affinity_key(group, client_scope, lane_st.provider.affinity_key(req)),
            make_tenant_key(client_key, &req.end_user),
            pin,
            est,
        )
    };
    let agy_ci_wait_deadline = (lane_st.provider.family() == "agy"
        && lane_st.scheduler.cost_index_capable())
        .then(|| retry_started + lane_st.scheduler.cost_index_max_wait());
    // Matches pass 直接复用原始 affinity_key（不加 `:m` 后缀），与单通道 AGY（以及含 web_search 的轮次）
    // 共享同一亲和键，避免同一会话在普通轮次与 web_search 轮次之间跨号漂移；
    // 仅 Differs pass（单号覆写优先级）加 `:d` 后缀隔离命名空间，避免覆写 pass 污染主 pass 钉号。
    let scheduler_affinity_key = match filter {
        PriorityFilter::Matches(_) => affinity_key.clone(),
        PriorityFilter::Differs(_) => affinity_key.as_ref().map(|k| format!("{k}:d")),
    };
    let lane_family = lane_st.provider.family();
    let unroutable_seen = std::sync::atomic::AtomicBool::new(false);
    let mut guard_skipped: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut last_switch_err: Option<(Option<CallCtx>, UpstreamError)> = None;
    let is_agy = lane_family == "agy";

    loop {
        if std::time::Instant::now() >= retry_deadline {
            return LaneOutcome::Fallthrough {
                last_upstream_err: last_switch_err
                    .take()
                    .map(|(c, err)| (lane_st.clone(), c, err)),
                last_acquire_err: None,
                last_breaker_msg: None,
            };
        }
        if let Some(msg) = lane_st.breaker.as_ref().and_then(|b| b.blocking_message_peek()) {
            return LaneOutcome::Fallthrough {
                last_upstream_err: None,
                last_acquire_err: None,
                last_breaker_msg: Some((lane_st.clone(), msg)),
            };
        }
        // Delta M6：选号前实时复检协议守卫（避免前面 3P 层已触发守卫，后续 3P 层仍白占并发/RPM/间隔）。
        if lane_protocol_guard_tripped(lane_st) {
            if lane_family == "google-plan" {
                retry_budget.tp_guard_blocked = true;
            }
            return LaneOutcome::Fallthrough {
                last_upstream_err: last_switch_err
                    .take()
                    .map(|(c, err)| (lane_st.clone(), c, err)),
                last_acquire_err: None,
                last_breaker_msg: None,
            };
        }
        // 在选号与凭证刷新之前即检查 3P 热开关：热关后绝不白占并发槽或触发无谓的 token 刷新。
        let tp_disabled_before_acquire = is_embedded_tp_disabled_by_policy(lane_st, host_tp_policy);
        if tp_disabled_before_acquire {
            tracing::info!(
                lane = lane_family,
                "双通道选号前检测到全局 3P 通道已关闭，跳过取号与刷新"
            );
            if has_fallback {
                return LaneOutcome::Fallthrough {
                    last_upstream_err: None,
                    last_acquire_err: None,
                    last_breaker_msg: None,
                };
            }
            let aborted = UpstreamError::new(
                UpstreamErrorKind::Other,
                "全局 3P 通道已关闭",
            )
            .with_delivery(gw_core::error::RequestDelivery::NotSubmitted)
            .as_collateral_failure();
            return LaneOutcome::Responded(upstream_error_response_wire(wire, &aborted));
        }
        let model_name = req_slot
            .as_ref()
            .expect("req_slot populated before acquire")
            .model
            .clone();

        // Delta H3：分层或主号定向 pass 禁止用局部 `supports` 触发全池自愈，
        // 避免在其它层仍有健康号时反复复活当前层连续失败被禁的故障号。
        let disable_whole_pool_heal = only_account.is_some()
            || (tier_rank.is_some()
                && (has_fallback
                    || !lane_st.scheduler.is_whole_pool_exhausted(|a| {
                        !(is_agy && gw_core::account::is_agy_channel_disabled(a))
                            && lane_st.provider.account_routable(a)
                            && lane_st.provider.account_supports_model(a, &model_name)
                    })));
        let pick_hints = scheduler::PickHints {
            pin_key: agy_pin_key.as_deref(),
            input_tokens_est: agy_input_tokens_est,
            ci_wait_deadline: agy_ci_wait_deadline,
            preferred_os: None,
            tenant_key: tenant_key.as_deref(),
            disable_whole_pool_heal,
        };

        let can_serve = |a: &Account| {
            if !filter.allows(a, global) {
                return false;
            }
            if let Some(target_tier) = tier_rank {
                if account_effective_rank(a, view) != Some(target_tier) {
                    return false;
                }
            }
            if let Some(pid) = only_account {
                if a.account_id != pid {
                    return false;
                }
            }
            if refusal_pin.is_none()
                && retry_budget
                    .tried_lane_accounts
                    .contains(&(lane_family, a.account_id.clone()))
            {
                return false;
            }
            if refusal_pin.is_some_and(|p| !p.matches(&a.account_id, lane_st.provider.family())) {
                return false;
            }
            let supported = lane_st.provider.account_supports_model(a, &model_name);
            if supported && guard_skipped.contains(&a.account_id) {
                unroutable_seen.store(true, std::sync::atomic::Ordering::Relaxed);
                return false;
            }
            supported && !lane_st.scheduler.is_model_unavailable(&a.account_id, &model_name)
        };
        let routable = |a: &Account| {
            let ok = !(is_agy && gw_core::account::is_agy_channel_disabled(a))
                && lane_st.provider.account_routable(a);
            if !ok {
                unroutable_seen.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            ok
        };
        let acquire_deadline = if skip_acquire_wait {
            let now = std::time::Instant::now();
            if lane_st.provider.family() == "google-plan" {
                let hold_ms = lane_st.scheduler.google_plan_config().affinity_hold_ms;
                (now + std::time::Duration::from_millis(hold_ms)).min(retry_deadline)
            } else {
                now
            }
        } else {
            retry_deadline
        };
        let allow_tier_hold = if skip_acquire_wait {
            false
        } else {
            let w = lane_st.scheduler.tier_hold_window();
            !w.is_zero() && retry_started.elapsed() < w
        };

        let picked = lane_st
            .scheduler
            .acquire_with_hints(
                scheduler_affinity_key.as_deref(),
                &pick_hints,
                |a| can_serve(a) && routable(a),
                view,
                allow_tier_hold,
                Some(acquire_deadline),
            )
            .await;

        let mut lease = match picked {
            Ok(l) => l,
            Err(e) => {
                // P2-M8：若因排除了已失败账号而无其余候选账号（NoModelSupport），透传最后一次真实上游错而非 400。
                if matches!(e, scheduler::AcquireError::NoModelSupport) {
                    if let Some((prev_ctx, prev_err)) = last_switch_err.take() {
                        let final_err = if prev_err.kind == UpstreamErrorKind::ModelNotAvailable
                            && !guard_skipped.is_empty()
                        {
                            UpstreamError::new(
                                UpstreamErrorKind::GuardBlocked,
                                "候选账号处于协议守卫保护中,请稍后重试",
                            )
                            .with_status(503)
                        } else {
                            prev_err
                        };
                        return LaneOutcome::Fallthrough {
                            last_upstream_err: Some((lane_st.clone(), prev_ctx, final_err)),
                            last_acquire_err: None,
                            last_breaker_msg: None,
                        };
                    }
                }
                if has_fallback {
                    return LaneOutcome::Fallthrough {
                        last_upstream_err: last_switch_err
                            .take()
                            .map(|(c, err)| (lane_st.clone(), c, err)),
                        last_acquire_err: Some(e),
                        last_breaker_msg: None,
                    };
                }
                if let Some(p) = refusal_pin {
                    let req = req_slot.take().expect("req_slot populated");
                    return LaneOutcome::Responded(refusal_repeat_response(
                        lane_st,
                        &req,
                        client_key,
                        wire,
                        started_at,
                        &p.message,
                        p.strikes,
                    ));
                }
                let e = remap_unroutable(
                    e,
                    unroutable_seen.load(std::sync::atomic::Ordering::Relaxed),
                );
                tracing::warn!(
                    lane = lane_st.provider.family(),
                    group = %group.unwrap_or("-"),
                    model = %model_name,
                    "双通道选号失败: {e}"
                );
                return LaneOutcome::Fallthrough {
                    last_upstream_err: last_switch_err
                        .take()
                        .map(|(c, err)| (lane_st.clone(), c, err)),
                    last_acquire_err: Some(e),
                    last_breaker_msg: None,
                };
            }
        };

        let account_id = lease.account_id().to_string();
        let suspend_gen = lease.suspend_gen;
        let mut cred_gen = lease.credential_gen;
        let mut at_gen = lease.at_gen;
        // Delta M7：新的上游尝试正式开始，重置回退睡眠去重标记。
        retry_budget.replay_backoff_applied = false;

        let has_untried_in_pass = |budget: &DualLaneRetryBudget,
                                   skipped: &std::collections::HashSet<String>|
         -> bool {
            if only_account.is_some() {
                return false;
            }
            lane_st.scheduler.accounts_snapshot().iter().any(|a| {
                account_matches_lane_static_in_tier(
                    lane_st,
                    a,
                    filter,
                    global,
                    view,
                    refusal_pin,
                    &model_name,
                    tier_rank,
                ) && !skipped.contains(&a.account_id)
                    && !budget
                        .tried_lane_accounts
                        .contains(&(lane_family, a.account_id.clone()))
            })
        };

        let ctx = match prepare_lease_call_ctx(
            lane_st,
            host_tp_policy,
            &mut lease,
            affinity_key.as_deref(),
            &mut cred_gen,
            &mut at_gen,
            &mut guard_skipped,
        )
        .await
        {
            PreparedCallCtx::Ready(ctx) => ctx,
            PreparedCallCtx::RefreshFailed(e) => {
                drop(lease);
                retry_budget.record_failure(lane_family, &account_id, e.kind, e.collateral_failure);
                let lane_wide_guard = e.kind == UpstreamErrorKind::GuardBlocked
                    && lane_family == "google-plan";
                if lane_wide_guard {
                    retry_budget.tp_guard_blocked = true;
                }
                if !lane_wide_guard
                    && e.kind.worth_switching_account()
                    && std::time::Instant::now() < retry_deadline
                    && !retry_budget.cap_reached(e.kind)
                    && has_untried_in_pass(retry_budget, &guard_skipped)
                {
                    if lane_family == "google-plan" && should_gp_replay_backoff(e.kind) {
                        sleep_google_plan_replay_backoff(lane_st, retry_deadline).await;
                        retry_budget.replay_backoff_applied = true;
                    }
                    last_switch_err = Some((None, e));
                    continue;
                }
                if !can_fallthrough_upstream_error(&e) {
                    return LaneOutcome::Responded(upstream_error_response_wire(wire, &e));
                }
                return LaneOutcome::Fallthrough {
                    last_upstream_err: Some((lane_st.clone(), None, e)),
                    last_acquire_err: None,
                    last_breaker_msg: None,
                };
            }
            PreparedCallCtx::LeaseAborted {
                tp_disabled_by_policy,
                error: aborted,
            } => {
                drop(lease);
                if !tp_disabled_by_policy
                    && only_account.is_none()
                    && std::time::Instant::now() < retry_deadline
                    && !retry_budget.cap_reached(aborted.kind)
                    && has_untried_in_pass(retry_budget, &guard_skipped)
                {
                    continue;
                }
                if has_fallback {
                    return LaneOutcome::Fallthrough {
                        last_upstream_err: (!tp_disabled_by_policy)
                            .then_some((lane_st.clone(), None, aborted)),
                        last_acquire_err: None,
                        last_breaker_msg: None,
                    };
                }
                return LaneOutcome::Responded(upstream_error_response_wire(wire, &aborted));
            }
        };

        let overload_deadline = if has_fallback {
            std::time::Instant::now()
        } else {
            retry_deadline
        };
        *in_flight_or_submitted = true;
        let result = {
            let req = req_slot.as_ref().expect("req_slot populated");
            chat_with_overload_backoff_with_policy(
                lane_st,
                host_tp_policy,
                req,
                &ctx,
                &account_id,
                cred_gen,
                view,
                overload_deadline,
            )
            .await
        };
        if let Err(e) = &result {
            if !e.delivery.may_have_executed() {
                *in_flight_or_submitted = false;
            }
        }

        if let Err(e) = &result {
            if e.kind == UpstreamErrorKind::ContentFiltered {
                let req = req_slot.take().expect("req_slot populated");
                return LaneOutcome::Responded(fail_pre_first_byte(
                    lane_st,
                    lease,
                    &req,
                    client_key,
                    &ctx.account,
                    started_at,
                    wire,
                    e,
                    None,
                    true,
                ));
            }
        }
        if let Some(msg) = lane_st.breaker.as_ref().and_then(|b| b.blocking_message_peek()) {
            let may_exec = result.is_ok()
                || result
                    .as_ref()
                    .is_err_and(|e| e.delivery.may_have_executed());
            drop(lease);
            if has_fallback && !may_exec {
                return LaneOutcome::Fallthrough {
                    last_upstream_err: None,
                    last_acquire_err: None,
                    last_breaker_msg: Some((lane_st.clone(), msg)),
                };
            }
            tracing::debug!(
                lane = lane_st.provider.family(),
                reason = %msg,
                "双通道执行期间熔断器拦截"
            );
            if let Some(b) = lane_st.breaker.as_ref() {
                b.note_blocked();
            }
            return LaneOutcome::Responded(error_response(
                wire,
                StatusCode::SERVICE_UNAVAILABLE,
                pool_breaker::CLIENT_BREAKER_MESSAGE,
            ));
        }

        match result {
            Ok(stream) => {
                let req = req_slot.take().expect("req_slot populated");
                tracing::debug!(
                    lane = lane_st.provider.family(),
                    account = %account_id,
                    model = %req.model,
                    "双通道上游已建流"
                );
                return LaneOutcome::Responded(
                    finish_chat_stream(
                        lane_st.clone(),
                        lease,
                        stream,
                        req,
                        client_key,
                        ctx,
                        started_at,
                        view.cloned(),
                        wire,
                    )
                    .await,
                );
            }
            Err(e) if e.delivery.may_have_executed() => {
                tracing::warn!(
                    lane = lane_st.provider.family(),
                    account = %account_id,
                    kind = ?e.kind,
                    "双通道 chat 失败(上游已受理): {e}"
                );
                let req = req_slot.take().expect("req_slot populated");
                return LaneOutcome::Responded(fail_pre_first_byte(
                    lane_st,
                    lease,
                    &req,
                    client_key,
                    &ctx.account,
                    started_at,
                    wire,
                    &e,
                    None,
                    true,
                ));
            }
            Err(e)
                if e.kind == UpstreamErrorKind::TokenInvalid
                    && !lane_st.provider.refresh_exempt(&ctx.account) =>
            {
                tracing::info!(
                    lane = lane_st.provider.family(),
                    account = %account_id,
                    "双通道 chat 401/403 token 失效，尝试同号刷新后重试"
                );
                match prepare_rejection_retry_ctx(
                    lane_st,
                    host_tp_policy,
                    &mut lease,
                    &ctx,
                    affinity_key.as_deref(),
                    view,
                    retry_deadline,
                    &mut cred_gen,
                    &mut at_gen,
                    &mut guard_skipped,
                )
                .await
                {
                    RejectionRetryPrep::Ready(retry_ctx) => {
                        *in_flight_or_submitted = true;
                        let retry_res = {
                            let req = req_slot.as_ref().expect("req_slot populated");
                            lane_st.guarded_chat(req, &retry_ctx).await
                        };
                        if let Err(e2) = &retry_res {
                            if !e2.delivery.may_have_executed() {
                                *in_flight_or_submitted = false;
                            }
                        }
                        match retry_res {
                            Ok(stream) => {
                                let req = req_slot.take().expect("req_slot populated");
                                return LaneOutcome::Responded(
                                    finish_chat_stream(
                                        lane_st.clone(),
                                        lease,
                                        stream,
                                        req,
                                        client_key,
                                        retry_ctx,
                                        started_at,
                                        view.cloned(),
                                        wire,
                                    )
                                    .await,
                                );
                            }
                            Err(e2) => {
                                let e2 = lane_st.provider.reclassify_retry_error(e2);
                                tracing::warn!(
                                    lane = lane_st.provider.family(),
                                    account = %account_id,
                                    kind = ?e2.kind,
                                    "双通道刷新后重试仍失败: {e2}"
                                );
                                record_attempt_failure(
                                    lane_st,
                                    &account_id,
                                    &e2,
                                    suspend_gen,
                                    cred_gen,
                                    at_gen,
                                    Some(&model_name),
                                    &mut guard_skipped,
                                );
                                if !can_fallthrough_upstream_error(&e2) {
                                    let req = req_slot.take().expect("req_slot populated");
                                    return LaneOutcome::Responded(fail_pre_first_byte(
                                        lane_st,
                                        lease,
                                        &req,
                                        client_key,
                                        &retry_ctx.account,
                                        started_at,
                                        wire,
                                        &e2,
                                        None,
                                        false,
                                    ));
                                }
                                retry_budget.record_failure(
                                    lane_family,
                                    &account_id,
                                    e2.kind,
                                    e2.collateral_failure,
                                );
                                let lane_wide_guard = e2.kind == UpstreamErrorKind::GuardBlocked
                                    && lane_family == "google-plan";
                                if lane_wide_guard {
                                    retry_budget.tp_guard_blocked = true;
                                }
                                if !lane_wide_guard
                                    && e2.kind.worth_switching_account()
                                    && std::time::Instant::now() < retry_deadline
                                    && !retry_budget.cap_reached(e2.kind)
                                    && has_untried_in_pass(retry_budget, &guard_skipped)
                                {
                                    drop(lease);
                                    if lane_family == "google-plan"
                                        && should_gp_replay_backoff(e2.kind)
                                    {
                                        sleep_google_plan_replay_backoff(lane_st, retry_deadline)
                                            .await;
                                        retry_budget.replay_backoff_applied = true;
                                    }
                                    last_switch_err = Some((Some(retry_ctx), e2));
                                    continue;
                                }
                                if has_fallback {
                                    drop(lease);
                                    return LaneOutcome::Fallthrough {
                                        last_upstream_err: Some((
                                            lane_st.clone(),
                                            Some(retry_ctx),
                                            e2,
                                        )),
                                        last_acquire_err: None,
                                        last_breaker_msg: None,
                                    };
                                }
                                let req = req_slot.take().expect("req_slot populated");
                                return LaneOutcome::Responded(fail_pre_first_byte(
                                    lane_st,
                                    lease,
                                    &req,
                                    client_key,
                                    &retry_ctx.account,
                                    started_at,
                                    wire,
                                    &e2,
                                    None,
                                    false,
                                ));
                            }
                        }
                    }
                    RejectionRetryPrep::LeaseAborted {
                        tp_disabled_by_policy,
                        error: aborted,
                    } => {
                        drop(lease);
                        if !tp_disabled_by_policy
                            && only_account.is_none()
                            && std::time::Instant::now() < retry_deadline
                            && !retry_budget.cap_reached(e.kind)
                            && has_untried_in_pass(retry_budget, &guard_skipped)
                        {
                            continue;
                        }
                        if has_fallback {
                            return LaneOutcome::Fallthrough {
                                last_upstream_err: (!tp_disabled_by_policy)
                                    .then_some((lane_st.clone(), Some(ctx), aborted)),
                                last_acquire_err: None,
                                last_breaker_msg: None,
                            };
                        }
                        return LaneOutcome::Responded(upstream_error_response_wire(
                            wire, &aborted,
                        ));
                    }
                    RejectionRetryPrep::RpmBlocked(retry_ctx) => {
                        drop(lease);
                        retry_budget.record_failure(lane_family, &account_id, e.kind, e.collateral_failure);
                        if std::time::Instant::now() < retry_deadline
                            && !retry_budget.cap_reached(e.kind)
                            && has_untried_in_pass(retry_budget, &guard_skipped)
                        {
                            last_switch_err = Some((Some(retry_ctx), e));
                            continue;
                        }
                        if has_fallback {
                            return LaneOutcome::Fallthrough {
                                last_upstream_err: Some((lane_st.clone(), Some(ctx), e)),
                                last_acquire_err: None,
                                last_breaker_msg: None,
                            };
                        }
                        return LaneOutcome::Responded(upstream_error_response_wire(wire, &e));
                    }
                    RejectionRetryPrep::RefreshFailed(re) => {
                        drop(lease);
                        retry_budget.record_failure(
                            lane_family,
                            &account_id,
                            re.kind,
                            re.collateral_failure,
                        );
                        let lane_wide_guard = re.kind == UpstreamErrorKind::GuardBlocked
                            && lane_family == "google-plan";
                        if lane_wide_guard {
                            retry_budget.tp_guard_blocked = true;
                        }
                        if !lane_wide_guard
                            && re.kind.worth_switching_account()
                            && std::time::Instant::now() < retry_deadline
                            && !retry_budget.cap_reached(re.kind)
                            && has_untried_in_pass(retry_budget, &guard_skipped)
                        {
                            if lane_family == "google-plan"
                                && should_gp_replay_backoff(re.kind)
                            {
                                sleep_google_plan_replay_backoff(lane_st, retry_deadline).await;
                                retry_budget.replay_backoff_applied = true;
                            }
                            last_switch_err = Some((Some(ctx), re));
                            continue;
                        }
                        if has_fallback && can_fallthrough_upstream_error(&re) {
                            return LaneOutcome::Fallthrough {
                                last_upstream_err: Some((lane_st.clone(), Some(ctx), re)),
                                last_acquire_err: None,
                                last_breaker_msg: None,
                            };
                        }
                        return LaneOutcome::Responded(upstream_error_response_wire(wire, &re));
                    }
                }
            }
            Err(e) => {
                let kind = e.kind;
                tracing::warn!(
                    lane = lane_st.provider.family(),
                    account = %account_id,
                    kind = ?kind,
                    "双通道 chat 失败: {e}"
                );
                record_attempt_failure(
                    lane_st,
                    &account_id,
                    &e,
                    suspend_gen,
                    cred_gen,
                    at_gen,
                    Some(&model_name),
                    &mut guard_skipped,
                );
                drop(lease);

                if !can_fallthrough_upstream_error(&e) {
                    let req = req_slot.take().expect("req_slot populated");
                    let is_stream = req.stream;
                    let status = Some(upstream_status(kind).as_u16() as i64);
                    spawn_request_log_blocking(
                        lane_st,
                        req,
                        Some(ctx.account.clone()),
                        client_key.to_string(),
                        is_stream,
                        false,
                        status,
                        Some(format!("{kind:?}")),
                        Some(started_at.elapsed().as_millis() as i64),
                        None,
                        None,
                        ResponseLog::Error(upstream_error_payload(&e)),
                    );
                    return LaneOutcome::Responded(upstream_error_response_wire(wire, &e));
                }

                retry_budget.record_failure(lane_family, &account_id, kind, e.collateral_failure);
                let lane_wide_guard = kind == UpstreamErrorKind::GuardBlocked
                    && lane_family == "google-plan";
                if lane_wide_guard {
                    retry_budget.tp_guard_blocked = true;
                }
                if !lane_wide_guard
                    && kind.worth_switching_account()
                    && std::time::Instant::now() < retry_deadline
                    && !retry_budget.cap_reached(kind)
                    && has_untried_in_pass(retry_budget, &guard_skipped)
                {
                    if lane_family == "google-plan" && should_gp_replay_backoff(kind) {
                        sleep_google_plan_replay_backoff(lane_st, retry_deadline).await;
                        retry_budget.replay_backoff_applied = true;
                    }
                    last_switch_err = Some((Some(ctx), e));
                    continue;
                }

                if has_fallback {
                    return LaneOutcome::Fallthrough {
                        last_upstream_err: Some((lane_st.clone(), Some(ctx), e)),
                        last_acquire_err: None,
                        last_breaker_msg: None,
                    };
                }

                let final_err =
                    if kind == UpstreamErrorKind::ModelNotAvailable && !guard_skipped.is_empty() {
                        UpstreamError::new(
                            UpstreamErrorKind::GuardBlocked,
                            "候选账号处于协议守卫保护中,请稍后重试",
                        )
                        .with_status(503)
                    } else {
                        e
                    };
                let final_kind = final_err.kind;
                let status = Some(upstream_status(final_kind).as_u16() as i64);
                let req = req_slot.take().expect("req_slot populated");
                let is_stream = req.stream;
                spawn_request_log_blocking(
                    lane_st,
                    req,
                    Some(ctx.account.clone()),
                    client_key.to_string(),
                    is_stream,
                    false,
                    status,
                    Some(format!("{final_kind:?}")),
                    Some(started_at.elapsed().as_millis() as i64),
                    None,
                    None,
                    ResponseLog::Error(upstream_error_payload(&final_err)),
                );
                return LaneOutcome::Responded(upstream_error_response_wire(wire, &final_err));
            }
        }
    }
}
