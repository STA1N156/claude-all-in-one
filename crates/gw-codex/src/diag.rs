//! Codex 降级诊断(2026-11-24 起)。
//!
//! 上游自 2026-09-23 起把降级藏了起来:回包 `response.model` 照写请求的模型名,单看它
//! 判断不了是否被换了模型。这里按请求收集线索,收尾时记一行 info 日志,事后按账号 / 模型 / 时段汇总。
//!
//! **口径以官方 Codex 客户端源码为准**(openai/codex `codex-api/src/sse/responses.rs`、
//! `core/src/session/mod.rs`,2026-11-25 核对):
//! - **改道(真降级)**:服务端报告的实际模型 `openai-model`。HTTP 在响应头里;WebSocket 在
//!   `response.metadata` 等事件的 `headers`(或 `response.headers`)里。与请求模型不同时,官方客户端
//!   发 `ModelReroute`(原因 `HighRiskCyberActivity`)。日志字段 `server_model` / `rerouted`。
//! - **安全缓冲(不是降级)**:`x-codex-safety-buffering-*` 响应头与事件级 `safety_buffering`。
//!   值为 `false` 表示这个号已在检查名单里、本段没被扣;为对象 `{use_cases, reasons, retry_model}`
//!   时表示这段输出正被额外安全检查扣着(用的仍是真模型,只是慢),客户端会提示「可改用更快但
//!   能力较弱的模型重试」。日志字段 `safety_buffering`(完成事件上的布尔)与 `sb_engaged` 等。
//! - **建议认证**:`response.metadata.metadata.openai_verification_recommendation`
//!   (如 `trusted_access_for_cyber`),日志字段 `verification`。
//!
//! 其余:白名单响应头(值只收模型名 / 开关的字符集)、`x-codex-turn-state` 只记长度、
//! 实际推理档、首字与出字速度、上游用量。只记数字、模型名与开关,不记报文与令牌。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::Deserialize;
use serde_json::Value;

use crate::transport::stream::Usage;

/// 只记这几个响应头(精确名,小写)。按名字关键词筛会把名字凑巧含 model/buffer 的令牌类头带进日志。
const HEADER_WHITELIST: [&str; 4] = [
    "x-codex-safety-buffering-enabled",
    "x-codex-safety-buffering-faster-model",
    "openai-model",
    "x-openai-model",
];
const TURN_STATE_HEADER: &str = "x-codex-turn-state";
/// 白名单头 / 事件里取出的短值的长度上限:模型名、开关、原因代号不会更长。
const SHORT_VALUE_MAX: usize = 64;
/// 列表类字段(use_cases / reasons / verification)最多记几项。
const LIST_MAX: usize = 4;

/// 结构化的静默降智观测快照，供 `provider.rs` / `worker/native.rs` 写入 `RequestLog` 与调度告警。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CodexDiagSnapshot {
    pub requested_model: String,
    pub response_model: Option<String>,
    pub server_model: Option<String>,
    pub rerouted: bool,
    pub effort_req: Option<String>,
    pub effort_resp: Option<String>,
    pub service_tier: Option<String>,
    pub incomplete_details: Option<String>,
    pub safety_buffering: Option<bool>,
    pub sb_engaged: u32,
    pub sb_released: u32,
    pub sb_malformed: u32,
    pub sb_use_cases: Option<String>,
    pub sb_reasons: Option<String>,
    pub sb_retry_model: Option<String>,
    pub verification: Option<String>,
    pub moderation_metadata: Option<String>,
    pub reasoning_removals: Option<String>,
    pub reasoning_output_tokens: Option<u64>,
    pub output_tokens: u64,
    pub tps: Option<f64>,
    pub ttft_ms: u64,
    pub total_ms: u64,
    pub end: &'static str,
    pub user_risk: bool,
    pub zero_reasoning_collapse: bool,
    pub refusal_reason: Option<String>,
}

impl CodexDiagSnapshot {
    pub fn to_native_diagnostics(&self) -> gw_core::provider::NativeDiagnostics {
        let observed_terminal = matches!(self.end, "completed" | "incomplete")
            || self.rerouted
            || self.safety_buffering.is_some()
            || self.sb_engaged > 0
            || self.user_risk
            || self.zero_reasoning_collapse;
        gw_core::provider::NativeDiagnostics {
            reasoning_output_tokens: self.reasoning_output_tokens,
            safety_buffering: self.safety_buffering,
            sb_engaged: self.sb_engaged,
            sb_reasons: self.sb_reasons.clone(),
            service_tier: self.service_tier.clone(),
            effort_req: self.effort_req.clone(),
            effort_resp: self.effort_resp.clone(),
            rerouted: self.rerouted,
            tps: self.tps,
            incomplete_reason: self.incomplete_details.clone(),
            is_user_risk: self.user_risk,
            is_zero_reasoning_collapse: self.zero_reasoning_collapse,
            observed_terminal,
            refusal_reason: self.refusal_reason.clone(),
        }
    }
}

#[derive(Debug)]
pub struct CodexDiag {
    started: Instant,
    requested_model: String,
    first_output: Option<Instant>,
    headers: Vec<(String, String)>,
    turn_state_len: usize,
    response_model: Option<String>,
    safety_buffering: Option<bool>,
    effort: Option<String>,
    service_tier: Option<String>,
    incomplete_details: Option<String>,
    reasoning_output_tokens: Option<u64>,
    output_tokens: u64,
    end: &'static str,
    /// 握手 / HTTP 响应头里的 `openai-model`。WebSocket 复用连接时它是**连接级旧值**,
    /// 收尾只在 HTTP 传输下采信(官方:HTTP 以响应头为准,WebSocket 以本轮事件为准)。
    handshake_model: Option<String>,
    /// 本轮事件里最后一次出现的合法服务端模型。
    event_model: Option<String>,
    /// 本轮事件里**曾经**出现过与请求不同的服务端模型(单调置位:官方每收到一个
    /// 服务端模型信号就比较一次,先异后同也算改道过)。
    event_rerouted: bool,
    /// `response.metadata` 顶层 `headers` 里带回的票长度(WebSocket 才有)。
    meta_turn_state_len: usize,
    /// 合法缓冲对象(正在被额外检查扣着)的事件数,口径同官方 `SafetyBuffering` 反序列化。
    sb_engaged: u32,
    /// B20：`response.metadata` 中 `type == "safety_buffering_released"` 释放事件计数。
    sb_released: u32,
    /// 是对象但不合官方结构(缺 use_cases / reasons)的事件数,单独记,不混进 engaged。
    sb_malformed: u32,
    sb_use_cases: Option<String>,
    sb_reasons: Option<String>,
    sb_retry_model: Option<String>,
    verification: Option<String>,
    /// B20：`response.metadata.metadata.openai_chatgpt_moderation_metadata` 脱敏标记（仅 presentation 或 "present"）。
    moderation_metadata: Option<String>,
    /// B20：`response.completed`/`incomplete` 中 `input_transformations` 剥离 reasoning 统计（reason=count,...）。
    reasoning_removals: Option<String>,
    refusal_reason: Option<String>,
    /// 本轮是否产出需客户端执行并续轮的工具调用（`function_call` / `custom_tool_call` /
    /// `local_shell_call` / `tool_search_call` / `computer_call`）。
    has_client_tool_call: bool,
    /// 本轮是否产出显式 `phase == "final_answer"` 的助手终态回答消息。
    has_final_answer: bool,
    /// 供 `Drop` 兜底刷日志用的上下文（客户端提前断连或流中途异常时避免丢弃降智样本）。
    account_id: Option<String>,
    requested_effort: Option<String>,
    /// 本次实际发给上游的线协议 `service_tier`（ChatGPT OAuth 后端在终态回包常固定回显
    /// `"default"` / `"auto"`，此时用于还原实际生效的 Fast / Flex 档位）。
    requested_service_tier: Option<String>,
    transport: Option<String>,
    logged: AtomicBool,
}

impl CodexDiag {
    /// `started` 取发起上游请求之前的时刻(建连 / 预热也算进首字时间与总时长);
    /// `requested_model` 是发给上游的模型名,用来逐个比较服务端模型信号。
    pub fn new(started: Instant, response_headers: &[(String, String)], requested_model: &str) -> Self {
        let mut headers = Vec::new();
        let mut turn_state_len = 0;
        let mut handshake_model = None;
        for (name, value) in response_headers {
            let lower = name.to_ascii_lowercase();
            if lower == TURN_STATE_HEADER {
                turn_state_len = value.len();
            } else if HEADER_WHITELIST.contains(&lower.as_str()) {
                let clean = sanitize_short(value);
                if is_model_header(&lower) && handshake_model.is_none() && clean != INVALID {
                    handshake_model = Some(clean.clone());
                }
                headers.push((lower, clean));
            }
        }
        Self {
            started,
            requested_model: requested_model.to_string(),
            first_output: None,
            headers,
            turn_state_len,
            response_model: None,
            safety_buffering: None,
            effort: None,
            service_tier: None,
            incomplete_details: None,
            reasoning_output_tokens: None,
            output_tokens: 0,
            end: "unfinished",
            handshake_model,
            event_model: None,
            event_rerouted: false,
            meta_turn_state_len: 0,
            sb_engaged: 0,
            sb_released: 0,
            sb_malformed: 0,
            sb_use_cases: None,
            sb_reasons: None,
            sb_retry_model: None,
            verification: None,
            moderation_metadata: None,
            reasoning_removals: None,
            refusal_reason: None,
            has_client_tool_call: false,
            has_final_answer: false,
            account_id: None,
            requested_effort: None,
            requested_service_tier: None,
            transport: None,
            logged: AtomicBool::new(false),
        }
    }

    /// 绑定账号/请求推理档/传输方式，确保流意外 Drop 时仍能输出完整诊断日志。
    pub fn set_context(
        &mut self,
        account_id: impl Into<String>,
        requested_effort: Option<String>,
        transport: impl Into<String>,
    ) {
        self.account_id = Some(account_id.into());
        self.requested_effort = requested_effort;
        self.transport = Some(transport.into());
    }

    /// 记录实际发往上游的 `service_tier`（仅接受已白名单规整的出站值）。
    pub fn set_requested_service_tier(&mut self, tier: Option<String>) {
        self.requested_service_tier = tier
            .map(|t| sanitize_short(&t))
            .filter(|t| !t.is_empty() && t != INVALID);
    }

    /// 逐事件观察:记首个输出增量时刻;带改道 / 缓冲 / 认证线索的事件解析一次;
    /// 终止事件里取模型名、安全缓冲开关、实际推理档、service_tier、incomplete_details 与用量。
    ///
    /// 增量事件很多,先用 [`needs_parse`] 做便宜的子串预筛,命中才整段解析。
    pub fn observe(&mut self, event_type: &str, json: &str) {
        if self.first_output.is_none() && event_type.ends_with(".delta") {
            self.first_output = Some(Instant::now());
        }
        if !needs_parse(event_type, json) {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(json) else { return };
        let canonical_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(event_type);
        self.observe_signals(canonical_type, &value);
        self.observe_refusal(canonical_type, &value);
        if canonical_type == "response.output_item.done" {
            self.observe_output_item(value.get("item"));
        }
        // `response.failed` 在传输层就转成错误了,走不到这里(失败的请求不记诊断)。
        self.end = match canonical_type {
            "response.completed" => "completed",
            "response.incomplete" => "incomplete",
            _ => return,
        };
        let response = value.get("response").unwrap_or(&value);
        self.response_model = response.get("model").and_then(Value::as_str).map(str::to_string);
        self.safety_buffering = response
            .get("safety_buffering")
            .or_else(|| value.get("safety_buffering"))
            .and_then(Value::as_bool);
        self.effort = response
            .pointer("/reasoning/effort")
            .and_then(Value::as_str)
            .map(str::to_string);
        self.service_tier = response
            .get("service_tier")
            .and_then(Value::as_str)
            .map(sanitize_short)
            .filter(|v| v != INVALID);
        self.incomplete_details = response
            .pointer("/incomplete_details/reason")
            .or_else(|| response.get("incomplete_details").filter(|v| v.is_string()))
            .and_then(Value::as_str)
            .map(sanitize_short)
            .filter(|v| v != INVALID);
        let mut has_refusal_output = false;
        if let Some(items) = response.get("output").and_then(Value::as_array) {
            for item in items {
                self.observe_output_item(Some(item));
                if item_has_refusal_content(Some(item)) {
                    has_refusal_output = true;
                }
            }
        }
        if self
            .incomplete_details
            .as_deref()
            .is_some_and(|reason| reason.eq_ignore_ascii_case("content_filter"))
        {
            self.refusal_reason = Some("content_filter".to_owned());
        } else if has_refusal_output {
            self.refusal_reason
                .get_or_insert_with(|| "refusal_content".to_owned());
        }
        if let Some(removals) = parse_reasoning_removals(response) {
            self.reasoning_removals = Some(removals);
        }
        if let Some(usage) = response.get("usage") {
            if let Some(out) = usage.get("output_tokens").and_then(Value::as_u64) {
                self.output_tokens = out;
            }
            if let Some(reasoning) = usage
                .pointer("/output_tokens_details/reasoning_tokens")
                .and_then(Value::as_u64)
            {
                self.reasoning_output_tokens = Some(reasoning);
            }
        }
    }

    /// 改道、缓冲、认证三类线索(与官方客户端同口径,见模块注释)。
    fn observe_signals(&mut self, event_type: &str, value: &Value) {
        // 服务端模型。官方优先级:`response.headers` → 事件顶层 `headers`。
        let model = value
            .get("response")
            .and_then(|r| r.get("headers"))
            .and_then(model_header_value)
            .or_else(|| value.get("headers").and_then(model_header_value));
        if let Some(model) = model.map(|m| sanitize_short(&m)).filter(|m| m != INVALID) {
            if !model.eq_ignore_ascii_case(&self.requested_model) {
                self.event_rerouted = true;
            }
            self.event_model = Some(model);
        }
        let is_metadata = matches!(event_type, "response.metadata" | "codex.response.metadata")
            || matches!(
                value.get("type").and_then(Value::as_str),
                Some("response.metadata" | "codex.response.metadata")
            );
        // 票与逐轮白名单响应头（含 WS `codex.response.metadata` 的 `x-codex-safety-buffering-*` 与
        // `x-codex-turn-state`）从元数据事件的 `headers` / `response.headers` 取。
        if is_metadata {
            if let Some(state) = value
                .get("headers")
                .and_then(|h| header_value(h, &[TURN_STATE_HEADER]))
                .or_else(|| {
                    value
                        .get("response")
                        .and_then(|r| r.get("headers"))
                        .and_then(|h| header_value(h, &[TURN_STATE_HEADER]))
                })
            {
                self.meta_turn_state_len = state.len();
            }
            for headers_obj in [
                value.get("headers"),
                value.get("response").and_then(|r| r.get("headers")),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(map) = headers_obj.as_object() {
                    for (k, v) in map {
                        let lower = k.to_ascii_lowercase();
                        if HEADER_WHITELIST.contains(&lower.as_str()) {
                            if let Some(raw_val) = json_first_string(v) {
                                let clean = sanitize_short(&raw_val);
                                if let Some(existing) =
                                    self.headers.iter_mut().find(|(name, _)| name == &lower)
                                {
                                    existing.1 = clean;
                                } else {
                                    self.headers.push((lower, clean));
                                }
                            }
                        }
                    }
                }
            }
        }
        let metadata = if is_metadata { value.get("metadata") } else { None };
        if let Some(list) = metadata
            .and_then(|m| m.get("openai_verification_recommendation"))
            .and_then(short_list)
        {
            self.verification = Some(list);
        }
        // B20：对齐官方 `codex-api/src/sse/responses.rs:270-280` 解析 `openai_chatgpt_moderation_metadata`
        // （仅记录白名单脱敏后的 presentation 枚举或 "present"，严禁记原始文本）。
        if let Some(mod_meta) = metadata
            .and_then(|m| m.get("openai_chatgpt_moderation_metadata"))
            .filter(|v| !v.is_null())
        {
            let tag = mod_meta
                .get("presentation")
                .and_then(Value::as_str)
                .map(sanitize_short)
                .filter(|s| s != INVALID)
                .unwrap_or_else(|| "present".to_owned());
            self.moderation_metadata = Some(tag);
        }
        // B20：对齐官方 `codex-api/src/sse/responses.rs:292-299` 解析 `safety_buffering_released`。
        if value.get("safety_buffering").is_none()
            && metadata
                .and_then(|m| m.get("type"))
                .and_then(Value::as_str)
                == Some("safety_buffering_released")
        {
            self.sb_released = self.sb_released.saturating_add(1);
            return;
        }
        // 缓冲:顶层字段**存在**(哪怕是 false / null)就只看它,缺失才看元数据(同官方)。
        let buffering = match value.get("safety_buffering") {
            Some(v) => Some(v),
            None => metadata.filter(|m| m.get("type").and_then(Value::as_str) == Some("safety_buffering")),
        };
        let Some(b) = buffering.filter(|b| b.is_object()) else { return };
        // `retry_model` 官方是 `Option<String>`:缺失 / null / 字符串才合法。
        let retry_ok = b.get("retry_model").is_none_or(|v| v.is_null() || v.is_string());
        let (true, Some(use_cases), Some(reasons)) =
            (retry_ok, string_array(b.get("use_cases")), string_array(b.get("reasons")))
        else {
            self.sb_malformed = self.sb_malformed.saturating_add(1);
            return;
        };
        self.sb_engaged = self.sb_engaged.saturating_add(1);
        if let Some(list) = short_list_of(&use_cases) {
            self.sb_use_cases = Some(list);
        }
        if let Some(list) = short_list_of(&reasons) {
            self.sb_reasons = Some(list);
        }
        if let Some(model) = b.get("retry_model").and_then(Value::as_str) {
            self.sb_retry_model = Some(sanitize_short(model));
        }
    }

    /// 采集流内显式模型拒答信号（`response.refusal.*`、输出块/内容块 `type == "refusal"`），
    /// 与安全缓冲（`sb_engaged`）彻底解耦。
    fn observe_refusal(&mut self, canonical_type: &str, value: &Value) {
        if matches!(canonical_type, "response.refusal.delta" | "response.refusal.done") {
            self.refusal_reason
                .get_or_insert_with(|| "refusal_event".to_owned());
            return;
        }
        if matches!(
            canonical_type,
            "response.content_part.added" | "response.content_part.done"
        ) && value.pointer("/part/type").and_then(Value::as_str) == Some("refusal")
        {
            self.refusal_reason
                .get_or_insert_with(|| "refusal_content".to_owned());
            return;
        }
        if matches!(
            canonical_type,
            "response.output_item.added" | "response.output_item.done"
        ) && item_has_refusal_content(value.get("item"))
        {
            self.refusal_reason
                .get_or_insert_with(|| "refusal_content".to_owned());
        }
    }

    /// 采集完成态输出条目结构，用于识别客户端工具调用中间轮与终态 `final_answer`。
    fn observe_output_item(&mut self, item: Option<&Value>) {
        let Some(item) = item else {
            return;
        };
        let Some(kind) = item.get("type").and_then(Value::as_str) else {
            return;
        };
        if matches!(
            kind,
            "function_call"
                | "custom_tool_call"
                | "local_shell_call"
                | "tool_search_call"
                | "computer_call"
        ) {
            self.has_client_tool_call = true;
        } else if kind == "message"
            && item
                .get("phase")
                .and_then(Value::as_str)
                .is_some_and(|p| p.eq_ignore_ascii_case("final_answer"))
        {
            self.has_final_answer = true;
        }
    }

    /// 本轮是否为客户端工具调用中间轮（产出需客户端回传结果的工具调用且未产出 `final_answer`）。
    pub fn is_tool_turn(&self) -> bool {
        self.has_client_tool_call && !self.has_final_answer
    }

    pub fn refusal_reason(&self) -> Option<&str> {
        self.refusal_reason.as_deref()
    }

    pub fn reasoning_output_tokens(&self) -> Option<u64> {
        self.reasoning_output_tokens
    }

    pub fn safety_buffering(&self) -> Option<bool> {
        self.safety_buffering
    }

    pub fn sb_engaged(&self) -> u32 {
        self.sb_engaged
    }

    pub fn sb_reasons(&self) -> Option<&str> {
        self.sb_reasons.as_deref()
    }

    /// 计算用于 CAIO 记账与日志展示的生效 `service_tier`：
    /// OpenAI ChatGPT OAuth 后端即使实际走了 Fast 也会在终态回包固定回显 `"default"` / `"auto"`
    ///（见 `openai/codex#14204`）。因此仅当上游回传了明确的非默认档位时优先采信回包，
    /// 否则优先使用实际发往上游的 `requested_service_tier`，再退回上游原始回显。
    pub fn effective_service_tier(&self) -> Option<&str> {
        let resp = self.service_tier.as_deref();
        if let Some(t) = resp {
            if !t.eq_ignore_ascii_case("default") && !t.eq_ignore_ascii_case("auto") {
                return Some(t);
            }
        }
        self.requested_service_tier.as_deref().or(resp)
    }

    pub fn service_tier(&self) -> Option<&str> {
        self.effective_service_tier()
    }

    pub fn incomplete_details(&self) -> Option<&str> {
        self.incomplete_details.as_deref()
    }

    pub fn tps(&self, output_tokens: u64) -> Option<f64> {
        self.tokens_per_sec(output_tokens, Instant::now())
    }

    /// 是否命中 `user_risk` 风控缓冲原因。
    pub fn is_user_risk(&self) -> bool {
        self.sb_reasons.as_deref().is_some_and(|reasons| {
            reasons
                .split(',')
                .any(|item| item.trim().eq_ignore_ascii_case("user_risk"))
        })
    }

    /// 触发 0-reasoning 塌陷判定的最小输出 token 门槛（仅作用于非工具中间轮）：
    /// 排除短/中等直接答复（官方 `0.178.0` 实测 `gpt-6.3-astra` 在日常短中答复与工具中间轮均会合法返回
    /// `reasoning_tokens=0`）；客户端工具调用中间轮已由 `is_tool_turn()` 结构化豁免。
    const MIN_ZERO_REASONING_OUTPUT_TOKENS: u64 = 200;

    /// 是否出现「非工具中间轮、高推理档要求且长输出（≥200 tokens），但 `reasoning_output_tokens == 0`」
    /// 的静默思考塌陷：
    /// - Responses Lite 自适应推理模型（如 `gpt-6.3-astra`、`gpt-6.2-sol`）：官方 `codex-cli 0.178.0`
    ///   在默认 `effort=medium` 下对健康非工具轮（含 300+ token 终答）也会合法返回 `reasoning_tokens=0`，
    ///   因此 Lite 模型仅在 `effort >= high`（`high|xhigh|max|ultra|persistent`）下计入塌陷；
    /// - 非 Lite 推理模型（如 `gpt-5.4`、`gpt-5.3-codex`）：保持 `effort >= medium` 判定。
    pub fn is_zero_reasoning_collapse(
        &self,
        requested_effort: Option<&str>,
        usage: Option<&Usage>,
    ) -> bool {
        if self.end != "completed" || self.is_tool_turn() {
            return false;
        }
        let effective_effort = requested_effort
            .or(self.requested_effort.as_deref())
            .or(self.effort.as_deref());
        let is_lite = crate::translator::model_uses_responses_lite(&self.requested_model);
        let requires_reasoning = effective_effort.is_some_and(|effort| {
            let norm = effort.trim().to_ascii_lowercase();
            if is_lite {
                matches!(
                    norm.as_str(),
                    "high" | "xhigh" | "max" | "ultra" | "persistent"
                )
            } else {
                matches!(
                    norm.as_str(),
                    "medium" | "high" | "xhigh" | "max" | "ultra" | "persistent"
                )
            }
        });
        if !requires_reasoning {
            return false;
        }
        let output = usage.map_or(self.output_tokens, |u| u.output_tokens);
        let reasoning = usage
            .and_then(|u| u.reasoning_output_tokens)
            .or(self.reasoning_output_tokens);
        output >= Self::MIN_ZERO_REASONING_OUTPUT_TOKENS && reasoning == Some(0)
    }

    /// 出字速度:输出 token / (收尾 − 首个增量)。样本太短(<1s 或输出 <50)不给。
    fn tokens_per_sec(&self, output_tokens: u64, now: Instant) -> Option<f64> {
        let first = self.first_output?;
        let secs = now.duration_since(first).as_secs_f64();
        (secs >= 1.0 && output_tokens >= 50).then(|| output_tokens as f64 / secs)
    }

    /// 本轮展示用的服务端模型:事件里的优先;HTTP 传输才回退到响应头。
    pub fn server_model(&self, transport: &str) -> Option<&str> {
        self.event_model
            .as_deref()
            .or_else(|| (transport == "http").then_some(self.handshake_model.as_deref()).flatten())
    }

    /// 本轮是否被改道:事件里出现过不同模型,或(仅 HTTP)响应头模型与请求不同。
    pub fn rerouted(&self, transport: &str) -> bool {
        self.event_rerouted
            || (transport == "http"
                && self
                    .handshake_model
                    .as_deref()
                    .is_some_and(|m| !m.eq_ignore_ascii_case(&self.requested_model)))
    }

    /// 生成结构化快照（供落库 `RequestLog` 与调度告警使用）。
    pub fn snapshot(
        &self,
        requested_effort: Option<&str>,
        transport: &str,
        usage: Option<&Usage>,
    ) -> CodexDiagSnapshot {
        let now = Instant::now();
        let output = usage.map_or(self.output_tokens, |u| u.output_tokens);
        let reasoning = usage
            .and_then(|u| u.reasoning_output_tokens)
            .or(self.reasoning_output_tokens);
        let ttft_ms = self
            .first_output
            .map(|t| t.duration_since(self.started).as_millis() as u64)
            .unwrap_or(0);
        let total_ms = now.duration_since(self.started).as_millis() as u64;
        let effort_req = requested_effort
            .map(str::to_owned)
            .or_else(|| self.requested_effort.clone());
        let rerouted = self.rerouted(transport);
        let user_risk = self.is_user_risk();
        let zero_reasoning_collapse = self.is_zero_reasoning_collapse(effort_req.as_deref(), usage);
        CodexDiagSnapshot {
            requested_model: self.requested_model.clone(),
            response_model: self.response_model.clone(),
            server_model: self.server_model(transport).map(str::to_owned),
            rerouted,
            effort_req,
            effort_resp: self.effort.clone(),
            service_tier: self.effective_service_tier().map(str::to_owned),
            incomplete_details: self.incomplete_details.clone(),
            safety_buffering: self.safety_buffering,
            sb_engaged: self.sb_engaged,
            sb_released: self.sb_released,
            sb_malformed: self.sb_malformed,
            sb_use_cases: self.sb_use_cases.clone(),
            sb_reasons: self.sb_reasons.clone(),
            sb_retry_model: self.sb_retry_model.clone(),
            verification: self.verification.clone(),
            moderation_metadata: self.moderation_metadata.clone(),
            reasoning_removals: self.reasoning_removals.clone(),
            reasoning_output_tokens: reasoning,
            output_tokens: output,
            tps: self.tokens_per_sec(output, now),
            ttft_ms,
            total_ms,
            end: self.end,
            user_risk,
            zero_reasoning_collapse,
            refusal_reason: self.refusal_reason.clone(),
        }
    }

    pub fn log(
        &self,
        account_id: &str,
        requested_effort: Option<&str>,
        transport: &str,
        usage: Option<&Usage>,
    ) -> CodexDiagSnapshot {
        self.logged.store(true, Ordering::Relaxed);
        let snap = self.snapshot(requested_effort, transport, usage);
        self.emit_log(account_id, transport, usage, &snap);
        snap
    }

    fn emit_log(
        &self,
        account_id: &str,
        transport: &str,
        usage: Option<&Usage>,
        snap: &CodexDiagSnapshot,
    ) {
        let tps = snap.tps.map(|v| format!("{v:.1}")).unwrap_or_default();
        let headers = self
            .headers
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(";");
        let degraded = snap.rerouted
            || snap.sb_engaged > 0
            || snap.verification.is_some()
            || snap.user_risk
            || snap.zero_reasoning_collapse;
        if degraded {
            tracing::warn!(
                account = %account_id,
                model = %snap.requested_model,
                resp_model = snap.response_model.as_deref().unwrap_or(""),
                model_mismatch = snap.response_model.as_deref().is_some_and(|m| m != snap.requested_model),
                server_model = snap.server_model.as_deref().unwrap_or(""),
                rerouted = snap.rerouted,
                effort_req = snap.effort_req.as_deref().unwrap_or(""),
                effort_resp = snap.effort_resp.as_deref().unwrap_or(""),
                service_tier = snap.service_tier.as_deref().unwrap_or(""),
                service_tier_req = self.requested_service_tier.as_deref().unwrap_or(""),
                service_tier_resp = self.service_tier.as_deref().unwrap_or(""),
                incomplete_details = snap.incomplete_details.as_deref().unwrap_or(""),
                safety_buffering = ?snap.safety_buffering,
                sb_engaged = snap.sb_engaged,
                sb_released = snap.sb_released,
                sb_malformed = snap.sb_malformed,
                sb_use_cases = snap.sb_use_cases.as_deref().unwrap_or(""),
                sb_reasons = snap.sb_reasons.as_deref().unwrap_or(""),
                sb_retry_model = snap.sb_retry_model.as_deref().unwrap_or(""),
                verification = snap.verification.as_deref().unwrap_or(""),
                moderation_metadata = snap.moderation_metadata.as_deref().unwrap_or(""),
                reasoning_removals = snap.reasoning_removals.as_deref().unwrap_or(""),
                user_risk = snap.user_risk,
                tool_turn = self.is_tool_turn(),
                zero_reasoning_collapse = snap.zero_reasoning_collapse,
                transport,
                headers = %headers,
                turn_state_len = self.turn_state_len,
                meta_turn_state_len = self.meta_turn_state_len,
                end = snap.end,
                ttft_ms = snap.ttft_ms,
                total_ms = snap.total_ms,
                tps = %tps,
                up_in = usage.map_or(0, |u| u.input_tokens),
                up_cached = usage.map_or(0, |u| u.cached_input_tokens),
                up_out = snap.output_tokens,
                up_reasoning = ?snap.reasoning_output_tokens,
                "codex 降级诊断（命中降智/风控信号）"
            );
        } else {
            tracing::info!(
                account = %account_id,
                model = %snap.requested_model,
                resp_model = snap.response_model.as_deref().unwrap_or(""),
                model_mismatch = snap.response_model.as_deref().is_some_and(|m| m != snap.requested_model),
                server_model = snap.server_model.as_deref().unwrap_or(""),
                rerouted = snap.rerouted,
                effort_req = snap.effort_req.as_deref().unwrap_or(""),
                effort_resp = snap.effort_resp.as_deref().unwrap_or(""),
                service_tier = snap.service_tier.as_deref().unwrap_or(""),
                service_tier_req = self.requested_service_tier.as_deref().unwrap_or(""),
                service_tier_resp = self.service_tier.as_deref().unwrap_or(""),
                incomplete_details = snap.incomplete_details.as_deref().unwrap_or(""),
                safety_buffering = ?snap.safety_buffering,
                sb_engaged = snap.sb_engaged,
                sb_released = snap.sb_released,
                sb_malformed = snap.sb_malformed,
                sb_use_cases = snap.sb_use_cases.as_deref().unwrap_or(""),
                sb_reasons = snap.sb_reasons.as_deref().unwrap_or(""),
                sb_retry_model = snap.sb_retry_model.as_deref().unwrap_or(""),
                verification = snap.verification.as_deref().unwrap_or(""),
                moderation_metadata = snap.moderation_metadata.as_deref().unwrap_or(""),
                reasoning_removals = snap.reasoning_removals.as_deref().unwrap_or(""),
                user_risk = snap.user_risk,
                tool_turn = self.is_tool_turn(),
                zero_reasoning_collapse = snap.zero_reasoning_collapse,
                transport,
                headers = %headers,
                turn_state_len = self.turn_state_len,
                meta_turn_state_len = self.meta_turn_state_len,
                end = snap.end,
                ttft_ms = snap.ttft_ms,
                total_ms = snap.total_ms,
                tps = %tps,
                up_in = usage.map_or(0, |u| u.input_tokens),
                up_cached = usage.map_or(0, |u| u.cached_input_tokens),
                up_out = snap.output_tokens,
                up_reasoning = ?snap.reasoning_output_tokens,
                "codex 降级诊断"
            );
        }
    }
}

impl Drop for CodexDiag {
    fn drop(&mut self) {
        if self.logged.swap(true, Ordering::Relaxed) {
            return;
        }
        // 流提前中止/客户端断开：若曾绑定账号上下文或观察到风控/输出信号，则补刷诊断日志，
        // 防止提前断连丢失降智样本。
        let has_signal = self.account_id.is_some()
            || self.first_output.is_some()
            || self.sb_engaged > 0
            || self.sb_released > 0
            || self.event_rerouted
            || self.verification.is_some()
            || self.moderation_metadata.is_some()
            || self.reasoning_removals.is_some()
            || self.safety_buffering.is_some();
        if !has_signal {
            return;
        }
        if self.end == "unfinished" {
            self.end = "aborted";
        }
        let account_id = self.account_id.as_deref().unwrap_or("");
        let transport = self.transport.as_deref().unwrap_or("unknown");
        let snap = self.snapshot(self.requested_effort.as_deref(), transport, None);
        self.emit_log(account_id, transport, None, &snap);
    }
}

const INVALID: &str = "<invalid>";

fn is_model_header(lower: &str) -> bool {
    matches!(lower, "openai-model" | "x-openai-model")
}

/// 预筛:这个事件值不值得整段解析。终止事件、元数据事件、带 `"headers"` 键、或
/// `safety_buffering` 键后面(容许空白)跟着对象的事件才解析。正文里的同名字样在原始
/// JSON 中带转义引号,不会命中完整键名。
fn needs_parse(event_type: &str, json: &str) -> bool {
    matches!(
        event_type,
        "response.completed"
            | "response.incomplete"
            | "response.metadata"
            | "codex.response.metadata"
            | "response.output_item.done"
            | "response.refusal.delta"
            | "response.refusal.done"
    ) || json.contains("\"response.completed\"")
        || json.contains("\"response.incomplete\"")
        || json.contains("\"response.metadata\"")
        || json.contains("\"codex.response.metadata\"")
        || json.contains("\"response.output_item.done\"")
        || json.contains("\"response.refusal.")
        || json.contains("\"refusal\"")
        || json.contains("\"headers\"")
        || json.contains("\"input_transformations\"")
        || json.contains("\"safety_buffering_released\"")
        || json.contains("\"openai_chatgpt_moderation_metadata\"")
        || has_buffering_object(json)
}

/// B20：对齐官方 `codex-api/src/sse/responses.rs:392-412` 解析 `response.input_transformations` 中
/// `type == "reasoning" && action == "removed"` 的统计，按固定原因枚举有序拼接 `reason=count,...`。
fn parse_reasoning_removals(response: &Value) -> Option<String> {
    let transformations = response.get("input_transformations")?.as_array()?;
    let mut counts: BTreeMap<&'static str, u64> = BTreeMap::new();
    for transformation in transformations {
        if transformation.get("type").and_then(Value::as_str) != Some("reasoning")
            || transformation.get("action").and_then(Value::as_str) != Some("removed")
        {
            continue;
        }
        let reason = match transformation.get("reason").and_then(Value::as_str) {
            Some("organization_mismatch") => "organization_mismatch",
            Some("end_user_mismatch") => "end_user_mismatch",
            Some("model_mismatch") => "model_mismatch",
            Some("prefix_mismatch") => "prefix_mismatch",
            Some("turn_boundary") => "turn_boundary",
            _ => "other",
        };
        *counts.entry(reason).or_default() += 1;
    }
    if counts.is_empty() {
        return None;
    }
    Some(
        counts
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(","),
    )
}

fn item_has_refusal_content(item: Option<&Value>) -> bool {
    let Some(item) = item else {
        return false;
    };
    if item.get("type").and_then(Value::as_str) == Some("refusal") {
        return true;
    }
    item.get("content")
        .and_then(Value::as_array)
        .is_some_and(|parts| {
            parts
                .iter()
                .any(|part| part.get("type").and_then(Value::as_str) == Some("refusal"))
        })
}

/// `"safety_buffering"` 键后(跳过空白、冒号、空白)紧跟 `{`。`false` 不算——
/// 被标记的号上每个增量都带 `false`,逐个解析是纯开销。
fn has_buffering_object(json: &str) -> bool {
    const KEY: &str = "\"safety_buffering\"";
    let mut rest = json;
    while let Some(pos) = rest.find(KEY) {
        let after = rest[pos + KEY.len()..].trim_start();
        if let Some(value) = after.strip_prefix(':') {
            if value.trim_start().starts_with('{') {
                return true;
            }
        }
        rest = &rest[pos + KEY.len()..];
    }
    false
}

/// 头对象里一次遍历取第一个大小写不敏感匹配 `names` 中任一名字的值;值为字符串或
/// (可嵌套的)数组首项,同官方 `json_value_as_string`。
fn header_value(headers: &Value, names: &[&str]) -> Option<String> {
    headers.as_object()?.iter().find_map(|(k, v)| {
        names.iter().any(|n| k.eq_ignore_ascii_case(n)).then(|| json_first_string(v)).flatten()
    })
}

fn model_header_value(headers: &Value) -> Option<String> {
    header_value(headers, &["openai-model", "x-openai-model"])
}

fn json_first_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => items.first().and_then(json_first_string),
        _ => None,
    }
}

/// 官方 `SafetyBuffering` 要求 `use_cases` / `reasons` 都是字符串数组。
fn string_array(value: Option<&Value>) -> Option<Vec<&str>> {
    value?.as_array()?.iter().map(Value::as_str).collect()
}

/// 字符串数组 → 逗号连接的短串(每项过 [`sanitize_short`],最多 [`LIST_MAX`] 项);空数组 / 非数组为 `None`。
fn short_list(value: &Value) -> Option<String> {
    short_list_of(&value.as_array()?.iter().filter_map(Value::as_str).collect::<Vec<_>>())
}

fn short_list_of(items: &[&str]) -> Option<String> {
    let items: Vec<String> = items.iter().take(LIST_MAX).map(|s| sanitize_short(s)).collect();
    (!items.is_empty()).then(|| items.join(","))
}

/// 模型名 / 开关 / 原因代号:字符集外或超长一律不记原值。
fn sanitize_short(value: &str) -> String {
    let ok = !value.is_empty()
        && value.len() <= SHORT_VALUE_MAX
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'));
    if ok { value.to_string() } else { INVALID.to_string() }
}

/// 请求体里的 `reasoning.effort`。不依赖统计模块(它在缺客户端元数据或关统计时整个返回 None);
/// 用只声明所需字段的视图解析,不建完整 DOM。
pub fn requested_effort(body: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Body {
        reasoning: Option<Reasoning>,
    }
    #[derive(Deserialize)]
    struct Reasoning {
        effort: Option<String>,
    }
    serde_json::from_str::<Body>(body).ok()?.reasoning?.effort
}

/// 请求体里的 `service_tier`（已完成白名单规整的出站报文）。
pub fn requested_service_tier(body: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Body {
        service_tier: Option<String>,
    }
    serde_json::from_str::<Body>(body)
        .ok()?
        .service_tier
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
#[path = "diag_tests.rs"]
mod tests;

#[cfg(test)]
mod round4_tests {
    use super::*;

    #[test]
    fn unfinished_diag_without_signals_reports_observed_terminal_false() {
        let diag = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
        let native = diag.snapshot(Some("high"), "ws", None).to_native_diagnostics();
        assert!(!native.observed_terminal);
        assert!(native.refusal_reason.is_none());

        // 即使经历了 drop 置为 aborted，未拿到终态也无降智/缓冲信号时仍不是 observed_terminal
        let mut aborted = diag.snapshot(Some("high"), "ws", None);
        aborted.end = "aborted";
        assert!(!aborted.to_native_diagnostics().observed_terminal);
    }

    #[test]
    fn diag_observes_refusal_events_content_blocks_and_content_filter_incomplete() {
        // 1. response.refusal.delta
        let mut d1 = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
        d1.observe(
            "response.refusal.delta",
            r#"{"type":"response.refusal.delta","delta":"I cannot help with that."}"#,
        );
        d1.observe(
            "response.completed",
            r#"{"type":"response.completed","response":{"id":"r1","model":"gpt-6.3-astra","output":[]}}"#,
        );
        let n1 = d1.snapshot(None, "ws", None).to_native_diagnostics();
        assert!(n1.observed_terminal);
        assert_eq!(n1.refusal_reason.as_deref(), Some("refusal_event"));

        // 2. output item with type=="refusal" content block inside response.completed
        let mut d2 = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
        d2.observe(
            "response.completed",
            r#"{"type":"response.completed","response":{"id":"r2","model":"gpt-6.3-astra","output":[{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"disallowed"}]}]}}"#,
        );
        let n2 = d2.snapshot(None, "ws", None).to_native_diagnostics();
        assert!(n2.observed_terminal);
        assert_eq!(n2.refusal_reason.as_deref(), Some("refusal_content"));

        // 3. incomplete_details.reason == "content_filter"
        let mut d3 = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
        d3.observe(
            "response.incomplete",
            r#"{"type":"response.incomplete","response":{"id":"r3","model":"gpt-6.3-astra","incomplete_details":{"reason":"content_filter"},"output":[]}}"#,
        );
        let n3 = d3.snapshot(None, "ws", None).to_native_diagnostics();
        assert!(n3.observed_terminal);
        assert_eq!(n3.refusal_reason.as_deref(), Some("content_filter"));

        // 4. safety_buffering engaged alone is NOT a refusal, but IS observed_terminal
        let mut d4 = CodexDiag::new(Instant::now(), &[], "gpt-6.3-astra");
        d4.observe(
            "response.output_text.delta",
            r#"{"type":"response.output_text.delta","delta":"ok","safety_buffering":{"use_cases":["cyber"],"reasons":["user_risk"],"retry_model":null}}"#,
        );
        let n4 = d4.snapshot(None, "ws", None).to_native_diagnostics();
        assert!(n4.observed_terminal);
        assert!(n4.refusal_reason.is_none());
    }
}
