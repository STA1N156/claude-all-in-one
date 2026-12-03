use gw_core::error::UpstreamError;
use gw_core::provider::{ChatUsage, SseEvent, StreamItem};
use serde_json::{json, Value};

use crate::models::{observe_resolved_model, AgentMode};
use crate::text_tools::{Segment, TextToolParser};
use crate::tools::{parse_tool_call, IncomingToolCall, ToolRegistry, UnavailableToolCall};

#[derive(Debug)]
pub enum StreamControl {
    ToolCall(crate::tools::DeviceCall),
    UnavailableTool(UnavailableToolCall),
    FetchSchemas {
        call_id: String,
        connectors: Vec<String>,
    },
    Complete,
}

#[derive(Debug, Default)]
pub struct StreamEffect {
    pub items: Vec<StreamItem>,
    pub control: Option<StreamControl>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenBlock {
    Text,
    Thinking,
}

pub struct StreamConverter {
    message_id: String,
    client_model: String,
    mode: AgentMode,
    next_block: usize,
    open_block: Option<OpenBlock>,
    usage: ChatUsage,
    saw_upstream_model: bool,
    /// Some = 纯文本工具模式：正文里的 `<client_tool_call>` 由网关解析成 tool_use。
    text_tools: Option<TextToolParser>,
    /// 实际下发给客户端的正文与 tool_use id（下一轮核对客户端回显）。
    emitted: crate::text_session::EmittedTurn,
    /// Some = 给客户端看的 usage 用「客户端自己发来的上下文」估算值代替上游输入。
    client_context_tokens: Option<u64>,
}

impl StreamConverter {
    pub fn new(client_model: &str, mode: AgentMode) -> Self {
        Self {
            message_id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
            client_model: client_model.to_owned(),
            mode,
            next_block: 0,
            open_block: None,
            usage: ChatUsage::default(),
            saw_upstream_model: false,
            text_tools: None,
            emitted: Default::default(),
            client_context_tokens: None,
        }
    }

    /// Quick 每轮自带约 10 万 token 的系统脚手架（缓存读写），原样报给客户端会让
    /// Codex / OpenCode / Claude Code 以为上下文快满、频繁自动压缩（实测 Codex 3 轮就压缩）。
    /// 客户端可见 usage 只报客户端自己的上下文；计费用的 `StreamItem::Usage` 仍是上游真实值。
    pub fn with_client_context(mut self, tokens: u64) -> Self {
        self.client_context_tokens = Some(tokens);
        self
    }

    pub fn emitted(&self) -> crate::text_session::EmittedTurn {
        self.emitted.clone()
    }

    /// `allowed` = 本轮声明且允许调用的工具名；为空时正文原样透传、不解析调用。
    pub fn with_text_tools(
        mut self,
        allowed: std::collections::BTreeSet<String>,
        max_calls: Option<usize>,
    ) -> Self {
        self.text_tools = Some(TextToolParser::with_limit(allowed, max_calls));
        self
    }

    pub fn rejected_tool_calls(&self) -> usize {
        self.text_tools.as_ref().map_or(0, TextToolParser::rejected)
    }

    /// 文本模式下本轮已解析出的工具调用数。
    pub fn text_tool_calls(&self) -> usize {
        self.text_tools.as_ref().map_or(0, TextToolParser::calls)
    }

    pub fn dropped_trailing_bytes(&self) -> usize {
        self.text_tools
            .as_ref()
            .map_or(0, TextToolParser::dropped_trailing_bytes)
    }

    fn emit_text(&mut self, delta: &str, items: &mut Vec<StreamItem>) {
        if delta.is_empty() {
            return;
        }
        self.emitted.text.push_str(delta);
        self.open(OpenBlock::Text, items);
        items.push(sse(
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": self.next_block - 1,
                "delta": {"type":"text_delta","text":delta}
            }),
        ));
    }

    fn emit_tool_use(&mut self, id: &str, name: &str, input: &Value, items: &mut Vec<StreamItem>) {
        self.close(items);
        let index = self.next_block;
        self.next_block += 1;
        items.push(sse(
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}
            }),
        ));
        items.push(sse(
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": index,
                "delta": {"type":"input_json_delta","partial_json":input.to_string()}
            }),
        ));
        items.push(sse(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        ));
    }

    fn emit_segments(&mut self, segments: Vec<Segment>, items: &mut Vec<StreamItem>) {
        for segment in segments {
            match segment {
                Segment::Text(text) => self.emit_text(&text, items),
                Segment::Call { name, input } => {
                    let id = format!("toolu_{}", uuid::Uuid::new_v4().simple());
                    self.emitted
                        .tool_calls
                        .push((id.clone(), name.clone(), input.clone()));
                    self.emit_tool_use(&id, &name, &input, items);
                }
            }
        }
    }

    pub fn start(&self) -> StreamItem {
        sse(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.client_model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {
                        "input_tokens": 0,
                        "output_tokens": 0,
                        "cache_read_input_tokens": 0,
                        "cache_creation_input_tokens": 0
                    }
                }
            }),
        )
    }

    pub fn push(
        &mut self,
        event: &Value,
        registry: &ToolRegistry,
    ) -> Result<StreamEffect, UpstreamError> {
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let payload = event.get("payload").cloned().unwrap_or(Value::Null);
        let mut effect = StreamEffect::default();
        match kind {
            "text_delta" => {
                let delta = payload
                    .get("delta")
                    .or_else(|| payload.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some(parser) = self.text_tools.as_mut() {
                    let segments = parser.push(delta);
                    self.emit_segments(segments, &mut effect.items);
                } else {
                    self.emit_text(delta, &mut effect.items);
                }
            }
            "thinking_start" => self.open(OpenBlock::Thinking, &mut effect.items),
            "thinking_delta" => {
                let delta = payload
                    .get("delta")
                    .or_else(|| payload.get("thinking"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.open(OpenBlock::Thinking, &mut effect.items);
                if !delta.is_empty() {
                    effect.items.push(sse(
                        "content_block_delta",
                        json!({
                            "type": "content_block_delta",
                            "index": self.next_block - 1,
                            "delta": {"type":"thinking_delta","thinking":delta}
                        }),
                    ));
                }
            }
            "thinking_complete" => self.close(&mut effect.items),
            "turn_usage" => {
                let usage = payload.get("turn_usage").unwrap_or(&payload);
                self.add_usage(usage);
                if let Some(resolved) = usage.get("resolved_model_id").and_then(Value::as_str) {
                    self.saw_upstream_model = true;
                    observe_resolved_model(self.mode, resolved);
                }
            }
            "tool_call" if self.text_tools.is_some() => {
                // 文本模式不接任何设备工具：回工具错误让模型改用文本协议。
                let call_id = payload
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| UpstreamError::bad_request("Quick tool_call 缺少 tool_call_id"))?;
                effect.control = Some(StreamControl::UnavailableTool(UnavailableToolCall {
                    call_id: call_id.to_owned(),
                    name: payload
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                }));
            }
            "tool_call" => match parse_tool_call(event, registry)? {
                IncomingToolCall::Invoke(call) => {
                    self.close(&mut effect.items);
                    let index = self.next_block;
                    self.next_block += 1;
                    effect.items.push(sse(
                        "content_block_start",
                        json!({
                            "type": "content_block_start",
                            "index": index,
                            "content_block": {
                                "type": "tool_use",
                                "id": call.call_id,
                                "name": call.client_name,
                                "input": {}
                            }
                        }),
                    ));
                    effect.items.push(sse("content_block_delta", json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": {"type":"input_json_delta","partial_json":call.input.to_string()}
                    })));
                    effect.items.push(sse(
                        "content_block_stop",
                        json!({
                            "type": "content_block_stop", "index": index
                        }),
                    ));
                    effect.control = Some(StreamControl::ToolCall(call));
                }
                IncomingToolCall::FetchSchemas {
                    call_id,
                    connectors,
                } => {
                    effect.control = Some(StreamControl::FetchSchemas {
                        call_id,
                        connectors,
                    });
                }
                IncomingToolCall::Unavailable(call) => {
                    effect.control = Some(StreamControl::UnavailableTool(call));
                }
            },
            "message_complete" => {
                if let Some(parser) = self.text_tools.as_mut() {
                    let segments = parser.finish();
                    self.emit_segments(segments, &mut effect.items);
                }
                let stop = if self.text_tool_calls() > 0 {
                    "tool_use"
                } else {
                    payload
                    .get("stop_reason")
                    .or_else(|| payload.get("stopReason"))
                    .and_then(Value::as_str)
                    .unwrap_or("end_turn")
                };
                effect.items.extend(self.finish(stop));
                effect.control = Some(StreamControl::Complete);
            }
            "message_start"
            | "text_complete"
            | "tool_start"
            | "tool_arguments"
            | "tool_progress"
            | "tool_result"
            | "tool_error"
            | "routing_decision"
            | "session_sync"
            | "selected_spaces_list"
            | "settings" => {}
            _ => {
                tracing::debug!(event_type = kind, "quick 忽略不影响正文的上游事件");
            }
        }
        Ok(effect)
    }

    pub fn finish_tool_use(&mut self) -> Vec<StreamItem> {
        self.finish("tool_use")
    }

    fn open(&mut self, kind: OpenBlock, items: &mut Vec<StreamItem>) {
        if self.open_block == Some(kind) {
            return;
        }
        self.close(items);
        let index = self.next_block;
        self.next_block += 1;
        let block = match kind {
            OpenBlock::Text => json!({"type":"text","text":""}),
            OpenBlock::Thinking => json!({"type":"thinking","thinking":""}),
        };
        items.push(sse(
            "content_block_start",
            json!({
                "type": "content_block_start", "index": index, "content_block": block
            }),
        ));
        self.open_block = Some(kind);
    }

    fn close(&mut self, items: &mut Vec<StreamItem>) {
        if self.open_block.take().is_some() {
            items.push(sse(
                "content_block_stop",
                json!({
                    "type": "content_block_stop", "index": self.next_block - 1
                }),
            ));
        }
    }

    fn finish(&mut self, stop_reason: &str) -> Vec<StreamItem> {
        let mut items = Vec::new();
        self.close(&mut items);
        if self.next_block == 0 {
            self.open(OpenBlock::Text, &mut items);
            self.close(&mut items);
        }
        let stop_reason = match stop_reason {
            "max_tokens" => "max_tokens",
            "stop_sequence" => "stop_sequence",
            _ if stop_reason == "tool_use" => "tool_use",
            _ => "end_turn",
        };
        items.push(StreamItem::Usage(self.usage.clone()));
        let (input, cache_read, cache_creation) = match self.client_context_tokens {
            Some(tokens) => (tokens, 0, 0),
            None => (
                self.usage.input_tokens,
                self.usage.cache_read_tokens,
                self.usage.cache_creation_tokens,
            ),
        };
        items.push(sse(
            "message_delta",
            json!({
                "type": "message_delta",
                "delta": {"stop_reason": stop_reason, "stop_sequence": null},
                "usage": {
                    "input_tokens": input,
                    "output_tokens": self.usage.output_tokens,
                    "cache_read_input_tokens": cache_read,
                    "cache_creation_input_tokens": cache_creation
                }
            }),
        ));
        items.push(sse("message_stop", json!({"type":"message_stop"})));
        items
    }

    fn add_usage(&mut self, usage: &Value) {
        self.usage.input_tokens = self
            .usage
            .input_tokens
            .saturating_add(number(usage, "input_tokens"));
        self.usage.output_tokens = self
            .usage
            .output_tokens
            .saturating_add(number(usage, "output_tokens"));
        self.usage.cache_read_tokens = self
            .usage
            .cache_read_tokens
            .saturating_add(number(usage, "cache_read_tokens"));
        self.usage.cache_creation_tokens = self
            .usage
            .cache_creation_tokens
            .saturating_add(number(usage, "cache_write_tokens"));
    }

    #[cfg(test)]
    fn saw_model(&self) -> bool {
        self.saw_upstream_model
    }
}

fn number(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn sse(event: &str, data: Value) -> StreamItem {
    StreamItem::Sse(SseEvent::new(event, data))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event_type(item: &StreamItem) -> String {
        match item {
            StreamItem::Sse(event) => event.event.clone(),
            StreamItem::Usage(_) => "usage".to_owned(),
            StreamItem::UpstreamCut => "cut".to_owned(),
            StreamItem::UpstreamKeepAlive => "keepalive".to_owned(),
        }
    }

    #[test]
    fn 文本思考与usage转_anthropic流() {
        let mut converter = StreamConverter::new("quick-fast", AgentMode::Fast);
        assert_eq!(event_type(&converter.start()), "message_start");
        let registry = ToolRegistry::default();
        let thinking = converter
            .push(
                &json!({"type":"thinking_delta","payload":{"delta":"分析"}}),
                &registry,
            )
            .unwrap();
        assert_eq!(event_type(&thinking.items[1]), "content_block_delta");
        let text = converter
            .push(
                &json!({"type":"text_delta","payload":{"delta":"回答"}}),
                &registry,
            )
            .unwrap();
        let StreamItem::Sse(delta) = &text.items[2] else {
            panic!("文本事件应包含 delta")
        };
        assert_eq!(delta.data["delta"]["text"], "回答");
        let done = converter
            .push(&json!({"type":"turn_usage","payload":{"input_tokens":10,"output_tokens":3,"cache_read_tokens":2,"cache_write_tokens":4,"resolved_model_id":"us.anthropic.claude-haiku-5-5"}}), &registry)
            .unwrap();
        assert!(done.items.is_empty());
        let done = converter
            .push(&json!({"type":"message_complete","payload":{}}), &registry)
            .unwrap();
        assert!(matches!(done.control, Some(StreamControl::Complete)));
        assert!(done.items.iter().any(|item| matches!(item, StreamItem::Usage(usage) if usage.input_tokens == 10 && usage.cache_creation_tokens == 4)));
        assert!(converter.saw_model());
    }

    #[test]
    fn 工具块保留call_id和参数() {
        let registry = ToolRegistry::new(vec![crate::tools::QuickTool {
            registered_name: "connector__echo".to_owned(),
            model_name: "outpost.echo".to_owned(),
            client_name: "Echo".to_owned(),
            connector_id: "mcp__echo".to_owned(),
            description: String::new(),
            input_schema: json!({"type":"object"}),
        }])
        .unwrap();
        let mut converter = StreamConverter::new("quick-fast", AgentMode::Fast);
        let effect = converter
            .push(&json!({"type":"tool_call","payload":{"tool_call_id":"call-1","tool_name":"connector__echo","arguments":{"params":{"arguments":{"text":"甲"}}},"timeout_ms":300000}}), &registry)
            .unwrap();
        assert!(matches!(effect.control, Some(StreamControl::ToolCall(_))));
        let StreamItem::Sse(start) = &effect.items[0] else {
            panic!("首项应为 tool_use start")
        };
        assert_eq!(start.data["content_block"]["id"], "call-1");
        assert_eq!(start.data["content_block"]["name"], "Echo");
        let finished = converter.finish_tool_use();
        assert!(finished.iter().any(|item| matches!(item, StreamItem::Sse(event) if event.event == "message_delta" && event.data["delta"]["stop_reason"] == "tool_use")));
    }

    #[test]
    fn 客户端usage报客户端上下文而计费保留上游真实值() {
        let registry = ToolRegistry::default();
        let mut converter = StreamConverter::new("quick-fast", AgentMode::Fast)
            .with_text_tools(Default::default(), None)
            .with_client_context(1234);
        converter
            .push(&json!({"type":"turn_usage","payload":{"turn_usage":{"input_tokens":6,"output_tokens":50,"cache_read_tokens":100000,"cache_write_tokens":38000}}}), &registry)
            .unwrap();
        let effect = converter
            .push(&json!({"type":"message_complete","payload":{}}), &registry)
            .unwrap();
        let billing = effect.items.iter().find_map(|item| match item {
            StreamItem::Usage(usage) => Some(usage.clone()),
            _ => None,
        }).unwrap();
        assert_eq!(billing.cache_read_tokens, 100000);
        assert_eq!(billing.cache_creation_tokens, 38000);
        let delta = effect.items.iter().find_map(|item| match item {
            StreamItem::Sse(event) if event.event == "message_delta" => Some(event.data.clone()),
            _ => None,
        }).unwrap();
        assert_eq!(delta["usage"]["input_tokens"], 1234);
        assert_eq!(delta["usage"]["cache_read_input_tokens"], 0);
        assert_eq!(delta["usage"]["output_tokens"], 50);
    }
}
