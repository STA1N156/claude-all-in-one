use std::time::Duration;

use gw_core::provider::StreamItem;
use gw_quick::models::AgentMode;
use gw_quick::stream::{StreamControl, StreamConverter};
use gw_quick::tools::{
    parse_tool_call, InboundToolResult, IncomingToolCall, QuickTool, ToolRegistry, ToolTracker,
};
use gw_quick::transport::reject_control_event;
use serde_json::{json, Value};
use tokio::time::Instant;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/quick-events.json")).unwrap()
}

fn registry() -> ToolRegistry {
    ToolRegistry::new(vec![QuickTool {
        registered_name: "connector__echo".to_owned(),
        model_name: "outpost.echo".to_owned(),
        client_name: "Echo".to_owned(),
        connector_id: "mcp__echo".to_owned(),
        description: "无副作用测试工具".to_owned(),
        input_schema: json!({"type":"object","properties":{"text":{"type":"string"}}}),
    }])
    .unwrap()
}

#[test]
fn 公开文本帧结构可转成完整_anthropic流() {
    let mut converter = StreamConverter::new("quick-fast", AgentMode::Fast);
    let mut completed = false;
    let mut usage_seen = false;
    for event in fixture()["text_turn"].as_array().unwrap() {
        let effect = converter.push(event, &registry()).unwrap();
        for item in effect.items {
            if matches!(item, StreamItem::Usage(_)) {
                usage_seen = true;
            }
        }
        completed |= matches!(effect.control, Some(StreamControl::Complete));
    }
    assert!(completed && usage_seen);
}

#[test]
fn 公开并行帧可独立注册并逆序回结果() {
    let registry = registry();
    let mut tracker = ToolTracker::default();
    let now = Instant::now();
    for event in fixture()["parallel_tool_calls"].as_array().unwrap() {
        let IncomingToolCall::Invoke(call) = parse_tool_call(event, &registry).unwrap() else {
            panic!("fixture 应为设备工具")
        };
        tracker
            .register(&call, Duration::from_secs(270), now)
            .unwrap();
    }
    for (id, text) in [("call-beta", "beta-205"), ("call-alpha", "alpha-104")] {
        let result = InboundToolResult::parse(&json!({
            "type":"tool_result","tool_use_id":id,"content":text,"is_error":false
        }))
        .unwrap();
        let frame = tracker.take_result(&result, now).unwrap();
        assert_eq!(frame["payload"]["tool_call_id"], id);
        assert_eq!(frame["payload"]["result"]["content"][0]["text"], text);
    }
    assert!(tracker.is_empty());
}

#[test]
fn 公开schema与permission帧按既定策略处理() {
    let IncomingToolCall::FetchSchemas {
        call_id,
        connectors,
    } = parse_tool_call(&fixture()["schema_call"], &registry()).unwrap()
    else {
        panic!("fixture 应为 Schema 请求")
    };
    let response = registry().schema_result(&call_id, &connectors).unwrap();
    assert_eq!(response["type"], "tool_result");
    assert!(reject_control_event(&fixture()["permission_request"]).is_err());
}
