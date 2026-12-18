//! Claude Code / MCP 工具集与 1.6.42 真机工具的离线转换 golden。

use std::collections::HashMap;

use serde_json::Value;

use super::tools::convert_tools;
use crate::kiro_types::conversation::{
    ConversationState, CurrentMessage, UserInputMessage, UserInputMessageContext,
};
use crate::kiro_types::request::KiroRequest;

fn convert(values: Vec<Value>) -> (Vec<crate::kiro_types::tool::Tool>, HashMap<String, String>) {
    let tools = Some(
        values
            .into_iter()
            .map(|value| serde_json::from_value(value).unwrap())
            .collect(),
    );
    let mut names = HashMap::new();
    let mut repair = HashMap::new();
    let converted = convert_tools(&tools, &mut names, &mut repair, true);
    (converted, names)
}

fn tool(name: &str, schema: Value) -> Value {
    serde_json::json!({
        "name": name,
        "description": format!("{name} 描述"),
        "input_schema": schema
    })
}

#[test]
fn claude_code典型工具名与描述原样保留() {
    let names = [
        "Bash",
        "Read",
        "Edit",
        "Write",
        "Grep",
        "Glob",
        "Task",
        "TodoWrite",
    ];
    let (tools, mapping) = convert(
        names
            .into_iter()
            .map(|name| {
                tool(
                    name,
                    serde_json::json!({
                        "type":"object",
                        "properties":{"input":{"type":"string"}},
                        "required":["input"]
                    }),
                )
            })
            .collect(),
    );
    let actual: Vec<&str> = tools
        .iter()
        .map(|tool| tool.tool_specification.name.as_str())
        .collect();
    assert_eq!(actual, names);
    assert!(mapping.is_empty());
    for (name, tool) in names.into_iter().zip(tools) {
        assert_eq!(tool.tool_specification.description, format!("{name} 描述"));
    }
}

#[test]
fn mcp引用安全折叠且普通工具名不改名() {
    let (tools, mapping) = convert(vec![tool(
        "mcp__server__action",
        serde_json::json!({
            "type":"object",
            "$defs":{"Rows":{"type":"array","items":{"$ref":"#/$defs/Rows/items"}}},
            "properties":{
                "rows":{"anyOf":[{"$ref":"#/$defs/Rows"},{"type":"null"}]},
                "choice":{"oneOf":[{"type":"string"},{"type":"number"}]}
            }
        }),
    )]);
    assert!(mapping.is_empty());
    let schema = &tools[0].tool_specification.input_schema.json;
    assert_eq!(
        schema["properties"]["rows"]["type"],
        serde_json::json!(["array", "null"])
    );
    assert_eq!(
        schema["properties"]["rows"]["items"]["$ref"],
        "#/properties/rows/items"
    );
    assert!(schema["properties"]["choice"].get("oneOf").is_some());
    assert_eq!(schema["$defs"]["Rows"]["type"], "array");
}

#[test]
fn 只有超长mcp工具名保留哈希兜底与反向映射() {
    let long = "mcp__plugin_very_long_server_name__extremely_long_tool_name_exceeds_63";
    let (tools, mapping) = convert(vec![
        tool("read_file", serde_json::json!({"type":"object"})),
        tool(long, serde_json::json!({"type":"object"})),
    ]);
    assert_eq!(tools[0].tool_specification.name, "read_file");
    let short = &tools[1].tool_specification.name;
    assert!(short.len() <= 63);
    assert_eq!(mapping.get(short).map(String::as_str), Some(long));
    assert_eq!(mapping.len(), 1);
}

#[test]
fn 静态_仅kiro_runtime保留显式空tools存在位() {
    let make = |tools| crate::anthropic_types::MessagesRequest {
        model: "claude-sonnet-5.5".into(),
        max_tokens: 1024,
        messages: vec![crate::anthropic_types::Message {
            role: "user".into(),
            content: Value::String("hi".into()),
        }],
        stream: false,
        system: None,
        tools,
        tool_choice: None,
        thinking: None,
        output_config: None,
        metadata: None,
        context_management: None,
    };
    let explicit = make(Some(Vec::new()));
    for (wire, expected) in [
        (super::ConvertWire::KiroRuntime, true),
        (super::ConvertWire::Responses, false),
        (super::ConvertWire::Kiro, false),
    ] {
        let converted = super::convert_request_for(&explicit, "", wire).unwrap();
        assert_eq!(
            converted
                .conversation_state
                .current_message
                .user_input_message
                .user_input_message_context
                .tools_present,
            expected,
            "{wire:?}"
        );
    }
    let missing =
        super::convert_request_for(&make(None), "", super::ConvertWire::KiroRuntime).unwrap();
    assert!(
        !missing
            .conversation_state
            .current_message
            .user_input_message
            .user_input_message_context
            .tools_present
    );
}

#[test]
fn 真机_1_6_42_read_file工具原始json_golden() {
    let mut captured = tool(
        "read_file",
        serde_json::json!({
            "type":"object",
            "properties":{
                "path":{"type":"string","description":"<description>"},
                "offset":{"type":["number","null"],"description":"<description>"},
                "limit":{"type":["number","null"],"description":"<description>"}
            },
            "required":["path"],
            "additionalProperties":false
        }),
    );
    captured["description"] = Value::String("<description>".into());
    let (tools, mapping) = convert(vec![captured]);
    assert!(mapping.is_empty());
    let current = UserInputMessage::new("hi", "claude-sonnet-5.5")
        .with_context(UserInputMessageContext::new().with_tools(tools));
    let request = KiroRequest {
        conversation_state: ConversationState::new("03c28f0c-f525-ee50-1234-56789abcdef0")
            .with_current_message(CurrentMessage::new(current)),
        profile_arn: None,
        additional_model_request_fields: None,
        agent_mode: Some("vibe".into()),
        system_prompt: None,
    };
    let body = crate::responses::request_body(&request).unwrap();
    // 真机字段与嵌套 nullable 逐字；parameters document 按工作区 Value 既定键序。
    let expected = concat!(
        r#"{"type":"function","name":"read_file","description":"<description>","parameters":{"additionalProperties":false,"properties":{"limit":{"description":"<description>","type":["number","null"]},"offset":{"description":"<description>","type":["number","null"]},"path":{"description":"<description>","type":"string"}},"required":["path"],"type":"object"}}"#,
    );
    assert!(body.contains(expected), "真机工具形状变化: {body}");
}
