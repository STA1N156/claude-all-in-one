use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use gw_core::account::Account;
use gw_core::error::UpstreamError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::time::Instant;

pub const TOOL_RESULT_FRAME_CAP: usize = 250_000;
pub const TRUNCATED_MARKER: &str = "\n\n[TRUNCATED — file too large for device relay]";
pub const FETCH_TOOL_SCHEMAS: &str = "fetch_tool_schemas";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuickTool {
    pub registered_name: String,
    pub model_name: String,
    pub client_name: String,
    pub connector_id: String,
    #[serde(default)]
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, Default)]
pub struct ToolRegistry {
    tools: Vec<QuickTool>,
}

impl ToolRegistry {
    pub fn from_account(account: &Account) -> Result<Self, UpstreamError> {
        let tools = account
            .extra
            .get("quick_tools")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| {
                UpstreamError::bad_request(format!("quick_tools 配置不是合法工具数组：{error}"))
            })?
            .unwrap_or_default();
        Self::new(tools)
    }

    pub fn new(tools: Vec<QuickTool>) -> Result<Self, UpstreamError> {
        let mut names = BTreeSet::new();
        for tool in &tools {
            for value in [
                &tool.registered_name,
                &tool.model_name,
                &tool.client_name,
                &tool.connector_id,
            ] {
                if value.trim().is_empty() || value.len() > 256 {
                    return Err(UpstreamError::bad_request(
                        "quick_tools 的名称与 connector_id 必须非空且不超过 256 字符",
                    ));
                }
            }
            if !tool.input_schema.is_object() {
                return Err(UpstreamError::bad_request(format!(
                    "quick_tools 中 {} 的 input_schema 必须是 JSON object",
                    tool.client_name
                )));
            }
            for name in [&tool.registered_name, &tool.model_name, &tool.client_name] {
                if !names.insert(name.clone()) {
                    return Err(UpstreamError::bad_request(format!(
                        "quick_tools 存在重复工具名 {name}"
                    )));
                }
            }
        }
        Ok(Self { tools })
    }

    pub fn validate_declared(&self, declared: Option<&Vec<Value>>) -> Result<(), UpstreamError> {
        let Some(declared) = declared else {
            return Ok(());
        };
        for tool in declared {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
            let Some(registered) = self.by_client_name(name) else {
                return Err(UpstreamError::bad_request_visible(format!(
                    "下游工具 {name:?} 不在该 Quick 账号已注册映射中；第一版不会静默丢弃工具"
                )));
            };
            let schema = tool.get("input_schema").unwrap_or(&Value::Null);
            if schema != &registered.input_schema {
                return Err(UpstreamError::bad_request_visible(format!(
                    "下游工具 {name:?} 的 input_schema 与账号预注册 Schema 不一致；请使用预注册版本"
                )));
            }
        }
        Ok(())
    }

    pub fn for_declared(&self, declared: Option<&Vec<Value>>) -> Result<Self, UpstreamError> {
        self.validate_declared(declared)?;
        let declared_names = declared
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool.get("name").and_then(Value::as_str))
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        Ok(Self {
            tools: self
                .tools
                .iter()
                .filter(|tool| declared_names.contains(tool.client_name.as_str()))
                .cloned()
                .collect(),
        })
    }

    pub fn by_client_name(&self, name: &str) -> Option<&QuickTool> {
        self.tools.iter().find(|tool| tool.client_name == name)
    }

    pub fn by_upstream_name(&self, name: &str) -> Option<&QuickTool> {
        self.tools
            .iter()
            .find(|tool| tool.registered_name == name || tool.model_name == name)
    }

    pub fn model_names(&self) -> Vec<&str> {
        let mut names = self
            .tools
            .iter()
            .map(|tool| tool.model_name.as_str())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    }

    pub fn unavailable_tool_message(&self) -> String {
        let names = self.model_names();
        let available = if names.is_empty() {
            "无".to_owned()
        } else {
            names.join(", ")
        };
        format!("该工具在此环境不可用；可用工具：{available}")
    }

    pub fn prompt_guidance(&self) -> String {
        let mut tools = self.tools.iter().collect::<Vec<_>>();
        tools.sort_by(|left, right| {
            left.client_name
                .cmp(&right.client_name)
                .then_with(|| left.model_name.cmp(&right.model_name))
        });
        let mut guidance =
            "工具名对照（只能调用右侧的完整模型可见名；其他工具均不可用）：".to_owned();
        if tools.is_empty() {
            guidance.push_str("\n本轮无可用工具；不要调用任何工具。");
            return guidance;
        }
        for tool in tools {
            guidance.push_str(&format!("\n{} → {}", tool.client_name, tool.model_name));
        }
        guidance
    }

    pub fn schema_result(
        &self,
        call_id: &str,
        connectors: &[String],
    ) -> Result<Value, UpstreamError> {
        let mut schemas = Map::new();
        for connector in connectors {
            let mut connector_tools = Map::new();
            for tool in self
                .tools
                .iter()
                .filter(|tool| &tool.connector_id == connector)
            {
                connector_tools.insert(tool.registered_name.clone(), tool.input_schema.clone());
            }
            schemas.insert(connector.clone(), Value::Object(connector_tools));
        }
        Ok(tool_result_frame(
            call_id,
            json!({"schemas": schemas}),
            None,
        ))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeviceCall {
    pub call_id: String,
    pub client_name: String,
    pub input: Value,
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnavailableToolCall {
    pub call_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IncomingToolCall {
    FetchSchemas {
        call_id: String,
        connectors: Vec<String>,
    },
    Invoke(DeviceCall),
    Unavailable(UnavailableToolCall),
}

pub fn parse_tool_call(
    event: &Value,
    registry: &ToolRegistry,
) -> Result<IncomingToolCall, UpstreamError> {
    let payload = event.get("payload").cloned().unwrap_or(Value::Null);
    let call_id = payload
        .get("tool_call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 256)
        .ok_or_else(|| UpstreamError::bad_request("Quick tool_call 缺少合法 tool_call_id"))?
        .to_owned();
    let name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = payload.get("arguments").cloned().unwrap_or(Value::Null);
    if name == FETCH_TOOL_SCHEMAS {
        let connectors = arguments
            .get("connector_ids")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if connectors.is_empty() {
            return Err(UpstreamError::bad_request(
                "Quick fetch_tool_schemas 未提供 connector_ids",
            ));
        }
        return Ok(IncomingToolCall::FetchSchemas {
            call_id,
            connectors,
        });
    }
    let Some(tool) = registry.by_upstream_name(name) else {
        return Ok(IncomingToolCall::Unavailable(UnavailableToolCall {
            call_id,
            name: name.to_owned(),
        }));
    };
    let input = arguments
        .pointer("/params/arguments")
        .or_else(|| arguments.get("arguments"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !input.is_object() {
        return Err(UpstreamError::bad_request(format!(
            "Quick 工具 {name:?} 的 arguments 不是 JSON object"
        )));
    }
    let timeout_ms = payload
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(300_000)
        .clamp(1, 300_000);
    Ok(IncomingToolCall::Invoke(DeviceCall {
        call_id,
        client_name: tool.client_name.clone(),
        input,
        timeout: Duration::from_millis(timeout_ms),
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundToolResult {
    pub tool_use_id: String,
    pub content: Vec<String>,
    pub is_error: bool,
}

impl InboundToolResult {
    pub fn parse(block: &Value) -> Result<Self, UpstreamError> {
        let tool_use_id = block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| UpstreamError::bad_request_visible("tool_result 缺少 tool_use_id"))?
            .to_owned();
        let content = match block.get("content") {
            Some(Value::String(text)) => vec![text.clone()],
            Some(Value::Array(blocks)) => blocks
                .iter()
                .map(|block| {
                    if block.get("type").and_then(Value::as_str) != Some("text") {
                        return Err(UpstreamError::bad_request_visible(
                            "Quick 第一版的 tool_result 只接受文本内容",
                        ));
                    }
                    Ok(block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned())
                })
                .collect::<Result<Vec<_>, _>>()?,
            None | Some(Value::Null) => Vec::new(),
            _ => {
                return Err(UpstreamError::bad_request_visible(
                    "tool_result.content 必须是字符串或文本块数组",
                ));
            }
        };
        Ok(Self {
            tool_use_id,
            content,
            is_error: block
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    pub fn to_quick_result(&self) -> Value {
        json!({
            "content": self.content.iter().map(|text| json!({"type":"text","text":text})).collect::<Vec<_>>(),
            "isError": self.is_error,
        })
    }
}

#[derive(Debug, Clone)]
struct PendingTool {
    deadline: Instant,
}

#[derive(Debug, Default)]
pub struct ToolTracker {
    pending: BTreeMap<String, PendingTool>,
}

impl ToolTracker {
    pub fn register(
        &mut self,
        call: &DeviceCall,
        local_cap: Duration,
        now: Instant,
    ) -> Result<(), UpstreamError> {
        if self.pending.contains_key(&call.call_id) {
            return Err(UpstreamError::bad_request(format!(
                "Quick 重复发送 tool_call_id={}",
                call.call_id
            )));
        }
        self.pending.insert(
            call.call_id.clone(),
            PendingTool {
                deadline: now + local_cap.min(call.timeout),
            },
        );
        Ok(())
    }

    pub fn prepare_results(
        &self,
        results: &[InboundToolResult],
        now: Instant,
    ) -> Result<Vec<Value>, UpstreamError> {
        let mut seen = BTreeSet::new();
        for result in results {
            let pending = self.pending.get(&result.tool_use_id).ok_or_else(|| {
                UpstreamError::bad_request_visible(format!(
                    "tool_result 的 tool_use_id={:?} 不属于当前挂起调用；未发送任何结果",
                    result.tool_use_id
                ))
            })?;
            if now >= pending.deadline {
                return Err(UpstreamError::bad_request_visible(
                    "工具执行已超过 270 秒期限；未发送任何结果",
                ));
            }
            if !seen.insert(&result.tool_use_id) {
                return Err(UpstreamError::bad_request_visible(format!(
                    "tool_use_id={:?} 的 tool_result 重复；未发送任何结果",
                    result.tool_use_id
                )));
            }
        }
        if seen.len() != self.pending.len() {
            let missing = self
                .pending
                .keys()
                .filter(|id| !seen.contains(id))
                .cloned()
                .collect::<Vec<_>>();
            return Err(UpstreamError::bad_request_visible(format!(
                "本请求未带齐所有并行 tool_result，缺少 {missing:?}；未发送任何结果，会话仍在等待，请带齐后重试"
            )));
        }
        Ok(results.iter().map(bounded_tool_result).collect())
    }

    pub fn complete_result(&mut self, call_id: &str) {
        self.pending.remove(call_id);
    }

    pub fn take_result(
        &mut self,
        result: &InboundToolResult,
        now: Instant,
    ) -> Result<Value, UpstreamError> {
        let pending = self.pending.get(&result.tool_use_id).ok_or_else(|| {
            UpstreamError::bad_request_visible(format!(
                "tool_result 的 tool_use_id={:?} 不属于当前挂起调用",
                result.tool_use_id
            ))
        })?;
        if now >= pending.deadline {
            return Err(UpstreamError::bad_request_visible(
                "工具执行已超过 270 秒期限；上游已收到顶层 error，下次请求将自动重建会话",
            ));
        }
        self.pending.remove(&result.tool_use_id);
        Ok(bounded_tool_result(result))
    }

    pub fn expire_due(&mut self, now: Instant) -> Vec<String> {
        let expired: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| now >= pending.deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            self.pending.remove(id);
        }
        expired
    }

    pub fn drain(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending).into_keys().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }
}

pub fn tool_timeout_frame(call_id: &str) -> Value {
    tool_result_frame(
        call_id,
        Value::Null,
        Some("caio tool execution exceeded 270 seconds".to_owned()),
    )
}

pub fn tool_error_frame(call_id: &str, message: &str) -> Value {
    tool_result_frame(call_id, Value::Null, Some(message.to_owned()))
}

pub fn tool_result_frame(call_id: &str, result: Value, error: Option<String>) -> Value {
    json!({
        "type": "tool_result",
        "payload": {"tool_call_id": call_id, "result": result, "error": error}
    })
}

pub fn bounded_tool_result(result: &InboundToolResult) -> Value {
    let call_id = &result.tool_use_id;
    let original = tool_result_frame(call_id, result.to_quick_result(), None);
    if encoded_len(&original) <= TOOL_RESULT_FRAME_CAP {
        return original;
    }
    let original_bytes = encoded_len(&original);
    let joined = result.content.join("\n");
    let allowed = TOOL_RESULT_FRAME_CAP * 83 / 100;
    let shortened = truncate_utf8(&joined, allowed) + TRUNCATED_MARKER;
    let shortened_result = json!({
        "content": [{"type":"text","text":shortened}],
        "isError": result.is_error,
    });
    let shortened = tool_result_frame(call_id, shortened_result, None);
    if encoded_len(&shortened) <= TOOL_RESULT_FRAME_CAP {
        return shortened;
    }
    tool_result_frame(
        call_id,
        json!({
            "truncated": true,
            "error": format!("Result too large ({original_bytes} bytes) for device relay")
        }),
        None,
    )
}

fn encoded_len(value: &Value) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> ToolRegistry {
        ToolRegistry::new(vec![QuickTool {
            registered_name: "connector__echo".to_owned(),
            model_name: "outpost.echo".to_owned(),
            client_name: "Echo".to_owned(),
            connector_id: "mcp__echo".to_owned(),
            description: "测试 echo".to_owned(),
            input_schema: json!({"type":"object","properties":{"text":{"type":"string"}}}),
        }])
        .unwrap()
    }

    fn call(id: &str, input: &str) -> Value {
        json!({
            "type":"tool_call",
            "payload": {
                "tool_call_id": id,
                "tool_name": "connector__echo",
                "arguments": {"params": {"arguments": {"text": input}}},
                "timeout_ms": 300000
            }
        })
    }

    #[test]
    fn 三方名称精确映射且参数不猜前缀() {
        let IncomingToolCall::Invoke(call) =
            parse_tool_call(&call("call-1", "值"), &registry()).unwrap()
        else {
            panic!("应为设备调用")
        };
        assert_eq!(call.client_name, "Echo");
        assert_eq!(call.input["text"], "值");
    }

    #[test]
    fn 未注册工具解析为不可用调用() {
        let mut event = call("call-1", "值");
        event["payload"]["tool_name"] = json!("unknown__tool");
        let IncomingToolCall::Unavailable(call) = parse_tool_call(&event, &registry()).unwrap()
        else {
            panic!("未注册工具应走轮内容错")
        };
        assert_eq!(call.call_id, "call-1");
        assert_eq!(call.name, "unknown__tool");
        let declared = vec![json!({"name":"Other","input_schema":{"type":"object"}})];
        assert!(registry().validate_declared(Some(&declared)).is_err());
    }

    #[test]
    fn 并行调用按id独立且允许乱序结果() {
        let mut tracker = ToolTracker::default();
        let now = Instant::now();
        for (id, text) in [("call-a", "甲"), ("call-b", "乙")] {
            let IncomingToolCall::Invoke(call) =
                parse_tool_call(&call(id, text), &registry()).unwrap()
            else {
                unreachable!()
            };
            tracker
                .register(&call, Duration::from_secs(270), now)
                .unwrap();
        }
        assert_eq!(tracker.len(), 2);
        let second =
            InboundToolResult::parse(&json!({"tool_use_id":"call-b","content":"乙"})).unwrap();
        let first =
            InboundToolResult::parse(&json!({"tool_use_id":"call-a","content":"甲"})).unwrap();
        assert_eq!(
            tracker.take_result(&second, now).unwrap()["payload"]["tool_call_id"],
            "call-b"
        );
        assert_eq!(
            tracker.take_result(&first, now).unwrap()["payload"]["tool_call_id"],
            "call-a"
        );
        assert!(tracker.is_empty());
    }

    #[test]
    fn 结果未带齐或重复时预检失败且不消耗挂起调用() {
        let mut tracker = ToolTracker::default();
        let now = Instant::now();
        for id in ["call-a", "call-b"] {
            let IncomingToolCall::Invoke(call) =
                parse_tool_call(&call(id, id), &registry()).unwrap()
            else {
                unreachable!()
            };
            tracker
                .register(&call, Duration::from_secs(270), now)
                .unwrap();
        }
        let one =
            InboundToolResult::parse(&json!({"tool_use_id":"call-a","content":"甲"})).unwrap();
        let error = tracker
            .prepare_results(std::slice::from_ref(&one), now)
            .unwrap_err();
        assert!(error.client_message().contains("未发送任何结果"));
        assert!(error.client_message().contains("call-b"));
        assert_eq!(tracker.len(), 2);
        let error = tracker
            .prepare_results(&[one.clone(), one.clone()], now)
            .unwrap_err();
        assert!(error.client_message().contains("重复"));
        assert_eq!(tracker.len(), 2);
        let two =
            InboundToolResult::parse(&json!({"tool_use_id":"call-b","content":"乙"})).unwrap();
        let frames = tracker.prepare_results(&[one, two], now).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(tracker.len(), 2, "预检本身仍不消耗挂起调用");
    }

    #[test]
    fn 工具超时产生顶层error() {
        let mut tracker = ToolTracker::default();
        let now = Instant::now();
        let IncomingToolCall::Invoke(call) =
            parse_tool_call(&call("call-1", "值"), &registry()).unwrap()
        else {
            unreachable!()
        };
        tracker
            .register(&call, Duration::from_secs(270), now)
            .unwrap();
        assert_eq!(
            tracker.expire_due(now + Duration::from_secs(269)),
            Vec::<String>::new()
        );
        assert_eq!(
            tracker.expire_due(now + Duration::from_secs(270)),
            vec!["call-1"]
        );
        let frame = tool_timeout_frame("call-1");
        assert_eq!(frame["payload"]["result"], Value::Null);
        assert!(frame["payload"]["error"].as_str().unwrap().contains("270"));
    }

    #[test]
    fn 整帧按utf8字节截断并带标记() {
        let result = InboundToolResult {
            tool_use_id: "call-large".to_owned(),
            content: vec!["汉".repeat(150_000)],
            is_error: false,
        };
        let frame = bounded_tool_result(&result);
        assert!(encoded_len(&frame) <= TOOL_RESULT_FRAME_CAP);
        let text = frame["payload"]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains(TRUNCATED_MARKER));
        assert!(text.is_char_boundary(text.len()));
    }

    #[test]
    fn 工具说明稳定排序且错误只列模型可见名() {
        let mut tools = vec![
            QuickTool {
                registered_name: "connector__z".to_owned(),
                model_name: "outpost.z".to_owned(),
                client_name: "zeta".to_owned(),
                connector_id: "mcp__z".to_owned(),
                description: String::new(),
                input_schema: json!({"type":"object"}),
            },
            QuickTool {
                registered_name: "connector__a".to_owned(),
                model_name: "outpost.a".to_owned(),
                client_name: "alpha".to_owned(),
                connector_id: "mcp__a".to_owned(),
                description: String::new(),
                input_schema: json!({"type":"object"}),
            },
        ];
        let registry = ToolRegistry::new(tools.clone()).unwrap();
        tools.reverse();
        let reversed = ToolRegistry::new(tools).unwrap();
        assert_eq!(registry.prompt_guidance(), reversed.prompt_guidance());
        assert!(registry
            .prompt_guidance()
            .contains("alpha → outpost.a\nzeta → outpost.z"));
        assert_eq!(
            registry.unavailable_tool_message(),
            "该工具在此环境不可用；可用工具：outpost.a, outpost.z"
        );
    }

    #[test]
    fn schema按账号配置应答() {
        let frame = registry()
            .schema_result("schema-1", &["mcp__echo".to_owned()])
            .unwrap();
        assert_eq!(
            frame["payload"]["result"]["schemas"]["mcp__echo"]["connector__echo"]["type"],
            "object"
        );
    }

    #[test]
    fn 工具解析与schema都限制在本轮声明范围() {
        let declared = vec![json!({
            "name":"Echo",
            "input_schema":{"type":"object","properties":{"text":{"type":"string"}}}
        })];
        let scoped = registry().for_declared(Some(&declared)).unwrap();
        assert!(scoped.by_upstream_name("connector__echo").is_some());
        let frame = scoped
            .schema_result("schema-1", &["mcp__echo".to_owned()])
            .unwrap();
        assert!(frame["payload"]["result"]["schemas"]["mcp__echo"]["connector__echo"].is_object());

        let undeclared = registry().for_declared(None).unwrap();
        assert!(undeclared.by_upstream_name("connector__echo").is_none());
        assert!(matches!(
            parse_tool_call(&call("call-1", "值"), &undeclared),
            Ok(IncomingToolCall::Unavailable(_))
        ));
        let frame = undeclared
            .schema_result("schema-2", &["mcp__echo".to_owned()])
            .unwrap();
        assert_eq!(
            frame["payload"]["result"]["schemas"]["mcp__echo"],
            json!({})
        );
    }
}
