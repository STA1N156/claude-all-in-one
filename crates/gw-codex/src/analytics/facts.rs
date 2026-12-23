//! 从一次原生请求里取出统计事件要用的「本轮信息」,以及流式转发时记下的「本次采样结果」。
//!
//! 只认真 Codex 形态的请求:`client_metadata.turn_id` 与 `x-codex-turn-metadata` 都在,才有
//! 能和上游请求对得上的 thread / turn 身份;否则不发任何统计事件(宁缺勿错,发出和请求对不上
//! 的统计比不发更显眼)。客户端在 turn-metadata 里声明 `analytics_enabled:false` 时同样不发。

use serde_json::Value;

/// 请求侧的本轮信息。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RequestFacts {
    pub model: String,
    pub turn_id: String,
    /// turn-metadata 原样解析出来的 JSON object。
    pub turn_metadata: serde_json::Map<String, Value>,
    /// 本请求 input 末尾「新的用户输入」里的图片数(只在一轮的第一次采样有意义)。
    pub trailing_user_images: usize,
    /// input 里还没有任何模型产出(assistant 消息 / 工具调用)= 线程的第一轮。
    pub no_prior_model_output: bool,
    /// input 末尾是工具结果(本轮内的后续采样),而不是新的用户输入。
    pub continues_tool_loop: bool,
    /// 请求体 `reasoning.effort`(实际生效的推理档)。
    pub effort: Option<String>,
    /// 请求体 `reasoning.summary`。
    pub summary: Option<String>,
    /// 请求体 `service_tier`。
    pub service_tier: Option<String>,
}

impl RequestFacts {
    /// 解析失败、缺 turn_id / turn-metadata、或客户端关了统计时返回 None。
    pub fn from_body(body: &str, model: &str) -> Option<Self> {
        let body: Value = serde_json::from_str(body).ok()?;
        let metadata = body.get("client_metadata")?.as_object()?;
        let turn_id = metadata.get("turn_id")?.as_str()?.trim();
        if turn_id.is_empty() {
            return None;
        }
        let turn_metadata = metadata
            .get("x-codex-turn-metadata")?
            .as_str()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())?
            .as_object()?
            .clone();
        if turn_metadata.get("analytics_enabled") == Some(&Value::Bool(false)) {
            return None;
        }
        let input = body["input"].as_array().map(Vec::as_slice).unwrap_or_default();
        Some(Self {
            model: model.to_owned(),
            turn_id: turn_id.to_owned(),
            trailing_user_images: trailing_user_images(input),
            no_prior_model_output: !input.iter().any(is_model_output),
            continues_tool_loop: input.last().is_some_and(is_tool_output),
            effort: body["reasoning"]["effort"].as_str().map(str::to_owned),
            summary: body["reasoning"]["summary"].as_str().map(str::to_owned),
            service_tier: body["service_tier"].as_str().map(str::to_owned),
            turn_metadata,
        })
    }

    pub fn meta_str(&self, key: &str) -> Option<String> {
        self.turn_metadata
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    pub fn meta_u64(&self, key: &str) -> Option<u64> {
        self.turn_metadata.get(key).and_then(Value::as_u64)
    }

    /// thread id 以 turn-metadata 为准(与上游请求里声明的一致)。
    pub fn thread_id(&self) -> Option<String> {
        self.meta_str("thread_id").or_else(|| self.meta_str("session_id"))
    }
}

fn is_model_output(item: &Value) -> bool {
    match item["type"].as_str() {
        Some("message") => item["role"] == "assistant",
        Some("agent_message") => true,
        Some(kind) => kind.ends_with("_call") || kind == "reasoning",
        None => false,
    }
}

fn is_tool_output(item: &Value) -> bool {
    match item["type"].as_str() {
        // Codex Desktop 应用内浏览器等环境上下文条目以无 `call_id`、仅带 `name + namespace` 的
        // `function_call_output` 注入，不属于模型发起工具调用后的续轮结果。
        Some("function_call_output") => item
            .get("call_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty()),
        Some(kind) => kind.ends_with("_call_output"),
        None => false,
    }
}

/// 从 input 末尾往前数连续的 user 消息,统计其中的 `input_image`。
fn trailing_user_images(input: &[Value]) -> usize {
    input
        .iter()
        .rev()
        .take_while(|item| item["type"] == "message" && item["role"] == "user")
        .flat_map(|item| item["content"].as_array().map(Vec::as_slice).unwrap_or_default())
        .filter(|part| part["type"] == "input_image")
        .count()
}

/// 一次采样(一次上游 /responses 请求)里模型发起的工具调用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    /// 条目类型:`function_call` / `custom_tool_call` / `web_search_call` / ...
    pub item_type: String,
    /// 工具名(`function_call` / `custom_tool_call` 有)。
    pub name: Option<String>,
    /// MCP / 命名空间工具的 namespace(若有)。
    pub namespace: Option<String>,
}

impl ToolCall {
    /// 从 `response.output_item.done` 事件里取工具调用;不是工具调用时为 None。
    pub fn from_output_item_event(event_json: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(event_json).ok()?;
        let item = value.get("item")?;
        let item_type = item["type"].as_str()?;
        if !item_type.ends_with("_call") {
            return None;
        }
        Some(Self {
            item_type: item_type.to_owned(),
            name: item["name"].as_str().map(str::to_owned),
            namespace: item["namespace"].as_str().map(str::to_owned),
        })
    }

    /// 需要客户端执行、执行完会再发一次采样的调用(服务端自己跑完的 web_search 等不算)。
    pub fn needs_client(&self) -> bool {
        matches!(
            self.item_type.as_str(),
            "function_call" | "custom_tool_call" | "local_shell_call" | "tool_search_call"
        )
    }
}

/// 一次采样怎么结束的。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SamplingEnd {
    Completed,
    /// `response.incomplete`(输出上限 / 内容过滤)。
    Incomplete,
    /// 上游报错或 `response.failed`。
    Failed,
    /// 客户端在流结束前断开(真 Codex 里是用户按了中断)。
    ClientAborted,
}

/// 流式转发时记下的本次采样结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SamplingObservation {
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
    pub tool_calls: Vec<ToolCall>,
    pub end: SamplingEnd,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    pub total_tokens: Option<u64>,
}

impl SamplingObservation {
    pub fn new(started_at_ms: u64) -> Self {
        Self {
            started_at_ms,
            finished_at_ms: started_at_ms,
            tool_calls: Vec::new(),
            end: SamplingEnd::ClientAborted,
            input_tokens: 0,
            cached_input_tokens: 0,
            cache_write_input_tokens: 0,
            output_tokens: 0,
            reasoning_output_tokens: 0,
            total_tokens: None,
        }
    }

    /// 本次采样之后客户端还要执行工具、再发下一次采样(= 本轮还没结束)。
    pub fn expects_followup(&self) -> bool {
        self.end == SamplingEnd::Completed && self.tool_calls.iter().any(ToolCall::needs_client)
    }
}

pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(input: Value, analytics_enabled: bool) -> String {
        let turn = json!({
            "session_id": "th", "thread_id": "th", "turn_id": "tu", "request_kind": "turn",
            "turn_trigger": "user", "analytics_enabled": analytics_enabled,
            "turn_started_at_unix_ms": 1_795_000_000_123u64
        });
        json!({
            "model": "gpt-6.2-sol",
            "input": input,
            "client_metadata": {"turn_id": "tu", "x-codex-turn-metadata": turn.to_string()}
        })
        .to_string()
    }

    fn user(parts: Value) -> Value {
        json!({"type": "message", "role": "user", "content": parts})
    }

    #[test]
    fn first_turn_with_images() {
        let input = json!([
            {"type": "message", "role": "developer", "content": []},
            user(json!([{"type": "input_text", "text": "看图"}, {"type": "input_image", "image_url": "data:"}])),
            user(json!([{"type": "input_image", "image_url": "data:"}]))
        ]);
        let facts = RequestFacts::from_body(&body(input, true), "gpt-6.2-sol").unwrap();
        assert_eq!(facts.turn_id, "tu");
        assert_eq!(facts.thread_id().as_deref(), Some("th"));
        assert_eq!(facts.trailing_user_images, 2);
        assert!(facts.no_prior_model_output);
        assert!(!facts.continues_tool_loop);
        assert_eq!(facts.meta_u64("turn_started_at_unix_ms"), Some(1_795_000_000_123));
    }

    #[test]
    fn tool_loop_followup_is_not_first_turn() {
        let input = json!([
            user(json!([{"type": "input_text", "text": "hi"}])),
            {"type": "custom_tool_call", "call_id": "c", "name": "exec", "input": "x"},
            {"type": "custom_tool_call_output", "call_id": "c", "output": "ok"}
        ]);
        let facts = RequestFacts::from_body(&body(input, true), "m").unwrap();
        assert!(!facts.no_prior_model_output);
        assert!(facts.continues_tool_loop);
        assert_eq!(facts.trailing_user_images, 0);
    }

    #[test]
    fn non_codex_or_analytics_disabled_requests_are_skipped() {
        assert!(RequestFacts::from_body(r#"{"model":"m","input":[]}"#, "m").is_none());
        assert!(RequestFacts::from_body(&body(json!([]), false), "m").is_none());
        let empty_turn = json!({"client_metadata": {"turn_id": "", "x-codex-turn-metadata": "{}"}});
        assert!(RequestFacts::from_body(&empty_turn.to_string(), "m").is_none());
    }

    #[test]
    fn tool_calls_from_output_item_events() {
        let exec = r#"{"type":"response.output_item.done","item":{"type":"custom_tool_call","name":"exec","call_id":"c"}}"#;
        let call = ToolCall::from_output_item_event(exec).unwrap();
        assert!(call.needs_client());
        let search = r#"{"type":"response.output_item.done","item":{"type":"web_search_call","status":"completed"}}"#;
        assert!(!ToolCall::from_output_item_event(search).unwrap().needs_client());
        let message = r#"{"type":"response.output_item.done","item":{"type":"message","role":"assistant"}}"#;
        assert!(ToolCall::from_output_item_event(message).is_none());
    }

    #[test]
    fn ambient_function_call_output_without_call_id_does_not_continue_tool_loop() {
        let ambient = json!([
            user(json!([{"type": "input_text", "text": "check tabs"}])),
            {
                "type": "function_call_output",
                "id": "fco_tabs_1",
                "name": "browser_tabs",
                "namespace": "agent",
                "output": "<in-app-browser-context/>"
            }
        ]);
        let facts = RequestFacts::from_body(&body(ambient, true), "gpt-6.3-astra").unwrap();
        assert!(facts.no_prior_model_output);
        assert!(
            !facts.continues_tool_loop,
            "无 call_id 的 ambient function_call_output 不应被误判为工具续轮"
        );

        let real_tool_out = json!([
            user(json!([{"type": "input_text", "text": "check"}])),
            {"type": "function_call", "call_id": "call_1", "name": "js", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_1", "output": "ok"}
        ]);
        let facts2 = RequestFacts::from_body(&body(real_tool_out, true), "gpt-6.3-astra").unwrap();
        assert!(facts2.continues_tool_loop);
    }
}
