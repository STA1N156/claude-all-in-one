//! 协议模式 v2(`extra.agy_driver = "wire2"`):网关把 Anthropic 请求整理成结构化对话,
//! 经 stdio JSON-RPC `_wire/chat` 交给该号的 agy-wire 进程,不再走 ACP 会话 / MCP 中转 / 铺历史。
//!
//! - **历史**:每条客户端消息整理成一个「轮次」(用户输入 / 模型回复 / 工具结果),带稳定指纹。
//!   agy-wire 有这段对话的记录就只追加新内容;没有就按 agy 记录轨迹的规则结构化直译(用户 11-17 选定)。
//! - **工具**:模型调用直接返回成客户端 tool_use;agy 内置工具经 [`BuiltinXlate`] 翻译成客户端工具。
//! - **签名**:谷歌的 thoughtSignature + 工具还原信息经 [`crate::wire_sig`] 包进 thinking 块往返。
//!
//! 是 `acp` 的子模块:直接复用它的 SSE 生成、文本清洗、RPC、错误分类与用量结算。

use std::collections::{BTreeMap, VecDeque};

use serde::Serialize;

use super::*;
use crate::mcp_bridge::{build_mcp_tools, collect_tool_results, McpCallOutcome, McpContentItem};
use crate::wire_sig;

/// `_wire/chat` 一次可以跑很久(内部读附件循环、长输出),与 `session/prompt` 同上限。
const WIRE_RPC_TIMEOUT: Duration = PROMPT_RPC_TIMEOUT;
/// 首个产出的上限:谷歌偶尔把请求挂十几分钟才回 503(11-18 carbon 缺货时实测),期间连思考片段
/// 都没有。超过这个时间一个字都没出,就取消本轮、按过载交回让调度器换号,不再无限等。
///
/// 2026-11-19 从 300s 改成 600s,对齐 agy 1.5.10 起的流式空闲超时(1.5.9 是 300s,见 agy-wire
/// `transport.StreamIdleTimeout`)。carbon 偶尔 5 分钟以上才出第一个字,300s 就换号等于永远等不到;
/// 用户反馈「agy 更新后 carbon 不卡了」与这个改动吻合。
const WIRE_FIRST_OUTPUT_DEADLINE: Duration = Duration::from_secs(600);

pub(crate) struct WireChatArgs {
    pub account: Arc<Account>,
    /// 会话键(同一段对话稳定;agy-wire 按它找记录)。
    pub conv_key: String,
    pub base_conversation_id: String,
    pub upstream_model: String,
    pub emit_thinking: bool,
    pub client_model_name: String,
    /// 已做完媒体封顶 / PDF 落盘的请求体。
    pub body: Value,
    pub is_compaction: bool,
    pub policies: crate::context::ContextPolicies,
    pub sim: crate::cache_sim::SimResult,
    pub sim_key: String,
    pub sim_fps: Vec<crate::cache_sim::MsgFingerprint>,
    /// 「未认证」时核实 RT 用(见 [`AgyDaemonPool::verify_rt_after_auth_failure`])。
    pub pool: Arc<AgyDaemonPool>,
}

/// agy-wire 报未认证:先核实 RT,只有确认 RT 已死才按凭据失效(会禁号);否则当偶发,换号重试。
async fn vet_auth_error(pool: &AgyDaemonPool, account: &Account, e: UpstreamError) -> UpstreamError {
    if e.kind != UpstreamErrorKind::TokenInvalid {
        return e;
    }
    let verdict = pool.verify_rt_after_auth_failure(account).await;
    tracing::warn!(account = %account.account_id, ?verdict, "agy 协议模式报未认证,已用 RT 核实");
    if verdict == RtVerdict::Dead {
        return e;
    }
    // 只有核实时真刷出了新令牌(Alive)才说「已换新令牌」;Unknown 是刷新本身没结论(网络 / 限流 / 刷新器异常)
    let detail = match verdict {
        RtVerdict::Alive => "RT 有效,已换新令牌",
        _ => "RT 核实未定,令牌未更新",
    };
    UpstreamError::new(
        UpstreamErrorKind::ServerError,
        format!("agy 协议模式偶发未认证({detail}),换号重试 (account={})", account.account_id),
    )
    .with_status(502)
    .with_delivery(RequestDelivery::NotSubmitted)
}

#[derive(Debug, Clone, Serialize, PartialEq)]
struct WireImage {
    #[serde(rename = "MimeType")]
    mime_type: String,
    #[serde(rename = "Data")]
    data: String,
}

#[derive(Debug, Clone, Serialize)]
struct WireToolUse {
    id: String,
    name: String,
    input: Value,
}

#[derive(Debug, Clone, Serialize)]
struct WireResult {
    id: String,
    content: Vec<McpContentItem>,
    #[serde(rename = "isError")]
    is_error: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
struct WireTurn {
    kind: &'static str,
    fp: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    images: Vec<WireImage>,
    #[serde(skip_serializing_if = "String::is_empty")]
    thinking: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    signature: String,
    #[serde(rename = "callMeta", skip_serializing_if = "BTreeMap::is_empty")]
    call_meta: BTreeMap<String, wire_sig::CallMeta>,
    /// 同一个助手轮里出现了两个以上不同的签名包(客户端 / 中转把不同输出拼进了一轮):签名只留最后一个、
    /// callMeta 是合并的,不能再当「就是某一份记录的输出」的证据,sidecar 选分支时按证据冲突处理。
    /// 为 false 时不序列化,不改变正常轮次的指纹。
    #[serde(rename = "evidenceConflict", skip_serializing_if = "std::ops::Not::not")]
    evidence_conflict: bool,
    #[serde(rename = "toolUses", skip_serializing_if = "Vec::is_empty")]
    tool_uses: Vec<WireToolUse>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    results: Vec<WireResult>,
}

impl WireTurn {
    /// 稳定指纹:轮次内容(不含指纹本身)的 sha256 前 16 个十六进制字符。
    fn seal(mut self) -> Self {
        self.fp.clear();
        let raw = serde_json::to_vec(&self).unwrap_or_default();
        let d = Sha256::digest(&raw);
        self.fp = d[..8].iter().map(|b| format!("{b:02x}")).collect();
        self
    }
}

fn role_of(m: &Value) -> &str {
    m.get("role").and_then(Value::as_str).unwrap_or("user")
}

fn has_tool_result(m: &Value) -> bool {
    m.get("content")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")))
}

/// 把归一化后的 messages 整理成轮次。`orig_to_mcp`:客户端工具原名 → 清洗后的 MCP 短名。
fn build_turns(
    msgs: &[Value],
    client_system: &str,
    orig_to_mcp: &HashMap<String, String>,
    sig_key: &[u8; 32],
) -> Vec<WireTurn> {
    let mut turns: Vec<WireTurn> = Vec::new();
    let mut i = 0;
    let mut first_user = true;
    while i < msgs.len() {
        let role = role_of(&msgs[i]);
        let mut j = i + 1;
        while j < msgs.len() && (role_of(&msgs[j]) == "assistant") == (role == "assistant") {
            j += 1;
        }
        let group = &msgs[i..j];
        if role == "assistant" {
            turns.push(assistant_turn(group, orig_to_mcp, sig_key));
        } else if group.iter().any(has_tool_result) {
            let results = collect_tool_results(group)
                .into_iter()
                .map(|(id, McpCallOutcome { content, is_error })| WireResult { id, content, is_error })
                .collect();
            turns.push(WireTurn { kind: "results", results, ..Default::default() });
        } else {
            let mut texts = Vec::new();
            let mut images = Vec::new();
            for m in group {
                let (t, imgs) = crate::context::wire_render_plain(m.get("content").unwrap_or(&Value::Null));
                if !t.is_empty() {
                    texts.push(t);
                }
                images.extend(imgs.into_iter().map(|(mime_type, data)| WireImage { mime_type, data }));
            }
            let mut text = texts.join("\n\n");
            if text.trim().is_empty() {
                text = if images.is_empty() { "(empty)".into() } else { "(请查看所附图片)".into() };
            }
            if first_user {
                text = format!("{}{text}", crate::context::wire_client_system_block(client_system));
                first_user = false;
            }
            turns.push(WireTurn { kind: "user", text, images, ..Default::default() });
        }
        i = j;
    }
    // 末尾的 assistant 预填:并进上一条用户输入(同 ACP 路径的 `[Assistant prefill]`)
    if turns.last().is_some_and(|t| t.kind == "assistant") && turns.len() >= 2 {
        let prefill = turns.pop().unwrap();
        if let Some(prev) = turns.last_mut().filter(|t| t.kind == "user") {
            if !prefill.text.trim().is_empty() {
                prev.text.push_str("\n\n[Assistant prefill]: ");
                prev.text.push_str(&prefill.text);
            }
        }
    }
    turns.into_iter().map(WireTurn::seal).collect()
}

/// 同一助手轮里两个有效签名包是否可能来自**不同**输出:两边都有签名且签名不同,或同一个调用 id
/// 对应的调用元信息不同。同签名下一个带 calls、一个不带(同一次输出的完整包与精简回传)、完全相同的
/// 重复包都不算冲突(Kimi 第七轮中 1:整包比较会把它们误判成冲突,让会话反复重建)。
fn packages_conflict(seen: &wire_sig::Payload, p: &wire_sig::Payload) -> bool {
    if !seen.sig.is_empty() && !p.sig.is_empty() && seen.sig != p.sig {
        return true;
    }
    p.calls.iter().any(|(k, v)| seen.calls.get(k).is_some_and(|w| w != v))
}

fn assistant_turn(group: &[Value], orig_to_mcp: &HashMap<String, String>, sig_key: &[u8; 32]) -> WireTurn {
    let mut t = WireTurn { kind: "assistant", ..Default::default() };
    let mut texts = Vec::new();
    // 本轮已见签名包的合并视图(见 [`packages_conflict`])。
    let mut seen_pkg: Option<wire_sig::Payload> = None;
    for m in group {
        let blocks = match m.get("content") {
            Some(Value::String(s)) => {
                texts.push(s.clone());
                continue;
            }
            Some(Value::Array(a)) => a,
            _ => continue,
        };
        for b in blocks {
            match b.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(s) = b.get("text").and_then(Value::as_str) {
                        texts.push(s.to_string());
                    }
                }
                "thinking" => {
                    let sig = b.get("signature").and_then(Value::as_str).unwrap_or("");
                    if let Some(p) = wire_sig::unwrap(sig_key, sig) {
                        match &mut seen_pkg {
                            None => seen_pkg = Some(p.clone()),
                            Some(m) => {
                                if packages_conflict(m, &p) {
                                    t.evidence_conflict = true;
                                }
                                if m.sig.is_empty() {
                                    m.sig = p.sig.clone();
                                }
                                for (k, v) in &p.calls {
                                    m.calls.entry(k.clone()).or_insert_with(|| v.clone());
                                }
                            }
                        }
                        if !p.sig.is_empty() {
                            t.signature = p.sig;
                        }
                        t.call_meta.extend(p.calls);
                    }
                    if let Some(th) = b.get("thinking").and_then(Value::as_str) {
                        t.thinking.push_str(th);
                    }
                }
                "tool_use" => {
                    let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                    t.tool_uses.push(WireToolUse {
                        id: b.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                        name: orig_to_mcp.get(name).cloned().unwrap_or_else(|| name.to_string()),
                        input: b.get("input").cloned().unwrap_or_else(|| json!({})),
                    });
                }
                _ => {}
            }
        }
    }
    t.text = texts.join("\n");
    t
}


pub(crate) struct WireParams {
    pub params: Value,
    pub sig_key: [u8; 32],
    pub mcp_to_orig: HashMap<String, String>,
    pub builtin_xlate: BuiltinXlate,
}

/// 把(已做完媒体 / PDF 处理的)Anthropic 请求体整理成 `_wire/chat` 参数。
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_wire_params(
    body: &mut Value,
    account: &Account,
    conv_key: &str,
    upstream_model: &str,
    is_compaction: bool,
    policies: &crate::context::ContextPolicies,
    cwd: &str,
    route_id: &str,
    // 认不出的客户端不发系统提示(全局设定 `client_system_policy=keep` 可应急恢复,见 ClientSystemPolicy)。
    // 线上传 `ClientSystemPolicy::current()`;做成参数是为了测试不去改进程级全局。
    system_policy: gw_core::clients::ClientSystemPolicy,
) -> Result<WireParams, UpstreamError> {
    let refresh_token = account.extra.get("refresh_token").and_then(Value::as_str).unwrap_or("");
    let sig_key = wire_sig::key_for_refresh_token(refresh_token);
    let client_system = crate::context::client_system_for_upstream(body, policies, system_policy);
    let client_tools: Vec<Value> = body.get("tools").and_then(Value::as_array).cloned().unwrap_or_default();
    let (specs, mcp_to_orig) = build_mcp_tools(&client_tools);
    let orig_to_mcp: HashMap<String, String> = mcp_to_orig.iter().map(|(m, o)| (o.clone(), m.clone())).collect();
    let append = crate::context::system_append_for(body, !client_tools.is_empty(), policies).unwrap_or_default();
    let msgs = body.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut turns = build_turns(&msgs, &client_system, &orig_to_mcp, &sig_key);
    if is_compaction {
        // 压缩指令照 ACP 路径追加在最后的用户输入后面;最后是工具结果就单独成一条用户输入
        match turns.last_mut() {
            Some(t) if t.kind == "user" => {
                t.text.push_str(crate::compaction::COMPACTION_GUIDE);
                *t = std::mem::take(t).seal();
            }
            _ => turns.push(WireTurn { kind: "user", text: crate::compaction::COMPACTION_GUIDE.to_string(), ..Default::default() }.seal()),
        }
    }
    if turns.is_empty() {
        return Err(UpstreamError::new(UpstreamErrorKind::BadRequest, "请求里没有消息").with_delivery(RequestDelivery::NotSubmitted));
    }
    let builtin_xlate = if is_compaction { BuiltinXlate::from_tools(&[]) } else { BuiltinXlate::from_tools(&client_tools) };
    let params = json!({
        "routeId": route_id,
        "conv": conv_key,
        "model": upstream_model,
        "cwd": cwd,
        "append": append,
        "tools": specs,
        "toolsFp": format!("{:016x}", crate::mcp_bridge::tools_fingerprint(&client_tools)),
        "turns": turns,
        "denyTools": is_compaction,
        "denyReply": TOOLS_DISABLED_REPLY,
        // 能翻译成客户端工具的内置工具名;表外的内置调用由 agy-wire 当场写回错误让模型改正
        "builtinOk": builtin_xlate.supported_builtins(),
    });
    Ok(WireParams { params, sig_key, mcp_to_orig, builtin_xlate })
}

/// 路由守卫:收尾 / 出错 / 客户端断开时注销事件路由;没正常结束就通知 agy-wire 取消。
struct WireRouteGuard {
    daemon: Arc<AgyAccountDaemon>,
    route_id: String,
    finished: bool,
}

impl Drop for WireRouteGuard {
    fn drop(&mut self) {
        self.daemon.active_sessions.lock().remove(&self.route_id);
        if !self.finished {
            let msg = json!({"jsonrpc": "2.0", "method": "_wire/cancel", "params": {"routeId": self.route_id}});
            let _ = self.daemon.stdin_tx.send(msg.to_string());
        }
    }
}

/// 首个产出超时:按过载(529)交回,请求已发出但客户端什么都没收到,调度器可换号重试。
fn first_output_timeout_error(account_id: &str) -> UpstreamError {
    UpstreamError::new(
        UpstreamErrorKind::Overloaded,
        format!(
            "agy 上游 {} 秒没有任何产出 (account={account_id})",
            WIRE_FIRST_OUTPUT_DEADLINE.as_secs()
        ),
    )
    .with_status(529)
    .with_delivery(RequestDelivery::Submitted)
}

/// 日志里只打会话键前 12 个字符(够对照,不暴露全键)。
fn conv_prefix(conv: &str) -> &str {
    conv.get(..12).unwrap_or(conv)
}

fn attempts_of(msg: &str) -> u32 {
    msg.rsplit_once("[attempts=")
        .and_then(|(_, r)| r.split(']').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(1)
}

pub(crate) async fn chat_via_wire(
    daemon: Arc<AgyAccountDaemon>,
    args: WireChatArgs,
) -> Result<ChatStream, UpstreamError> {
    let WireChatArgs {
        account, conv_key, base_conversation_id, upstream_model, emit_thinking, client_model_name,
        mut body, is_compaction, policies, sim, sim_key, sim_fps, pool,
    } = args;
    let account_id = account.account_id.clone();
    let route_id = format!("wire-{}", uuid::Uuid::new_v4().simple());
    let built = build_wire_params(
        &mut body,
        &account,
        &conv_key,
        &upstream_model,
        is_compaction,
        &policies,
        &daemon.empty_cwd.to_string_lossy(),
        &route_id,
        gw_core::clients::ClientSystemPolicy::current(),
    )?;
    let WireParams { mut params, sig_key, mcp_to_orig, builtin_xlate } = built;
    // 同一请求上一轮已在通用 429 上撞满重试:让 agy-wire 连续 3 次就判内容拦截(见 prompt_suspect)。
    // 键 = 会话键 + 最后一轮输入的指纹(原样重发对得上,往后聊的新一轮不算)。
    let last_fp = params["turns"].as_array().and_then(|t| t.last()).and_then(|t| t["fp"].as_str()).unwrap_or("").to_string();
    let suspect_key = crate::prompt_suspect::request_key(&conv_key, &last_fp);
    let suspect = crate::prompt_suspect::is_suspect(suspect_key.as_deref(), Instant::now())
        && match crate::prompt_suspect::flag_allowed(&upstream_model, Instant::now()) {
            Ok(()) => true,
            Err(reason) => {
                tracing::warn!(account = %account_id, conv = %conv_prefix(&conv_key), model = %upstream_model, reason, "agy 同一请求上一轮通用 429 撞满,但保险按住,本轮不带可疑标记");
                false
            }
        };
    if suspect {
        params["suspectBlock"] = json!(true);
        tracing::info!(account = %account_id, conv = %conv_prefix(&conv_key), "agy 同一请求上一轮通用 429 撞满,本轮带可疑标记");
    }

    let (ev_tx, mut ev_rx) = mpsc::channel::<SessionTurnEvent>(512);
    daemon.active_sessions.lock().insert(
        route_id.clone(),
        ActiveSessionRouting {
            ev_tx: ev_tx.clone(),
            builtin_xlate: BuiltinXlate::from_tools(&[]),
            allow_builtin_web_search: false,
            workspace: daemon.empty_cwd.clone(),
            home_dir: daemon.home_dir.clone(),
            allowed_read_prefixes: Vec::new(),
            protected_paths: Vec::new(),
        },
    );
    let mut guard = WireRouteGuard { daemon: daemon.clone(), route_id: route_id.clone(), finished: false };
    {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            let res = daemon.call_rpc("_wire/chat", params, WIRE_RPC_TIMEOUT, RequestDelivery::Submitted).await;
            let _ = ev_tx.send(SessionTurnEvent::PromptFinished(res)).await;
        });
    }

    // 首个产出之前出的错直接返回 Err(同 ACP 路径)。
    //
    // 谷歌回 429 等可重试错误时,agy-wire 在**同一个号**上照官方 agy 的节奏重试(6 次,约 2.5 分钟,
    // 见 agy-wire `ccpa.go` 的 retry*),这里只把重试提示记日志、不转发、不掐断:用完重试它自己会报错,
    // 由 `PromptFinished(Err)` 走 soften_after_retries 交回。
    // 2026-11-23 之前这里在首次重试 30 秒后就取消、回 529:当天 617 次 429 里 276 次在同号 14 秒(p90)
    // 内自己恢复,另 341 次被 30 秒掐断,其中不少多等一会儿就能过;用户也明确不要换号
    // (会把请求扩散到别的号致封、上下文缓存全冷)。总上限仍是 WIRE_FIRST_OUTPUT_DEADLINE。
    let mut prefetched: VecDeque<SessionTurnEvent> = VecDeque::new();
    let mut last_notice = String::new();
    let started = Instant::now();
    loop {
        let first_left = WIRE_FIRST_OUTPUT_DEADLINE.saturating_sub(started.elapsed());
        let next = match tokio::time::timeout(first_left, ev_rx.recv()).await {
            Ok(ev) => ev,
            Err(_) if !last_notice.is_empty() => {
                tracing::warn!(account = %account_id, wait_secs = WIRE_FIRST_OUTPUT_DEADLINE.as_secs(), "agy 协议模式上游一直在重试、始终没出字,取消本轮并按过载交回");
                return Err(retry_exhausted_error(&account_id, &last_notice));
            }
            Err(_) => {
                tracing::warn!(account = %account_id, wait_secs = WIRE_FIRST_OUTPUT_DEADLINE.as_secs(), "agy 协议模式长时间没有任何产出(上游挂住),取消本轮并按过载交回");
                return Err(first_output_timeout_error(&account_id));
            }
        };
        match next {
            None => {
                return Err(UpstreamError::network("agy-wire 事件通道意外关闭").with_delivery(RequestDelivery::Unknown));
            }
            Some(SessionTurnEvent::UpstreamRetry(n)) => {
                tracing::info!(account = %account_id, notice = %truncate_diag(&n, 300), "agy 协议模式上游重试中(同号继续等,提示不转发给客户端)");
                last_notice = n;
            }
            Some(SessionTurnEvent::PromptFinished(Err(e))) => {
                guard.finished = true;
                let attempts = attempts_of(&e.message);
                // 带可疑标记的请求被 agy-wire 判成内容拦截:计入熔断;熔断已满就降回 529(疑似上游整体异常)。
                if suspect && e.kind == UpstreamErrorKind::ContentFiltered && e.message.contains(PROMPT_BLOCKED_MARK) {
                    if let Err(reason) = crate::prompt_suspect::record_escalation(Instant::now()) {
                        tracing::warn!(account = %account_id, conv = %conv_prefix(&conv_key), reason, "agy 可疑标记判出内容拦截,但熔断已满,降回过载");
                        return Err(UpstreamError::new(UpstreamErrorKind::Overloaded, e.message)
                            .with_status(529)
                            .with_delivery(RequestDelivery::Submitted));
                    }
                    tracing::warn!(account = %account_id, conv = %conv_prefix(&conv_key), model = %upstream_model, "agy 可疑标记请求被判内容拦截");
                }
                if e.kind == UpstreamErrorKind::RateLimited && crate::prompt_suspect::is_full_generic_round(&e.message) {
                    use crate::prompt_suspect::RoundVerdict;
                    let verdict = crate::prompt_suspect::on_full_round(suspect_key.as_deref(), &upstream_model, suspect, Instant::now());
                    let conv = conv_prefix(&conv_key);
                    match verdict {
                        RoundVerdict::Block { rounds } => {
                            tracing::warn!(account = %account_id, conv = %conv, rounds, model = %upstream_model, "agy 同一请求又在通用 429 上撞满一轮,判内容被上游风控拦截");
                            return Err(prompt_blocked_error(format!("{} | 同一请求第 {rounds} 轮通用 429 撞满重试(conv={conv})", e.message)));
                        }
                        RoundVerdict::Held { rounds, reason } => {
                            tracing::warn!(account = %account_id, conv = %conv, rounds, model = %upstream_model, reason, "agy 同一请求又撞满一轮,但保险按住,照旧按过载交回");
                        }
                        RoundVerdict::Overloaded { rounds } => {
                            tracing::warn!(account = %account_id, conv = %conv, rounds, suspect, model = %upstream_model, "agy 通用 429 在同号撞满一轮重试,按过载交回并记下这条请求");
                        }
                    }
                }
                let e = if attempts > 1 { soften_after_retries(e) } else { e };
                return Err(vet_auth_error(&pool, &account, e).await);
            }
            Some(ev @ SessionTurnEvent::StepUsage(_)) => prefetched.push_back(ev),
            Some(ev) => {
                prefetched.push_back(ev);
                break;
            }
        }
    }
    // 出字了:记下这个模型此刻可用;之前那轮撞满是真限流,别冤枉这条请求。
    if crate::prompt_suspect::on_answered(suspect_key.as_deref(), &upstream_model, Instant::now()) {
        tracing::info!(account = %account_id, conv = %conv_prefix(&conv_key), "agy 请求通用 429 后正常出字,清除可疑记录");
    }

    let (out_tx, out_rx) = mpsc::channel::<Result<StreamItem, UpstreamError>>(256);
    let pump = WirePump {
        daemon: daemon.clone(),
        account_id: account_id.clone(),
        conv: base_conversation_id,
        client_model_name,
        emit_thinking,
        sig_key,
        mcp_to_orig,
        builtin_xlate,
        sim,
        sim_key,
        sim_fps: Some(sim_fps),
        model: upstream_model,
        pool,
        account: account.clone(),
    };
    tokio::spawn(async move {
        pump.run(prefetched, ev_rx, &out_tx, &mut guard).await;
    });
    Ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(out_rx)))
}

struct WirePump {
    daemon: Arc<AgyAccountDaemon>,
    account_id: String,
    conv: String,
    client_model_name: String,
    emit_thinking: bool,
    sig_key: [u8; 32],
    mcp_to_orig: HashMap<String, String>,
    builtin_xlate: BuiltinXlate,
    sim: crate::cache_sim::SimResult,
    sim_key: String,
    sim_fps: Option<Vec<crate::cache_sim::MsgFingerprint>>,
    model: String,
    pool: Arc<AgyDaemonPool>,
    account: Arc<Account>,
}

impl WirePump {
    async fn run(
        mut self,
        mut prefetched: VecDeque<SessionTurnEvent>,
        mut ev_rx: mpsc::Receiver<SessionTurnEvent>,
        out_tx: &mpsc::Sender<Result<StreamItem, UpstreamError>>,
        guard: &mut WireRouteGuard,
    ) {
        let msg_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
        if send_sse(out_tx, "message_start", json!({
            "type": "message_start",
            "message": {
                "id": msg_id, "type": "message", "role": "assistant", "model": self.client_model_name,
                "content": [], "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 0, "output_tokens": 0, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
            }
        })).await.is_err() {
            return;
        }
        let mut open_block = OpenBlockKind::None;
        let mut next_block_idx: usize = 0;
        let mut emitted_chars: usize = 0;
        let mut text_scrubber = TextLeakScrubber::new(self.daemon.sandbox_prefixes().to_vec());
        let mut step_used: Option<u64> = None;
        let mut usage_events: u32 = 0;

        loop {
            let ev = match prefetched.pop_front() {
                Some(ev) => ev,
                None => match ev_rx.recv().await {
                    Some(ev) => ev,
                    None => {
                        let _ = out_tx.send(Err(UpstreamError::network("agy-wire 事件通道意外关闭").with_delivery(RequestDelivery::Submitted))).await;
                        return;
                    }
                },
            };
            match ev {
                SessionTurnEvent::ThoughtChunk(t) => {
                    if self.emit_thinking {
                        emitted_chars += t.len();
                        if emit_thought_chunk(out_tx, &mut open_block, &mut next_block_idx, &t).await.is_err() {
                            return;
                        }
                    }
                }
                SessionTurnEvent::TextChunk(t) => {
                    let clean = text_scrubber.push(&t);
                    emitted_chars += t.len();
                    if !clean.is_empty() && emit_text_chunk(out_tx, &mut open_block, &mut next_block_idx, &clean).await.is_err() {
                        return;
                    }
                }
                SessionTurnEvent::StepUsage(u) => {
                    usage_events += 1;
                    step_used = Some(max_step_used(step_used, u));
                }
                SessionTurnEvent::UpstreamRetry(n) => {
                    tracing::info!(account = %self.account_id, notice = %truncate_diag(&n, 300), "agy 协议模式流中上游重试(提示不转发给客户端)");
                }
                SessionTurnEvent::PromptFinished(Ok(val)) => {
                    guard.finished = true;
                    self.finish(val, out_tx, &mut open_block, &mut next_block_idx, &mut text_scrubber, emitted_chars, step_used, usage_events).await;
                    return;
                }
                SessionTurnEvent::PromptFinished(Err(e)) => {
                    guard.finished = true;
                    let e = vet_auth_error(&self.pool, &self.account, e).await;
                    let _ = out_tx.send(Err(e)).await;
                    return;
                }
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish(
        &mut self,
        val: Value,
        out_tx: &mpsc::Sender<Result<StreamItem, UpstreamError>>,
        open_block: &mut OpenBlockKind,
        next_block_idx: &mut usize,
        text_scrubber: &mut TextLeakScrubber,
        emitted_chars: usize,
        step_used: Option<u64>,
        usage_events: u32,
    ) {
        let signature = val.get("signature").and_then(Value::as_str).unwrap_or("").to_string();
        let call_meta: BTreeMap<String, wire_sig::CallMeta> = val
            .get("callMeta")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        // 签名包:思考块还开着就补进去;已关了(正文开始过)就另起一个空思考块带上
        if self.emit_thinking && (!signature.is_empty() || !call_meta.is_empty()) {
            let wrapped = wire_sig::wrap(&self.sig_key, &wire_sig::Payload { sig: signature, calls: call_meta });
            if *open_block != OpenBlockKind::Thinking {
                if close_open_block_flushing(out_tx, open_block, next_block_idx, text_scrubber).await.is_err() {
                    return;
                }
                if send_sse(out_tx, "content_block_start", json!({
                    "type": "content_block_start", "index": *next_block_idx,
                    "content_block": {"type": "thinking", "thinking": ""}
                })).await.is_err() {
                    return;
                }
                *open_block = OpenBlockKind::Thinking;
            }
            if send_sse(out_tx, "content_block_delta", json!({
                "type": "content_block_delta", "index": *next_block_idx,
                "delta": {"type": "signature_delta", "signature": wrapped}
            })).await.is_err() {
                return;
            }
        }
        if close_open_block_flushing(out_tx, open_block, next_block_idx, text_scrubber).await.is_err() {
            return;
        }

        // 工具调用 → 客户端 tool_use(MCP 短名还原成客户端原名;内置工具翻译成客户端工具)
        let mut tool_uses = 0usize;
        for c in val.get("toolCalls").and_then(Value::as_array).cloned().unwrap_or_default() {
            let id = c.get("id").and_then(Value::as_str).unwrap_or("");
            let name = c.get("name").and_then(Value::as_str).unwrap_or("");
            let input = c.get("input").cloned().unwrap_or_else(|| json!({}));
            let builtin = c.get("builtin").and_then(Value::as_bool).unwrap_or(false);
            let (client_name, client_input) = if builtin {
                match self.builtin_xlate.translate(name, &input) {
                    Some(x) => x,
                    None => {
                        tracing::info!(account = %self.account_id, agy_tool = name, "agy 协议模式:内置工具翻译不成客户端工具,本次不下发(agy-wire 本应先拦下并当轮写回;走到这里说明两边判定不一致)");
                        continue;
                    }
                }
            } else {
                (self.mcp_to_orig.get(name).cloned().unwrap_or_else(|| name.to_string()), input)
            };
            if emit_tool_use_block(out_tx, next_block_idx, id, &client_name, &client_input.to_string()).await.is_err() {
                return;
            }
            tool_uses += 1;
        }
        if *next_block_idx == 0 {
            // 空收尾保底一个空 text 块,保证 Anthropic 消息结构合法
            let _ = send_sse(out_tx, "content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})).await;
            let _ = send_sse(out_tx, "content_block_stop", json!({"type": "content_block_stop", "index": 0})).await;
        }

        let raw_stop = val.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn");
        let stop_reason = match (tool_uses > 0, raw_stop) {
            (true, _) => "tool_use",
            (false, "max_tokens") => "max_tokens",
            _ => "end_turn",
        };
        let acp_usage: AcpTurnUsage = val.get("usage").cloned().and_then(|u| serde_json::from_value(u).ok()).unwrap_or_default();
        let est_out = ((emitted_chars as u64) / 4).max(1);
        let up = finished_upstream(Some(&acp_usage), 0, step_used, est_out, usage_events);
        // 直连谷歌:上游数字精确,缓存 0 就是没命中,不再按本地模拟补(见 `settle_usage_exact`)。
        let usage = crate::cache_sim::settle_usage_exact(up, self.sim, est_out);
        // 记下本轮「本地估算 → 谷歌实际」,下一轮按真实比例拦超长(见 `ctx_calib`)。
        crate::ctx_calib::observe(&self.conv, &self.model, self.sim.total_tokens, usage.input_tokens);
        if let Some(fps) = self.sim_fps.take() {
            crate::cache_sim::commit(&self.sim_key, &self.model, fps);
        }
        let mode = val.get("mode").and_then(Value::as_str).unwrap_or("").to_string();
        // agy-wire 的 stderr 在网关里是 debug 级,线上看不到;结束原因和两类自动重来的次数随结果带回来在这里记
        let finish = val.get("finishReason").and_then(Value::as_str).unwrap_or("");
        let empty_retries = val.get("emptyRetries").and_then(Value::as_u64).unwrap_or(0);
        let bad_tool_retries = val.get("badToolRetries").and_then(Value::as_u64).unwrap_or(0);
        tracing::info!(
            account = %self.account_id,
            conv = %self.conv,
            mode = %mode,
            stop = stop_reason,
            finish,
            empty_retries,
            bad_tool_retries,
            tool_uses,
            input = usage.input_tokens,
            cache_read = usage.cache_read_tokens,
            output = usage.output_tokens,
            "agy 协议模式本轮完成"
        );
        // 缓存计费诊断(2026-11-24):入库的真实缓存为 0 时分不清是「上游真实未命中」(full)
        // 还是「本步 agy 内部调了多次模型、只拿到总量」(total_only)。这里把上游原始用量、
        // 结算类别和本地模拟值一并记下,用来核对上游返回与我们计费的差距。只记数字,不记报文。
        tracing::info!(
            account = %self.account_id,
            conv = %self.conv,
            model = %self.model,
            up = up.kind(),
            usage_events,
            step_used = step_used.unwrap_or(0),
            up_in = acp_usage.input_tokens,
            up_cr = acp_usage.cached_read_tokens,
            up_cw = acp_usage.cached_write_tokens,
            up_out = acp_usage.output_tokens,
            up_thought = acp_usage.thought_tokens,
            up_total = acp_usage.total_tokens,
            billed_in = usage.input_tokens,
            billed_cr = usage.cache_read_tokens,
            billed_cw = usage.cache_creation_tokens,
            billed_out = usage.output_tokens,
            est_out,
            real_cr = usage.real_cache_read_tokens,
            sim_cr = self.sim.cache_read_tokens,
            sim_total = self.sim.total_tokens,
            "agy 缓存计费诊断"
        );
        let _ = out_tx.send(Ok(StreamItem::Usage(usage.clone()))).await;
        let _ = send_sse(out_tx, "message_delta", json!({
            "type": "message_delta",
            "delta": {"stop_reason": stop_reason, "stop_sequence": null},
            "usage": crate::cache_sim::chat_usage_to_sse_delta(&usage)
        })).await;
        let _ = send_sse(out_tx, "message_stop", json!({"type": "message_stop"})).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> [u8; 32] {
        wire_sig::key_for_refresh_token("rt-test")
    }

    #[test]
    fn 轮次整理_工具往返与签名回收() {
        let k = key();
        let mut p = wire_sig::Payload { sig: "GSIG".into(), ..Default::default() };
        p.calls.insert("toolu_1".into(), wire_sig::CallMeta { summary: "List".into(), gem_id: "call_9".into() });
        let wrapped = wire_sig::wrap(&k, &p);
        let msgs = vec![
            json!({"role": "user", "content": "do it"}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "plan", "signature": wrapped},
                {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "a.txt"},
                {"type": "text", "text": "also check b"}
            ]}),
        ];
        let map: HashMap<String, String> = [("Bash".to_string(), "Bash".to_string())].into();
        let turns = build_turns(&msgs, "SYS", &map, &k);
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[0].kind, "user");
        assert!(turns[0].text.starts_with("<client_system_instructions>\nSYS"), "首条用户输入带客户端系统提示");
        assert!(turns[0].text.ends_with("do it"));
        assert_eq!(turns[1].signature, "GSIG");
        assert_eq!(turns[1].call_meta["toolu_1"].gem_id, "call_9");
        assert_eq!(turns[1].thinking, "plan");
        assert_eq!(turns[2].kind, "results");
        let r = serde_json::to_string(&turns[2].results).unwrap();
        assert!(r.contains("[User follow-up note]: also check b"), "同组文字并进最后一个结果");
        // 指纹稳定、内容变了就变
        let again = build_turns(&msgs, "SYS", &map, &k);
        assert_eq!(turns[1].fp, again[1].fp);
        let other = build_turns(&msgs, "SYS2", &map, &k);
        assert_ne!(turns[0].fp, other[0].fp);
    }

    #[test]
    fn 同一助手轮里两个不同签名包标记证据冲突() {
        let k = key();
        let a = wire_sig::wrap(&k, &wire_sig::Payload { sig: "SIG-A".into(), ..Default::default() });
        let b = wire_sig::wrap(&k, &wire_sig::Payload { sig: "SIG-B".into(), ..Default::default() });
        let map: HashMap<String, String> = HashMap::new();
        let turn = |blocks: Vec<Value>| {
            let msgs = vec![
                json!({"role": "user", "content": "q"}),
                json!({"role": "assistant", "content": blocks}),
                json!({"role": "user", "content": "next"}),
            ];
            build_turns(&msgs, "", &map, &k).remove(1)
        };
        let one = turn(vec![json!({"type": "thinking", "thinking": "t", "signature": a.clone()}), json!({"type": "text", "text": "A"})]);
        assert!(!one.evidence_conflict);
        let dup = turn(vec![
            json!({"type": "thinking", "thinking": "t", "signature": a.clone()}),
            json!({"type": "thinking", "thinking": "", "signature": a.clone()}),
        ]);
        assert!(!dup.evidence_conflict, "同一个包重复出现不算冲突");
        let mixed = turn(vec![
            json!({"type": "thinking", "thinking": "t", "signature": a.clone()}),
            json!({"type": "text", "text": "A"}),
            json!({"type": "thinking", "thinking": "", "signature": b}),
        ]);
        assert!(mixed.evidence_conflict, "两个不同输出的签名包拼在一轮里要标冲突");
        // 同一签名:一个带 calls、一个不带(完整包 + 精简回传)不算冲突,分在两条消息里也一样
        let mut full = wire_sig::Payload { sig: "SIG-A".into(), ..Default::default() };
        full.calls.insert("toolu_1".into(), wire_sig::CallMeta { summary: "S".into(), gem_id: "g1".into() });
        let full_w = wire_sig::wrap(&k, &full);
        let compat = turn(vec![
            json!({"type": "thinking", "thinking": "t", "signature": a.clone()}),
            json!({"type": "thinking", "thinking": "", "signature": full_w.clone()}),
        ]);
        assert!(!compat.evidence_conflict, "同签名完整包 + 精简包不算冲突");
        assert_eq!(compat.call_meta["toolu_1"].gem_id, "g1");
        let msgs2 = vec![
            json!({"role": "user", "content": "q"}),
            json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "t", "signature": full_w}]}),
            json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "", "signature": a.clone()}, {"type": "text", "text": "A"}]}),
            json!({"role": "user", "content": "next"}),
        ];
        assert!(!build_turns(&msgs2, "", &map, &k).remove(1).evidence_conflict, "分在两条连续 assistant 消息里也不算冲突");
        // 同一个调用 id 的元信息不同:来自不同输出,算冲突
        let mut other = wire_sig::Payload { sig: "SIG-A".into(), ..Default::default() };
        other.calls.insert("toolu_1".into(), wire_sig::CallMeta { summary: "S".into(), gem_id: "g2".into() });
        let clash = turn(vec![
            json!({"type": "thinking", "thinking": "t", "signature": wire_sig::wrap(&k, &full)}),
            json!({"type": "thinking", "thinking": "", "signature": wire_sig::wrap(&k, &other)}),
        ]);
        assert!(clash.evidence_conflict, "同一调用 id 元信息不同要标冲突");
        assert_eq!(mixed.signature, "SIG-B");
        // 没有冲突时不序列化这个字段,正常轮次的指纹与改动前一致
        let v = serde_json::to_value(&one).unwrap();
        assert!(v.get("evidenceConflict").is_none());
        assert_eq!(serde_json::to_value(&mixed).unwrap()["evidenceConflict"], true);
    }

    #[test]
    fn 别的号或别家签名不回收() {
        let other = wire_sig::wrap(&wire_sig::key_for_refresh_token("rt-other"), &wire_sig::Payload { sig: "X".into(), ..Default::default() });
        let msgs = vec![
            json!({"role": "user", "content": "q"}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t", "signature": other},
                {"type": "thinking", "thinking": "t2", "signature": "ErUBCkYICBgCIkD_ANTHROPIC"},
                {"type": "text", "text": "a"}
            ]}),
            json!({"role": "user", "content": "q2"}),
        ];
        let turns = build_turns(&msgs, "", &HashMap::new(), &key());
        assert!(turns[1].signature.is_empty());
        assert!(turns[0].text == "q", "无客户端系统提示时不加包装");
    }

    /// 契约 fixture:网关真实整理代码产出的 `_wire/chat` 参数,供 agy-wire 的 Go 测试读取
    /// (`WIRE_FIXTURE_OUT=<路径> cargo test -p gw-agy wire_contract_fixture` 重新生成)。
    #[test]
    fn wire_contract_fixture() {
        let account: Account = serde_json::from_value(json!({
            "account_id": "agy-test", "provider": "agy", "refresh_token": "rt-test"
        }))
        .unwrap();
        let k = wire_sig::key_for_refresh_token("rt-test");
        let mut p = wire_sig::Payload { sig: "GSIG".into(), ..Default::default() };
        p.calls.insert("toolu_1".into(), wire_sig::CallMeta { summary: "List files".into(), gem_id: "call_9".into() });
        let mut body = json!({
            "system": [{"type": "text", "text": "You are a CLI."}],
            "tools": [{"name": "Bash", "description": "Run a command", "input_schema": {
                "type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "list files"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "plan", "signature": wire_sig::wrap(&k, &p)},
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1",
                    "content": [{"type": "text", "text": "a.txt"}], "is_error": false}]}
            ]
        });
        let built = build_wire_params(&mut body, &account, "conv-k", "gemini-3.8-flash-high", false,
            &crate::context::ContextPolicies::default(), "/w", "route-1",
            gw_core::clients::ClientSystemPolicy::DropUnknown).unwrap();
        let turns = built.params["turns"].as_array().unwrap();
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[1]["signature"], "GSIG");
        assert_eq!(turns[1]["callMeta"]["toolu_1"]["s"], "List files");
        assert_eq!(turns[0]["images"][0]["MimeType"], "image/png");
        assert_eq!(turns[2]["results"][0]["content"][0]["type"], "text");
        assert_eq!(built.params["tools"][0]["name"], "Bash");
        if let Ok(path) = std::env::var("WIRE_FIXTURE_OUT") {
            std::fs::write(path, serde_json::to_vec_pretty(&built.params).unwrap()).unwrap();
        }
    }

    /// 2026-11-22:Codex 桌面版身份句让 gemini-4-carbon 一律 429,协议模式首条输入里要换成中性说法。
    /// 12-11 起 Codex(认不出的客户端)默认不发系统提示;这里按全局设定 keep 来跑,验证改写本身仍然生效。
    #[test]
    fn 协议模式首条输入里的客户端身份句被固定替换() {
        let account: Account = serde_json::from_value(json!({
            "account_id": "agy-test", "provider": "agy", "refresh_token": "rt-test"
        }))
        .unwrap();
        let build = |extra_turns: bool| {
            let mut msgs = vec![json!({"role": "user", "content": "看看项目结构"})];
            if extra_turns {
                msgs.push(json!({"role": "assistant", "content": "好的"}));
                msgs.push(json!({"role": "user", "content": "继续"}));
            }
            let mut body = json!({
                "system": [{"type": "text", "text": "You are Codex, a coding agent based on GPT-5. Work carefully."}],
                "messages": msgs
            });
            let built = build_wire_params(&mut body, &account, "conv-k", "gemini-4-carbon-high", false,
                &crate::context::ContextPolicies::default(), "/w", "route-1",
                gw_core::clients::ClientSystemPolicy::KeepAll).unwrap();
            built.params["turns"][0]["text"].as_str().unwrap().to_string()
        };
        let first = build(false);
        assert!(first.starts_with("<client_system_instructions>\nYou are a coding agent. Work carefully."), "{first}");
        assert!(!first.contains("Codex"), "{first}");
        assert_eq!(build(true), first, "续轮时首条输入逐字节不变,缓存前缀稳定");
    }

    fn first_turn_text(body: Value, system_policy: gw_core::clients::ClientSystemPolicy) -> String {
        let account: Account =
            serde_json::from_value(json!({"account_id": "agy-test", "provider": "agy", "refresh_token": "rt-test"}))
                .unwrap();
        let mut body = body;
        let built = build_wire_params(&mut body, &account, "conv-k", "gemini-4-neon-high", false,
            &crate::context::ContextPolicies::default(), "/w", "route-1", system_policy).unwrap();
        built.params["turns"][0]["text"].as_str().unwrap().to_string()
    }

    /// 12-11 用户定:认不出的客户端系统提示一律不发上游(既是反代特征,又让首条输入每轮变、缓存全丢)。
    #[test]
    fn 认不出的客户端系统提示不进首条输入() {
        let body = || json!({
            "system": [{"type": "text", "text": "You are a helpful translator. Status: 3 files open."}],
            "messages": [{"role": "user", "content": "翻译这段话"}]
        });
        let t = first_turn_text(body(), gw_core::clients::ClientSystemPolicy::DropUnknown);
        assert_eq!(t, "翻译这段话", "认不出的客户端:首条输入只有用户原话");
        let kept = first_turn_text(body(), gw_core::clients::ClientSystemPolicy::KeepAll);
        assert!(kept.starts_with("<client_system_instructions>\nYou are a helpful translator."), "{kept}");
        assert!(kept.ends_with("翻译这段话"), "{kept}");
    }

    #[test]
    fn 认得出的客户端照旧保留系统提示() {
        let dsh = first_turn_text(json!({
            "system": "You are an AI agent powered by DeepSeek Harness. Be concise.",
            "messages": [{"role": "user", "content": "看看项目"}]
        }), gw_core::clients::ClientSystemPolicy::DropUnknown);
        // 保留(产品身份句照旧被改写规则换成中性说法)
        assert!(dsh.starts_with("<client_system_instructions>\nYou are an AI agent") && dsh.contains("Be concise."), "{dsh}");
        // pi:没有 top-level system,系统提示在第一条 assistant 之前的 developer 消息里
        let pi = first_turn_text(json!({
            "messages": [{"role": "user", "content": "..."}, {"role": "developer", "content": "PI-RULES"},
                         {"role": "user", "content": "首句"}]
        }), gw_core::clients::ClientSystemPolicy::DropUnknown);
        // pi 的 developer 排在 `...` 占位之后,按既有归一化并进首条输入的 [System note](仍在用户输入里)
        assert!(pi.contains("PI-RULES"), "{pi}");
        let cc = first_turn_text(json!({
            "system": [{"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1;"},
                       {"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude.\nCC-RULES"}],
            "messages": [{"role": "user", "content": "hi"}]
        }), gw_core::clients::ClientSystemPolicy::DropUnknown);
        assert!(cc.contains("CC-RULES"), "{cc}");
    }

    #[test]
    fn 重试次数解析() {
        assert_eq!(attempts_of("RESOURCE_EXHAUSTED (code 429): x [attempts=5]"), 5);
        assert_eq!(attempts_of("unknown model: x"), 1);
    }
}
