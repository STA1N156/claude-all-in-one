// 来源：openai/codex codex-api/src/{rate_limits.rs,sse,endpoint/responses_websocket.rs}，tag rust-v0.170.0。
// 已修改：统一接收 WebSocket 文本和 HTTP SSE chunk，保留事件 JSON 原文，错误类型只供上层映射。

use serde_json::Value;

use super::TransportError;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SseEvent {
    pub event_type: String,
    pub json: String,
}

impl SseEvent {
    pub fn from_json(json: &str) -> Result<Self, TransportError> {
        let value: Value = serde_json::from_str(json)?;
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| TransportError::Protocol("事件缺少字符串 type".to_owned()))?;
        Ok(Self {
            event_type: event_type.to_owned(),
            json: json.to_owned(),
        })
    }

    pub fn to_sse(&self) -> String {
        sse_frame(&self.event_type, &self.json)
    }

    /// 大小写无关地从事件 JSON 中所有已知头容器（顶层 `headers`、`response.headers`、
    /// `metadata.headers`）提取 `x-codex-turn-state`，并严格按精确下行响应头白名单全新重建
    /// 该头容器（零黑名单、零未知头透传），兼容 JSON Unicode 转义键名。
    pub fn sanitize_turn_state_headers(&mut self) -> Option<String> {
        if !may_contain_turn_state_header(&self.json) {
            return None;
        }
        let mut value: Value = serde_json::from_str(&self.json).ok()?;
        let (extracted, mutated) = sanitize_headers_containers_in_value(&mut value);
        if mutated {
            self.json = value.to_string();
        }
        extracted
    }
}

/// 从任意事件 JSON 的 `headers` / `response.headers` / `metadata.headers` 中只读提取
/// `x-codex-turn-state`（不依赖事件名，兼容 JSON Unicode 转义键名）。
pub fn extract_turn_state_from_json(json: &str) -> Option<String> {
    if !may_contain_turn_state_header(json) {
        return None;
    }
    let mut value: Value = serde_json::from_str(json).ok()?;
    sanitize_headers_containers_in_value(&mut value).0
}

/// 只有确定既不包含字面量 `x-codex-turn-state`、也不包含 `"headers"` 键、
/// 且不含任何 `\u` Unicode 转义序列时才跳过 JSON 解析，避免 `\u0078-codex-turn-state`
/// 或转义容器键名绕过预筛。
fn may_contain_turn_state_header(raw: &str) -> bool {
    contains_ascii_ignore_case(raw, "x-codex-turn-state")
        || contains_ascii_ignore_case(raw, "\"headers\"")
        || raw.contains("\\u")
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let needle_bytes = needle.as_bytes();
    if needle_bytes.is_empty() || haystack.len() < needle_bytes.len() {
        return false;
    }
    haystack
        .as_bytes()
        .windows(needle_bytes.len())
        .any(|window| window.eq_ignore_ascii_case(needle_bytes))
}

fn first_non_empty_header_str(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Array(items) => items.iter().find_map(first_non_empty_header_str),
        _ => None,
    }
}

fn rebuild_allowed_headers_obj(container: &mut Value) -> (Option<String>, bool) {
    let Some(map) = container.as_object() else {
        return (None, false);
    };
    let mut extracted = None;
    let mut clean = serde_json::Map::new();
    let mut changed = false;
    for (key, val) in map {
        if key.eq_ignore_ascii_case("x-codex-turn-state") {
            if extracted.is_none() {
                extracted = first_non_empty_header_str(val);
            }
            changed = true;
            continue;
        }
        if crate::vendor::headers::is_allowed_downstream_responses_header(key) {
            clean.insert(key.clone(), val.clone());
        } else {
            changed = true;
        }
    }
    if changed {
        *container = Value::Object(clean);
    }
    (extracted, changed)
}

fn sanitize_headers_containers_in_value(value: &mut Value) -> (Option<String>, bool) {
    let mut extracted = None;
    let mut mutated = false;
    if let Some(headers) = value.get_mut("headers") {
        let (found, changed) = rebuild_allowed_headers_obj(headers);
        if extracted.is_none() {
            extracted = found;
        }
        mutated |= changed;
    }
    if let Some(headers) = value
        .get_mut("response")
        .and_then(|resp| resp.get_mut("headers"))
    {
        let (found, changed) = rebuild_allowed_headers_obj(headers);
        if extracted.is_none() {
            extracted = found;
        }
        mutated |= changed;
    }
    if let Some(headers) = value
        .get_mut("metadata")
        .and_then(|meta| meta.get_mut("headers"))
    {
        let (found, changed) = rebuild_allowed_headers_obj(headers);
        if extracted.is_none() {
            extracted = found;
        }
        mutated |= changed;
    }
    (extracted, mutated)
}

pub fn sse_frame(event_type: &str, json: &str) -> String {
    format!("event: {event_type}\ndata: {json}\n\n")
}

#[derive(Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
}

impl SseDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, TransportError> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some((end, consumed)) = find_event_boundary(&self.buffer) {
            let raw = String::from_utf8(self.buffer[..end].to_vec())
                .map_err(|error| TransportError::Protocol(error.to_string()))?;
            self.buffer.drain(..consumed);
            if let Some(event) = parse_sse_event(&raw)? {
                events.push(event);
            }
        }
        Ok(events)
    }

    pub fn finish(&mut self) -> Result<Vec<SseEvent>, TransportError> {
        if self.buffer.is_empty() {
            return Ok(Vec::new());
        }
        let raw = String::from_utf8(std::mem::take(&mut self.buffer))
            .map_err(|error| TransportError::Protocol(error.to_string()))?;
        Ok(parse_sse_event(&raw)?.into_iter().collect())
    }
}

fn find_event_boundary(buffer: &[u8]) -> Option<(usize, usize)> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|position| (position, position + 4))
        .or_else(|| {
            buffer
                .windows(2)
                .position(|window| window == b"\n\n")
                .map(|position| (position, position + 2))
        })
}

fn parse_sse_event(raw: &str) -> Result<Option<SseEvent>, TransportError> {
    let mut event_type = None;
    let mut data = Vec::new();
    for line in raw.lines() {
        if line.starts_with(':') || line.is_empty() {
            continue;
        }
        if let Some(value) = line.strip_prefix("event:") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                event_type = Some(trimmed.to_owned());
            }
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    if data.is_empty() {
        return Ok(None);
    }
    let json = data.join("\n");
    let mut event = SseEvent::from_json(&json)?;
    if let Some(event_type) = event_type {
        event.event_type = event_type;
    }
    Ok(Some(event))
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Usage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
    /// `None` 表示上游回包未携带 `output_tokens_details.reasoning_tokens`；
    /// `Some(0)` 表示上游显式回报了 `reasoning_tokens: 0`。
    pub reasoning_output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

pub fn usage_from_completed(event_json: &str) -> Result<Option<Usage>, TransportError> {
    let value: Value = serde_json::from_str(event_json)?;
    if !matches!(
        value.get("type").and_then(Value::as_str),
        Some("response.completed" | "response.incomplete")
    ) {
        return Ok(None);
    }
    let usage = &value["response"]["usage"];
    Ok(Some(Usage {
        input_tokens: usage["input_tokens"].as_u64().unwrap_or_default(),
        cached_input_tokens: usage["input_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or_default(),
        cache_write_input_tokens: usage["input_tokens_details"]["cache_write_tokens"]
            .as_u64()
            .or_else(|| usage["cache_write_input_tokens"].as_u64())
            .unwrap_or_default(),
        output_tokens: usage["output_tokens"].as_u64().unwrap_or_default(),
        reasoning_output_tokens: usage["output_tokens_details"]["reasoning_tokens"].as_u64(),
        total_tokens: usage["total_tokens"].as_u64(),
    }))
}

#[derive(Clone, Debug, PartialEq)]
pub struct RateLimitWindow {
    pub used_percent: f64,
    pub window_minutes: Option<i64>,
    pub reset_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RateLimitSnapshot {
    pub limit_id: String,
    pub primary: Option<RateLimitWindow>,
    pub secondary: Option<RateLimitWindow>,
}

pub fn rate_limits_from_headers(headers: &[(String, String)]) -> Vec<RateLimitSnapshot> {
    let mut snapshots = vec![snapshot_from_headers(headers, "codex")];
    let mut families = headers
        .iter()
        .filter_map(|(name, _)| {
            name.to_ascii_lowercase()
                .strip_prefix("x-")
                .and_then(|name| name.strip_suffix("-primary-used-percent"))
                .map(str::to_owned)
        })
        .filter(|family| family != "codex")
        .collect::<Vec<_>>();
    families.sort();
    families.dedup();
    snapshots.extend(
        families
            .into_iter()
            .map(|family| snapshot_from_headers(headers, &family)),
    );
    snapshots.retain(|snapshot| snapshot.primary.is_some() || snapshot.secondary.is_some());
    snapshots
}

fn snapshot_from_headers(headers: &[(String, String)], family: &str) -> RateLimitSnapshot {
    let prefix = format!("x-{}", family.replace('_', "-"));
    RateLimitSnapshot {
        limit_id: family.replace('-', "_"),
        primary: window_from_headers(headers, &prefix, "primary"),
        secondary: window_from_headers(headers, &prefix, "secondary"),
    }
}

fn window_from_headers(
    headers: &[(String, String)],
    prefix: &str,
    window: &str,
) -> Option<RateLimitWindow> {
    let used_percent = header(headers, &format!("{prefix}-{window}-used-percent"))?
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())?;
    let window_minutes = header(headers, &format!("{prefix}-{window}-window-minutes"))
        .and_then(|value| value.parse::<i64>().ok());
    let reset_at = header(headers, &format!("{prefix}-{window}-reset-at"))
        .and_then(|value| value.parse::<i64>().ok());
    (used_percent != 0.0 || window_minutes.is_some_and(|value| value != 0) || reset_at.is_some())
        .then_some(RateLimitWindow {
            used_percent,
            window_minutes,
            reset_at,
        })
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

pub fn rate_limits_from_event(event_json: &str) -> Option<RateLimitSnapshot> {
    let value: Value = serde_json::from_str(event_json).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("codex.rate_limits") {
        return None;
    }
    let limits = value.get("rate_limits")?;
    Some(RateLimitSnapshot {
        limit_id: value
            .get("metered_limit_name")
            .or_else(|| value.get("limit_name"))
            .and_then(Value::as_str)
            .unwrap_or("codex")
            .replace('-', "_"),
        primary: limits.get("primary").and_then(window_from_event),
        secondary: limits.get("secondary").and_then(window_from_event),
    })
}

fn window_from_event(value: &Value) -> Option<RateLimitWindow> {
    Some(RateLimitWindow {
        used_percent: value.get("used_percent")?.as_f64()?,
        window_minutes: value.get("window_minutes").and_then(Value::as_i64),
        reset_at: value.get("reset_at").and_then(Value::as_i64),
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpstreamErrorKind {
    UsageLimitReached,
    RateLimited,
    Unauthorized,
    Server,
    ContextLengthExceeded,
    Other,
}

pub fn structured_error_status(event_json: &str) -> Option<u16> {
    let value: Value = serde_json::from_str(event_json).ok()?;
    for candidate in [
        value.get("status"),
        value.pointer("/error/status"),
        value.pointer("/response/error/status"),
        value.pointer("/error/code"),
        value.pointer("/response/error/code"),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(status) = candidate.as_u64().and_then(|v| u16::try_from(v).ok()) {
            return Some(status);
        }
        if let Some(status) = candidate.as_str().and_then(|v| v.parse::<u16>().ok()) {
            return Some(status);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_preserves_json_and_emits_sse() {
        let mut decoder = SseDecoder::default();
        assert!(decoder
            .push(b"event: response.completed\nda")
            .unwrap()
            .is_empty());
        let events = decoder
            .push(b"ta: {\"type\":\"response.completed\",\"response\":{}}\n\n")
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].json,
            r#"{"type":"response.completed","response":{}}"#
        );
        assert_eq!(
            events[0].to_sse(),
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\n"
        );
    }

    #[test]
    fn reads_usage_and_rate_limits() {
        let completed = r#"{"type":"response.completed","response":{"usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":4},"output_tokens":3,"output_tokens_details":{"reasoning_tokens":2}}}}"#;
        assert_eq!(
            usage_from_completed(completed).unwrap(),
            Some(Usage {
                input_tokens: 10,
                cached_input_tokens: 4,
                cache_write_input_tokens: 0,
                output_tokens: 3,
                reasoning_output_tokens: Some(2),
                total_tokens: None,
            })
        );
        let headers = vec![
            ("x-codex-primary-used-percent".to_owned(), "12.5".to_owned()),
            (
                "x-codex-primary-window-minutes".to_owned(),
                "300".to_owned(),
            ),
            ("x-codex-secondary-used-percent".to_owned(), "50".to_owned()),
            (
                "x-codex-secondary-window-minutes".to_owned(),
                "10080".to_owned(),
            ),
        ];
        let limits = rate_limits_from_headers(&headers);
        assert_eq!(
            limits[0].primary.as_ref().unwrap().window_minutes,
            Some(300)
        );
        assert_eq!(
            limits[0].secondary.as_ref().unwrap().window_minutes,
            Some(10080)
        );
    }

    #[test]
    fn reads_structured_error_status_without_scanning_message_text() {
        assert_eq!(
            structured_error_status(r#"{"status":401,"error":{"message":"token count 1401"}}"#),
            Some(401)
        );
        assert_eq!(
            structured_error_status(r#"{"error":{"code":"429"}}"#),
            Some(429)
        );
        assert_eq!(
            structured_error_status(r#"{"error":{"message":"token count 1401"}}"#),
            None
        );
    }

    #[test]
    fn usage_distinguishes_missing_and_explicit_zero_reasoning_tokens() {
        let missing = r#"{"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":5}}}"#;
        let parsed_missing = usage_from_completed(missing).unwrap().unwrap();
        assert_eq!(parsed_missing.output_tokens, 5);
        assert_eq!(parsed_missing.reasoning_output_tokens, None);

        let missing_field = r#"{"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":5,"output_tokens_details":{}}}}"#;
        assert_eq!(
            usage_from_completed(missing_field)
                .unwrap()
                .unwrap()
                .reasoning_output_tokens,
            None
        );

        let explicit_zero = r#"{"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":5,"output_tokens_details":{"reasoning_tokens":0}}}}"#;
        assert_eq!(
            usage_from_completed(explicit_zero)
                .unwrap()
                .unwrap()
                .reasoning_output_tokens,
            Some(0)
        );
    }

    #[test]
    fn sanitize_turn_state_handles_response_headers_and_mismatched_sse_event_name() {
        // SSE event 名与 JSON type 不同时，依然必须提取票据并按精确白名单重建 headers 容器。
        let mut decoder = SseDecoder::default();
        let mut events = decoder
            .push(
                b"event: custom.alias\ndata: {\"type\":\"response.metadata\",\"headers\":{\"X-Codex-Turn-State\":\"top-ticket\",\"openai-model\":\"gpt-6.3-astra\",\"x-unknown\":\"drop-me\"},\"response\":{\"headers\":{\"x-codex-turn-state\":\"nested-ticket\",\"x-codex-plan-type\":\"plus\"}}}\n\n",
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "custom.alias");
        let extracted = events[0].sanitize_turn_state_headers();
        assert_eq!(extracted.as_deref(), Some("top-ticket"));
        assert!(!events[0].json.to_ascii_lowercase().contains("x-codex-turn-state"));
        assert!(!events[0].json.contains("x-unknown"), "未知事件头必须被白名单丢弃");
        assert!(events[0].json.contains("\"openai-model\":\"gpt-6.3-astra\""));
        assert!(events[0].json.contains("\"x-codex-plan-type\":\"plus\""));

        // 普通事件（非 response.metadata）内嵌 response.headers 也必须按白名单重建。
        let mut other = SseEvent::from_json(
            r#"{"type":"response.created","response":{"headers":{"X-CODEX-TURN-STATE":["arr-ticket"],"openai-model":"gpt-6.2-astra","x-internal":"drop"}}}"#,
        )
        .unwrap();
        assert_eq!(
            extract_turn_state_from_json(&other.json).as_deref(),
            Some("arr-ticket")
        );
        assert_eq!(
            other.sanitize_turn_state_headers().as_deref(),
            Some("arr-ticket")
        );
        assert!(!other.json.to_ascii_lowercase().contains("x-codex-turn-state"));
        assert!(!other.json.contains("x-internal"));
        assert!(other.json.contains("gpt-6.2-astra"));
    }

    #[test]
    fn sanitize_turn_state_strips_unicode_escaped_header_and_container_keys() {
        let raw_escaped_key = r#"{"type":"response.metadata","headers":{"\u0078-codex-turn-state":"secret-ticket","x-request-id":"rid-1","x-keep":"drop-me"}}"#;
        assert_eq!(
            extract_turn_state_from_json(raw_escaped_key).as_deref(),
            Some("secret-ticket")
        );
        let mut event = SseEvent::from_json(raw_escaped_key).unwrap();
        let extracted = event.sanitize_turn_state_headers();
        assert_eq!(extracted.as_deref(), Some("secret-ticket"));
        assert!(!event.json.to_ascii_lowercase().contains("x-codex-turn-state"));
        assert!(!event.json.contains("secret-ticket"));
        assert!(!event.json.contains("x-keep"), "非白名单头必须丢弃");
        assert!(event.json.contains("\"x-request-id\":\"rid-1\""));

        let raw_escaped_container = r#"{"type":"response.created","\u0072esponse":{"\u0068eaders":{"\u0058-Codex-Turn-State":"nested-escaped","openai-model":"gpt-6.2-astra"}}}"#;
        let mut nested = SseEvent::from_json(raw_escaped_container).unwrap();
        assert_eq!(
            nested.sanitize_turn_state_headers().as_deref(),
            Some("nested-escaped")
        );
        assert!(!nested.json.contains("nested-escaped"));
        assert!(!nested.json.to_ascii_lowercase().contains("x-codex-turn-state"));
        assert!(nested.json.contains("gpt-6.2-astra"));
    }
}
