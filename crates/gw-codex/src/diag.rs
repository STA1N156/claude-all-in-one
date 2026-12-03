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
    /// 是对象但不合官方结构(缺 use_cases / reasons)的事件数,单独记,不混进 engaged。
    sb_malformed: u32,
    sb_use_cases: Option<String>,
    sb_reasons: Option<String>,
    sb_retry_model: Option<String>,
    verification: Option<String>,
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
            end: "unfinished",
            handshake_model,
            event_model: None,
            event_rerouted: false,
            meta_turn_state_len: 0,
            sb_engaged: 0,
            sb_malformed: 0,
            sb_use_cases: None,
            sb_reasons: None,
            sb_retry_model: None,
            verification: None,
        }
    }

    /// 逐事件观察:记首个输出增量时刻;带改道 / 缓冲 / 认证线索的事件解析一次;
    /// 终止事件里取模型名、安全缓冲开关、实际推理档。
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
        self.observe_signals(event_type, &value);
        // `response.failed` 在传输层就转成错误了,走不到这里(失败的请求不记诊断)。
        self.end = match event_type {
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
        let is_metadata = event_type == "response.metadata";
        // 票只从 `response.metadata` 的顶层 `headers` 取(同官方 `turn_state()`),只记长度。
        if is_metadata {
            if let Some(state) = value.get("headers").and_then(|h| header_value(h, &[TURN_STATE_HEADER])) {
                self.meta_turn_state_len = state.len();
            }
        }
        let metadata = if is_metadata { value.get("metadata") } else { None };
        if let Some(list) = metadata
            .and_then(|m| m.get("openai_verification_recommendation"))
            .and_then(short_list)
        {
            self.verification = Some(list);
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

    /// 出字速度:输出 token / (收尾 − 首个增量)。样本太短(<1s 或输出 <50)不给。
    fn tokens_per_sec(&self, output_tokens: u64, now: Instant) -> Option<f64> {
        let first = self.first_output?;
        let secs = now.duration_since(first).as_secs_f64();
        (secs >= 1.0 && output_tokens >= 50).then(|| output_tokens as f64 / secs)
    }

    /// 本轮展示用的服务端模型:事件里的优先;HTTP 传输才回退到响应头。
    fn server_model(&self, transport: &str) -> Option<&str> {
        self.event_model
            .as_deref()
            .or_else(|| (transport == "http").then_some(self.handshake_model.as_deref()).flatten())
    }

    /// 本轮是否被改道:事件里出现过不同模型,或(仅 HTTP)响应头模型与请求不同。
    fn rerouted(&self, transport: &str) -> bool {
        self.event_rerouted
            || (transport == "http"
                && self
                    .handshake_model
                    .as_deref()
                    .is_some_and(|m| !m.eq_ignore_ascii_case(&self.requested_model)))
    }

    pub fn log(
        &self,
        account_id: &str,
        requested_effort: Option<&str>,
        transport: &str,
        usage: Option<&Usage>,
    ) {
        let now = Instant::now();
        let output = usage.map_or(0, |u| u.output_tokens);
        let tps = self.tokens_per_sec(output, now).map(|v| format!("{v:.1}")).unwrap_or_default();
        let ttft_ms = self.first_output.map(|t| t.duration_since(self.started).as_millis()).unwrap_or(0);
        let headers = self
            .headers
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(";");
        tracing::info!(
            account = %account_id,
            model = %self.requested_model,
            resp_model = self.response_model.as_deref().unwrap_or(""),
            model_mismatch = self.response_model.as_deref().is_some_and(|m| m != self.requested_model),
            server_model = self.server_model(transport).unwrap_or(""),
            rerouted = self.rerouted(transport),
            effort_req = requested_effort.unwrap_or(""),
            effort_resp = self.effort.as_deref().unwrap_or(""),
            safety_buffering = ?self.safety_buffering,
            sb_engaged = self.sb_engaged,
            sb_malformed = self.sb_malformed,
            sb_use_cases = self.sb_use_cases.as_deref().unwrap_or(""),
            sb_reasons = self.sb_reasons.as_deref().unwrap_or(""),
            sb_retry_model = self.sb_retry_model.as_deref().unwrap_or(""),
            verification = self.verification.as_deref().unwrap_or(""),
            transport,
            headers = %headers,
            turn_state_len = self.turn_state_len,
            meta_turn_state_len = self.meta_turn_state_len,
            end = self.end,
            ttft_ms = ttft_ms as u64,
            total_ms = now.duration_since(self.started).as_millis() as u64,
            tps = %tps,
            up_in = usage.map_or(0, |u| u.input_tokens),
            up_cached = usage.map_or(0, |u| u.cached_input_tokens),
            up_out = output,
            up_reasoning = usage.map_or(0, |u| u.reasoning_output_tokens),
            "codex 降级诊断"
        );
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
    matches!(event_type, "response.completed" | "response.incomplete" | "response.metadata")
        || json.contains("\"headers\"")
        || has_buffering_object(json)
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

#[cfg(test)]
#[path = "diag_tests.rs"]
mod tests;
