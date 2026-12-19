//! 用量落库与请求日志(环形表,含发给上游的报文与媒体去重)。

use super::*;

/// 流结束时把本次 usage 落库(#130)。`usage=None`(空/错误流无终结用量)或 `sink=None`
/// (控制面库打开失败降级)时直接跳过。落库失败仅告警,**绝不影响**已发给客户端的响应。
///
/// `client_key` = router 经内网头透传的客户 key(无则空串,归到"未归属"桶);连同
/// `account_id` 一起落库,支撑按账号 + 按客户(apikey)两个维度的用量/成本统计。
/// `end_user` = 下游标注的终端用户(`x-gw-end-user`,没带 = 空串)。
pub(super) async fn finalize_usage(
    sink: Option<&Arc<dyn UsageSink>>,
    account_id: &str,
    model: &str,
    client_key: &str,
    end_user: &str,
    lane: &str,
    usage: Option<&ChatUsage>,
    success: bool,
) {
    finalize_usage_with_tier(
        sink, account_id, model, client_key, end_user, lane, "", usage, success,
    )
    .await;
}

/// 带 `service_tier`（如 Codex `"priority"` / `"flex"` / `"default"`）的用量落库入口。
#[allow(clippy::too_many_arguments)]
pub(super) async fn finalize_usage_with_tier(
    sink: Option<&Arc<dyn UsageSink>>,
    account_id: &str,
    model: &str,
    client_key: &str,
    end_user: &str,
    lane: &str,
    service_tier: &str,
    usage: Option<&ChatUsage>,
    success: bool,
) {
    let (Some(sink), Some(u)) = (sink, usage) else {
        return;
    };
    let rec = UsageRecord {
        client_key_id: client_key.to_string(),
        end_user: end_user.to_string(),
        lane: lane.to_string(),
        account_id: account_id.to_string(),
        model: model.to_string(),
        service_tier: service_tier.to_string(),
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        cache_read_tokens: u.cache_read_tokens,
        cache_creation_tokens: u.cache_creation_tokens,
        real_cache_read_tokens: u.real_cache_read_tokens,
        metering_credit: u.metering_credit,
        success,
    };
    if let Err(e) = sink.record(rec).await {
        tracing::warn!(account = %account_id, "usage 落库失败(不影响响应): {e}");
    }
}

/// 按客户端 `stream` 标志分发:provider 一律产流,这里决定回 SSE 还是折叠成单个
/// 非流式 Messages 响应(折叠逻辑写一次,见 [`gw_core::fold`])。两条路径都做同一套
/// 收尾(账号生命周期上报 + usage 落库)。
/// 请求日志环形保留条数(最新 N 条;`insert_request_log` 按此裁旧)。
///
/// 生产按用户口径只保留最新 2000 条,避免完整请求报文长期占用过多磁盘。
pub(super) const REQUEST_LOG_CAP: u64 = 2_000;
/// 单条报文(client/kiro)入库前的**文本**体积上限(截断兜底)。报文经 gzip 压缩入库
/// (`gw-store`,文本压 5-10 倍),且图片/文档已抽到去重 blob 表,故**全文存储不再截断**;
/// 此上限抬到 16MiB 仅作防御性护栏——媒体 base64 已抽走,剩下的文本报文远小于出站上限
/// (`DEFAULT_MAX_BODY_BYTES`),真实报文不触顶,只挡住非常规超大输入(防单行无界内存/库占用)。
pub(super) const MAX_LOG_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// 流式模型回复采集的**累计字节**上限(真正的内存护栏:按 SSE data 序列化字节计,而非按条数——
/// 单个 `input_json_delta`/工具增量可能很大,按条数封顶无法挡住"少量超大事件"撑爆内存)。
/// 与入库截断阈值同量级:缓存超过最终会被截断的体量没有意义。触顶后停止累积(已采集部分仍折叠)。
pub(super) const RESPONSE_LOG_MAX_BYTES: usize = MAX_LOG_PAYLOAD_BYTES;

/// 一次请求"模型回复"的采集结果,交给落库任务(blocking)折叠/序列化——把重活留在 blocking,
/// 且让非流式路径**复用已折叠的响应体**(不二次折叠,避免与下发客户端的响应产生分歧)。
pub(super) enum ResponseLog {
    /// 无回复(选号前失败 / 无 message_start)。
    None,
    /// 非流式:已折叠好的 Anthropic Messages(下发客户端的同一份),直接序列化入库。
    Folded(serde_json::Value),
    /// 流式:转发期间按字节预算采集的 SSE 事件,落库任务里折叠成 Messages。
    Events(Vec<SseEvent>),
    /// 失败请求:下发客户端的 Anthropic 形状错误体(`{"type":"error",...}`)。
    /// 让详情页看得到客户实际收到的那句话(如分类器拒答的类别与说明)。
    Error(serde_json::Value),
}

/// 请求日志里分类器拒答的 error_kind 取值 —— 与 `format!("{:?}", UpstreamErrorKind::ContentFiltered)`
/// 同串(测试锁住),面板据此标红。
pub(super) const CONTENT_FILTERED_KIND: &str = "ContentFiltered";
/// 伪造/篡改思考签名(上游验签失败)的 error_kind 取值,与 `format!("{:?}", UpstreamErrorKind::SignatureInvalid)` 一致。
pub(super) const SIGNATURE_INVALID_KIND: &str = "SignatureInvalid";

/// 该 SSE 事件是否为 `stop_reason=refusal` 的 message_delta(上游分类器中途拦截)。
pub(super) fn is_refusal_delta(ev: &SseEvent) -> bool {
    ev.event == "message_delta"
        && ev.data.pointer("/delta/stop_reason").and_then(|v| v.as_str()) == Some("refusal")
}

/// 折叠后的非流式消息是否以 refusal 收尾。
pub(super) fn is_refusal_message(msg: &serde_json::Value) -> bool {
    msg.get("stop_reason").and_then(|v| v.as_str()) == Some("refusal")
}

/// 报文入库前处理:**按字段把图片/文档 base64 抽到 blob 列表**(`data`/`bytes` 键的长值,
/// 替换为 `blob:<hash>` 引用;对话正文走 `text` 键,绝不误抽),**再**按字符边界截断文本兜底。
/// 返回(处理后报文文本, 抽出的 blob)。非 JSON(如转换错误串)原样截断、无 blob。
/// 入库走压缩版 [`prepare_log_payload_gz`];本函数是其解压结果的对照实现。
#[cfg(test)]
pub(super) fn prepare_log_payload(raw: String) -> (String, Vec<gw_core::store::LogBlob>) {
    match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(mut v) => {
            let blobs = gw_core::store::extract_log_blobs(&mut v);
            let text = serde_json::to_string(&v).unwrap_or(raw);
            (truncate_log_payload(text), blobs)
        }
        Err(_) => (truncate_log_payload(raw), Vec::new()),
    }
}

/// 消费已有的 JSON 树:原地移出媒体 blob(不先序列化再解析一份完整请求),再把报文
/// 直接序列化进 gzip,不同时持有一份完整明文。解压后与 `prepare_log_payload` 完全相同
/// (超 [`MAX_LOG_PAYLOAD_BYTES`] 则走同一截断路径)。
pub(super) fn prepare_log_value_gz(
    mut value: serde_json::Value,
) -> (Vec<u8>, Vec<gw_core::store::LogBlob>) {
    let blobs = gw_core::store::extract_log_blobs(&mut value);
    if let Some(gz) = gw_store::gzip_log_json(&value, MAX_LOG_PAYLOAD_BYTES) {
        return (gz, blobs);
    }
    let text = serde_json::to_string(&value).unwrap_or_default();
    drop(value);
    (gw_store::gzip_log_payload(truncate_log_payload(text)), blobs)
}

/// [`prepare_log_value_gz`] 的证据追踪版:同时记录实际抽取过的媒体位置(`blob_slots`)。
/// 仅当 `keep_untruncated=true` 且抽取媒体后正文仍超 [`MAX_LOG_PAYLOAD_BYTES`] 时,
/// 额外返回未截断的 gzip 副本给拒答证据,正常请求零额外开销。
fn prepare_log_value_gz_tracked(
    mut value: serde_json::Value,
    keep_untruncated: bool,
) -> (Vec<u8>, Option<Vec<u8>>, Vec<gw_core::store::LogBlob>, Vec<gw_core::store::LogBlobSlot>) {
    let (blobs, slots) = gw_core::store::extract_log_blobs_tracked(&mut value);
    if let Some(gz) = gw_store::gzip_log_json(&value, MAX_LOG_PAYLOAD_BYTES) {
        return (gz, None, blobs, slots);
    }
    let untruncated = if keep_untruncated {
        gw_store::gzip_log_json(&value, usize::MAX)
    } else {
        None
    };
    let text = serde_json::to_string(&value).unwrap_or_default();
    drop(value);
    (gw_store::gzip_log_payload(truncate_log_payload(text)), untruncated, blobs, slots)
}

/// 文本报文版的 [`prepare_log_value_gz`]。非 JSON(如转换错误串)原样截断、无 blob。
pub(super) fn prepare_log_payload_gz(raw: String) -> (Vec<u8>, Vec<gw_core::store::LogBlob>) {
    match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(v) => {
            drop(raw);
            prepare_log_value_gz(v)
        }
        Err(_) => (gw_store::gzip_log_payload(truncate_log_payload(raw)), Vec::new()),
    }
}

/// 把 `extra` 并入 `blobs`,丢掉 hash 已出现过的(先到先得,同入库 INSERT OR IGNORE)。
/// client 与 upstream 报文通常带同一份媒体,重复的 base64 在等库锁前就释放。
pub(super) fn merge_log_blobs(
    blobs: &mut Vec<gw_core::store::LogBlob>,
    extra: Vec<gw_core::store::LogBlob>,
) {
    if extra.is_empty() {
        return;
    }
    if blobs.is_empty() && extra.len() == 1 {
        blobs.extend(extra);
        return;
    }
    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(blobs.len() + extra.len());
    for b in blobs.iter() {
        seen.insert(b.hash.clone());
    }
    for b in extra {
        if seen.insert(b.hash.clone()) {
            blobs.push(b);
        }
    }
}

/// 模型回复压缩入库;解压后与 `gzip_log_payload(serialize_response_capped(msg))` 相同。
pub(super) fn gzip_response(msg: &serde_json::Value) -> Vec<u8> {
    gw_store::gzip_log_json(msg, MAX_LOG_PAYLOAD_BYTES)
        .unwrap_or_else(|| gw_store::gzip_log_payload(serialize_response_capped(msg)))
}

/// 把折叠后的模型回复(Anthropic Messages)序列化入库。超 [`MAX_LOG_PAYLOAD_BYTES`] 时**不**像
/// 普通报文那样硬截成半截非法 JSON(会让详情页"格式化"视图解析失败),而是替换成一条**合法**的
/// 占位 Messages(保留 formatted 渲染 + 明确标注截断,见 `_truncated`)。
pub(super) fn serialize_response_capped(msg: &serde_json::Value) -> String {
    let s = serde_json::to_string(msg).unwrap_or_default();
    if s.len() <= MAX_LOG_PAYLOAD_BYTES {
        return s;
    }
    serde_json::json!({
        "type": "message",
        "role": "assistant",
        "content": [{
            "type": "text",
            "text": format!("<模型回复过大(约 {} 字节),已省略未入库>", s.len()),
        }],
        "_truncated": true,
    })
    .to_string()
}

/// 按 UTF-8 字符边界安全截断报文(超 [`MAX_LOG_PAYLOAD_BYTES`] 时)。
pub(super) fn truncate_log_payload(s: String) -> String {
    if s.len() <= MAX_LOG_PAYLOAD_BYTES {
        return s;
    }
    let mut end = MAX_LOG_PAYLOAD_BYTES;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…<已截断,原 {} 字节>", &s[..end], s.len())
}

/// 请求侧的日志正文:两份报文压缩后的字节 + 抽出的媒体 + 实际抽取位置(给流式拒答证据精确还原)。
/// 流式请求首包后就把 `ChatRequest` 换成它,长流期间不再持有完整请求树。
pub(super) struct PreparedRequestLog {
    model: String,
    end_user: String,
    /// 实际执行通道(worker provider 的 family;嵌入式 3P 为 `google-plan`),入库 `lane` 列。
    lane: String,
    refusal_keys: gates::PreparedRefusalKeys,
    pub(super) client: Vec<u8>,
    /// 仅当抽取媒体后正文仍超 [`MAX_LOG_PAYLOAD_BYTES`] 且启用拒答证据时有值:未截断的完整压缩 JSON。
    pub(super) evidence_client: Option<Vec<u8>>,
    upstream: Vec<u8>,
    pub(super) blobs: Vec<gw_core::store::LogBlob>,
    /// 实际被抽取的媒体字段 JSON Pointer + hash(还原证据时仅替换这些位置)。
    pub(super) blob_slots: Vec<gw_core::store::LogBlobSlot>,
}

/// 消费请求,生成请求侧日志正文。序列化 + 压缩,只能在 blocking 线程跑。
/// - 若传入 `keys_tx`,最先算好 [`gates::PreparedRefusalKeys`] 并立刻发回流上下文(不占首帧 async 线程,
///   且收尾同步记账不必等后续渲染和 gzip 压缩完成)。
/// - `with_store_payloads=false`(库降级)且 `with_evidence=false`:跳过报文序列化/压缩。
/// - `with_store_payloads=false` 但 `with_evidence=true`:仍压缩 `client` + 抽出 `blobs`,
///   保证库降级时流式拒答证据仍能完整还原原始请求(跳过无用的上游报文渲染)。
pub(super) fn prepare_request_log(
    req: ChatRequest,
    account: Option<&Account>,
    client_key: &str,
    provider: &dyn Provider,
    keys_tx: Option<tokio::sync::oneshot::Sender<gates::PreparedRefusalKeys>>,
    with_store_payloads: bool,
    with_evidence: bool,
) -> PreparedRequestLog {
    let refusal_keys = if let Some(tx) = keys_tx {
        let keys = gates::PreparedRefusalKeys::compute(client_key, &req);
        let _ = tx.send(keys.clone());
        keys
    } else {
        gates::PreparedRefusalKeys::default()
    };
    if !with_store_payloads && !with_evidence {
        return PreparedRequestLog {
            model: req.model,
            end_user: req.end_user,
            lane: provider.family().to_string(),
            refusal_keys,
            client: Vec::new(),
            evidence_client: None,
            upstream: Vec::new(),
            blobs: Vec::new(),
            blob_slots: Vec::new(),
        };
    }
    // 渲染与否由 **worker 的 provider** 决定,而非 account.provider 字段——
    // filter_by_provider 放行 provider 字段为空的账号进 kiro worker,
    // 若按 account.provider 判断会丢掉空-provider kiro 号的报文渲染。
    // provider 必须先看到原始媒体,再消费 req.body 抽取 client_payload 的 blob。
    let rendered = if with_store_payloads {
        account.and_then(|a| provider.render_upstream_payload(&req, a))
    } else {
        None
    };
    // 抽出两份报文里的媒体 blob(图片/文档);合并顺序不变,同 hash 只留首份。
    // 每份报文直接序列化进 gzip,等连接锁时只持有压缩字节。
    let (client, evidence_client, client_blobs, blob_slots) = if with_evidence {
        prepare_log_value_gz_tracked(req.body, true)
    } else {
        let (gz, blobs) = prepare_log_value_gz(req.body);
        (gz, None, blobs, Vec::new())
    };
    let mut blobs = Vec::with_capacity(client_blobs.len());
    merge_log_blobs(&mut blobs, client_blobs);
    let upstream = match rendered {
        Some(raw) => {
            let (payload, upstream_blobs) = prepare_log_payload_gz(raw);
            merge_log_blobs(&mut blobs, upstream_blobs);
            payload
        }
        None => gw_store::gzip_log_payload(String::new()),
    };
    PreparedRequestLog {
        model: req.model,
        end_user: req.end_user,
        lane: provider.family().to_string(),
        refusal_keys,
        client,
        evidence_client,
        upstream,
        blobs,
        blob_slots,
    }
}

/// 同步构造并落一条请求日志(环形保留最新 [`REQUEST_LOG_CAP`] 条)。**两份报文都在此序列化**
/// (用户原始 `client_payload` = req.body;发 Kiro 前 `kiro_payload` = gw-kiro 纯渲染助手重渲染,
/// 不跑 cache_sim/体积护栏,无副作用)——故必须经 [`spawn_request_log_blocking`] 丢到 blocking
/// 线程池跑,**绝不在收入热路径**(handler 入口 / SSE async poll)同步执行(审查 Skeptic#1/#3)。
/// `account=None`(选号前即失败)→ account_id/kiro_payload 留空。落库失败仅告警。
#[allow(clippy::too_many_arguments)]
pub(super) fn write_request_log(
    store: Arc<SqliteStore>,
    req: ChatRequest,
    account: Option<Arc<Account>>,
    client_key: String,
    is_stream: bool,
    success: bool,
    status_code: Option<i64>,
    error_kind: Option<String>,
    duration_ms: Option<i64>,
    ttfb_ms: Option<i64>,
    usage: Option<ChatUsage>,
    response: ResponseLog,
    provider: &dyn Provider,
) {
    let prepared = prepare_request_log(req, account.as_deref(), &client_key, provider, None, true, false);
    write_prepared_request_log(
        store, prepared, account, client_key, is_stream, success, status_code, error_kind,
        duration_ms, ttfb_ms, usage, response,
    );
}

/// [`write_request_log`] 的后半段:请求侧正文已备好,只序列化回复并写库。
#[allow(clippy::too_many_arguments)]
pub(super) fn write_prepared_request_log(
    store: Arc<SqliteStore>,
    prepared: PreparedRequestLog,
    account: Option<Arc<Account>>,
    client_key: String,
    is_stream: bool,
    success: bool,
    status_code: Option<i64>,
    error_kind: Option<String>,
    duration_ms: Option<i64>,
    ttfb_ms: Option<i64>,
    usage: Option<ChatUsage>,
    response: ResponseLog,
) {
    let (input, output, cache_read, cache_creation, real_cache_read, metering_credit) = usage
        .as_ref()
        .map(|u| {
            (
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_creation_tokens,
                u.real_cache_read_tokens,
                u.metering_credit,
            )
        })
        .unwrap_or((0, 0, 0, 0, 0, 0.0));
    let account_id = account.as_ref().map(|a| a.account_id.clone()).unwrap_or_default();
    let PreparedRequestLog { model, end_user, lane, client, upstream, blobs, .. } = prepared;
    // 模型回复:折叠/序列化都在此 blocking 任务内做,不占热路径。失败请求/无回复 → 空串(详情页不展示)。
    let empty = || gw_store::gzip_log_payload(String::new());
    let serialize_folded = |result: Result<serde_json::Value, serde_json::Value>| match result {
        Ok(msg) => gzip_response(&msg),
        Err(_) => {
            // 折叠失败(协议违例 / 缺 message_start / 提前断流):无合法回复可存。
            // success 请求却折叠失败值得一条诊断(上游格式变更会在此先冒头)。
            if success {
                tracing::debug!(account = %account_id, "模型回复折叠失败,response_payload 留空");
            }
            empty()
        }
    };
    let response = match response {
        ResponseLog::None => empty(),
        // 非流式:复用下发客户端的同一份折叠结果,不二次折叠(避免与客户端响应分歧)。
        ResponseLog::Folded(msg) => gzip_response(&msg),
        ResponseLog::Error(body) => gzip_response(&body),
        ResponseLog::Events(events) if events.is_empty() => empty(),
        ResponseLog::Events(events) => serialize_folded(gw_core::fold::fold_sse_to_message(&events)),
    };
    let payloads = gw_store::GzippedLogPayloads { client, upstream, response };
    let log = RequestLog {
        client_key_id: client_key,
        end_user,
        lane,
        account_id,
        model,
        stream: is_stream,
        success,
        status_code,
        error_kind,
        duration_ms,
        ttfb_ms,
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_creation,
        // "报"口径本次上报总 token(input 已含放大后的 cache_read);前端展示"报 N"。
        reported_tokens: input.saturating_add(output),
        // "真":上游真实命中;"credit":Kiro 原生计费。诊断/优化用,不参与计费。
        real_cache_read_tokens: real_cache_read,
        metering_credit,
        client_payload: String::new(),
        kiro_payload: String::new(),
        response_payload: String::new(),
        blobs,
    };
    if let Err(e) = store.insert_request_log_gzipped(&log, &payloads, REQUEST_LOG_CAP) {
        tracing::warn!(error = %e, account = %log.account_id, "请求日志落库失败");
    }
    // 账号累计成功/失败计数(监控用,非计费)。与请求日志同处 blocking 任务,不占热路径;
    // 每次上游调用终态收尾恰好一次(成功/终态失败),account_id 空则内部跳过。
    if let Err(e) = store.bump_account_counters(&log.account_id, success) {
        tracing::warn!(error = %e, account = %log.account_id, "账号计数更新失败");
    }
}

/// 把请求日志落库 detach 到 **blocking 线程池**(两份报文序列化 + 同步 SQLite 写均为阻塞工作),
/// 不占用 async worker 线程、不拖慢活跃 SSE poll(审查 Skeptic#3)。store=None(库降级)或无
/// 运行时上下文则跳过。guard 跟随任务存活:停机排空经 pending_writes.wait_idle 等这批收尾。
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_request_log_blocking(
    st: &Arc<WorkerState>,
    req: ChatRequest,
    account: Option<Arc<Account>>,
    client_key: String,
    is_stream: bool,
    success: bool,
    status_code: Option<i64>,
    error_kind: Option<String>,
    duration_ms: Option<i64>,
    ttfb_ms: Option<i64>,
    usage: Option<ChatUsage>,
    response: ResponseLog,
) {
    // 拒答记忆的记账(另一个收口在非流式收尾,见 gates::refusal_guard_record)。
    // 放在「库降级就跳过」之前。
    let client_message = match &response {
        ResponseLog::Error(v) => v.pointer("/error/message").and_then(serde_json::Value::as_str),
        _ => None,
    };
    gates::refusal_guard_record_for_lane(
        &st.scheduler,
        st.provider.family(),
        &req,
        &client_key,
        account.as_deref(),
        success,
        error_kind.as_deref(),
        client_message,
    );
    let Some(store) = st.store.clone() else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let guard = st.pending_writes.enter();
    let provider = st.provider.clone();
    handle.spawn_blocking(move || {
        let _guard = guard;
        write_request_log(
            store, req, account, client_key, is_stream, success, status_code, error_kind,
            duration_ms, ttfb_ms, usage, response, provider.as_ref(),
        );
    });
}

/// 流式早退且后台尚未算完拒答摘要时的延迟记账上下文:
/// 独立等待 `keys_rx`(在重型渲染/gzip 之前即发出),不阻塞于 `PreparedRequestLog` 完成;
/// 即使 `keys_rx` 因准备任务异常关闭,仍以 `keys = None` 补记账号/用户拒答计数。
pub(super) struct DeferredRefusalRecord {
    pub(super) keys_rx: tokio::sync::oneshot::Receiver<gates::PreparedRefusalKeys>,
    pub(super) model: String,
    pub(super) end_user: String,
    pub(super) client_message: Option<String>,
}

/// 流式收尾版的 [`spawn_request_log_blocking`]:优先由调用方在异步收尾或 `Drop` 非阻塞取键后同步记完内存拒答状态;
/// 若早退丢流时摘要尚未算完(`deferred_refusal=Some(...)`),则启动独立任务立即等待 `keys_rx`(不等 gzip/落库),
/// 通道异常关闭时也按 `keys=None` 补记非摘要计数;证据留存与大载荷深拷贝全部放在 blocking 线程执行,
/// 绝不在 `Drop` 或 Tokio 工作线程上阻塞或深拷贝。
#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_prepared_request_log(
    st: &Arc<WorkerState>,
    mut prepared: tokio::task::JoinHandle<PreparedRequestLog>,
    account: Arc<Account>,
    client_key: String,
    success: bool,
    status_code: Option<i64>,
    error_kind: Option<String>,
    duration_ms: Option<i64>,
    ttfb_ms: Option<i64>,
    usage: Option<ChatUsage>,
    response: ResponseLog,
    deferred_refusal: Option<DeferredRefusalRecord>,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        if let Some(mut deferred) = deferred_refusal {
            let keys = deferred.keys_rx.try_recv().ok();
            refusal_guard_record_state_keyed(
                &st.scheduler,
                st.provider.family(),
                &deferred.model,
                &deferred.end_user,
                &client_key,
                keys.as_ref(),
                Some(&account),
                success,
                error_kind.as_deref(),
                deferred.client_message.as_deref(),
            );
        }
        return;
    };
    if let Some(deferred) = deferred_refusal {
        let state_guard = st.pending_writes.enter();
        let st_for_state = st.clone();
        let account_for_state = account.clone();
        let client_key_for_state = client_key.clone();
        let error_kind_for_state = error_kind.clone();
        handle.spawn(async move {
            let _guard = state_guard;
            let keys = deferred.keys_rx.await.ok();
            refusal_guard_record_state_keyed(
                &st_for_state.scheduler,
                st_for_state.provider.family(),
                &deferred.model,
                &deferred.end_user,
                &client_key_for_state,
                keys.as_ref(),
                Some(&account_for_state),
                success,
                error_kind_for_state.as_deref(),
                deferred.client_message.as_deref(),
            );
        });
    }
    let needs_evidence = matches!(
        error_kind.as_deref(),
        Some(CONTENT_FILTERED_KIND) | Some(SIGNATURE_INVALID_KIND)
    ) && gates::refusal_evidence::is_active();
    let store = st.store.clone();
    if store.is_none() && !needs_evidence {
        return;
    }
    let guard = st.pending_writes.enter();
    let finish_blocking = move |mut prepared: PreparedRequestLog| {
        let _guard = guard;
        if needs_evidence {
            let client_message = match &response {
                ResponseLog::Error(v) => v.pointer("/error/message").and_then(serde_json::Value::as_str),
                _ => None,
            };
            let ev_slots = std::mem::take(&mut prepared.blob_slots);
            let ev_override = prepared.evidence_client.take();
            if store.is_none() {
                save_refusal_evidence_keyed(
                    &prepared.model,
                    &prepared.end_user,
                    &client_key,
                    Some(&account),
                    &prepared.refusal_keys,
                    error_kind.as_deref(),
                    client_message,
                    ev_override.unwrap_or(prepared.client),
                    prepared.blobs,
                    ev_slots,
                );
                return;
            }
            save_refusal_evidence_keyed(
                &prepared.model,
                &prepared.end_user,
                &client_key,
                Some(&account),
                &prepared.refusal_keys,
                error_kind.as_deref(),
                client_message,
                ev_override.unwrap_or_else(|| prepared.client.clone()),
                prepared.blobs.clone(),
                ev_slots,
            );
        }
        let Some(store) = store else {
            return;
        };
        write_prepared_request_log(
            store, prepared, Some(account), client_key, true, success, status_code, error_kind,
            duration_ms, ttfb_ms, usage, response,
        );
    };
    match futures::FutureExt::now_or_never(&mut prepared) {
        Some(Ok(ready)) => {
            handle.spawn_blocking(move || finish_blocking(ready));
        }
        Some(Err(e)) => tracing::warn!(error = %e, "请求日志准备任务失败,本条不记"),
        None => {
            handle.spawn(async move {
                match prepared.await {
                    Ok(ready) => {
                        let _ = tokio::task::spawn_blocking(move || finish_blocking(ready)).await;
                    }
                    Err(e) => tracing::warn!(error = %e, "请求日志准备任务失败,本条不记"),
                }
            });
        }
    }
}

/// 原生 Responses 日志保留解压后的客户端 JSON 与最后的 completed 事件，不做 Anthropic 折叠；
/// 与 `NativeDiagnostics` 同事务原子落库（`insert_request_log_with_diag`）。
#[allow(clippy::too_many_arguments)]
pub(super) fn write_native_request_log_with_diag(
    store: Arc<SqliteStore>,
    req: gw_core::provider::NativeRequest,
    account: Option<Arc<Account>>,
    client_key: String,
    end_user: String,
    is_stream: bool,
    success: bool,
    status_code: Option<i64>,
    error_kind: Option<String>,
    duration_ms: Option<i64>,
    ttfb_ms: Option<i64>,
    usage: Option<ChatUsage>,
    response_payload: Option<String>,
    diag: Option<gw_core::NativeDiagnostics>,
    provider: &dyn Provider,
) {
    let usage = usage.unwrap_or_default();
    let (account_id, rendered_upstream) = match &account {
        Some(account) => (
            account.account_id.clone(),
            provider.render_native_upstream_payload(&req, account),
        ),
        None => (String::new(), None),
    };
    // 抽出客户端/上游报文里的内联媒体（如 OpenAI Responses 的 input_image / input_file data URI）
    // 存入去重表 log_blobs，正文仅保留 `blob:<hash>` 引用，避免多轮对话截图把 request_logs 撑爆。
    let (client, client_blobs) = prepare_log_payload_gz(req.body);
    let mut blobs = Vec::with_capacity(client_blobs.len());
    merge_log_blobs(&mut blobs, client_blobs);
    let upstream = match rendered_upstream {
        Some(raw) => {
            let (payload, upstream_blobs) = prepare_log_payload_gz(raw);
            merge_log_blobs(&mut blobs, upstream_blobs);
            payload
        }
        None => gw_store::gzip_log_payload(String::new()),
    };
    let payloads = gw_store::GzippedLogPayloads {
        client,
        upstream,
        response: gw_store::gzip_log_payload(
            response_payload.map(truncate_log_payload).unwrap_or_default(),
        ),
    };
    let log = RequestLog {
        client_key_id: client_key,
        end_user,
        lane: provider.family().to_string(),
        account_id,
        model: req.model,
        stream: is_stream,
        success,
        status_code,
        error_kind,
        duration_ms,
        ttfb_ms,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_creation_tokens: usage.cache_creation_tokens,
        reported_tokens: usage.input_tokens.saturating_add(usage.output_tokens),
        real_cache_read_tokens: usage.real_cache_read_tokens,
        metering_credit: usage.metering_credit,
        client_payload: String::new(),
        kiro_payload: String::new(),
        response_payload: String::new(),
        blobs,
    };
    if let Err(error) =
        store.insert_request_log_gzipped_with_diag(&log, &payloads, diag.as_ref(), REQUEST_LOG_CAP)
    {
        tracing::warn!(%error, account = %log.account_id, "原生 Responses 请求日志(含诊断)落库失败");
    }
    if let Err(error) = store.bump_account_counters(&log.account_id, success) {
        tracing::warn!(%error, account = %log.account_id, "账号计数更新失败");
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_native_request_log_with_diag(
    st: &Arc<WorkerState>,
    req: gw_core::provider::NativeRequest,
    account: Option<Arc<Account>>,
    client_key: String,
    end_user: String,
    is_stream: bool,
    success: bool,
    status_code: Option<i64>,
    error_kind: Option<String>,
    duration_ms: Option<i64>,
    ttfb_ms: Option<i64>,
    usage: Option<ChatUsage>,
    response_payload: Option<String>,
    diag: Option<gw_core::NativeDiagnostics>,
) {
    let Some(store) = st.store.clone() else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let guard = st.pending_writes.enter();
    let provider = st.provider.clone();
    handle.spawn_blocking(move || {
        let _guard = guard;
        write_native_request_log_with_diag(
            store,
            req,
            account,
            client_key,
            end_user,
            is_stream,
            success,
            status_code,
            error_kind,
            duration_ms,
            ttfb_ms,
            usage,
            response_payload,
            diag,
            provider.as_ref(),
        );
    });
}
