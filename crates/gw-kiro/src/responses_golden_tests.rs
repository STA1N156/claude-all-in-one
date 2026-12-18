//! 1.6.42 真机 Responses 全 body golden（自由文本已等类型脱敏）。

use serde_json::Value;

use crate::kiro_types::conversation::{
    AssistantMessage, ConversationState, CurrentMessage, HistoryAssistantMessage,
    HistoryUserMessage, Message, ReasoningContent, ReasoningText, UserInputMessage,
    UserInputMessageContext, UserMessage,
};
use crate::kiro_types::request::KiroRequest;
use crate::kiro_types::tool::{InputSchema, Tool, ToolResult, ToolSpecification, ToolUseEntry};
use crate::responses::ResponseBodyProfile;

/// 共享夹具:保持**原始强度** —— current 必须是 user 消息。
/// CLI39 的「current 为工具结果」形态走 `fixture_request_with` + cli_api_key 自己的夹具函数。
pub(crate) fn fixture_request(raw: &str) -> (KiroRequest, ResponseBodyProfile) {
    fixture_request_with(raw, false)
}

/// `current_may_be_tool_output` 只给 CLI39 侧夹具用;共享入口恒为 false。
pub(crate) fn fixture_request_with(
    raw: &str,
    current_may_be_tool_output: bool,
) -> (KiroRequest, ResponseBodyProfile) {
    let root: Value = serde_json::from_str(raw).unwrap();
    let model = root["model"].as_str().unwrap();
    let metadata = &root["metadata"];
    let inputs = root["input"].as_array().unwrap();
    let current = inputs.last().unwrap();
    let current_tool_output = current["type"] == "function_call_output";
    if current_may_be_tool_output {
        assert!(current["role"] == "user" || current_tool_output);
    } else {
        assert_eq!(
            current["role"], "user",
            "共享夹具的 current 必须是 user 消息(CLI39 工具结果形态请走自己的夹具函数)"
        );
    }
    let mut history = Vec::new();
    let mut pending_reasoning = None;
    for item in &inputs[..inputs.len() - 1] {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                let envelope: Value =
                    serde_json::from_str(item["encrypted_content"].as_str().unwrap()).unwrap();
                pending_reasoning = Some(ReasoningContent::ReasoningText {
                    reasoning_text: ReasoningText {
                        text: envelope["reasoningText"]["text"].as_str().unwrap().into(),
                        signature: envelope["reasoningText"]["signature"]
                            .as_str()
                            .unwrap()
                            .into(),
                    },
                });
            }
            Some("function_call") => {
                let arguments = item["arguments"].as_str().unwrap();
                let input = serde_json::from_str(arguments)
                    .unwrap_or_else(|_| Value::String(arguments.into()));
                let mut assistant =
                    AssistantMessage::new("").with_tool_uses(vec![ToolUseEntry::new(
                        item["call_id"].as_str().unwrap(),
                        item["name"].as_str().unwrap(),
                    )
                    .with_input(input)]);
                assistant.reasoning_content = pending_reasoning.take();
                history.push(Message::Assistant(HistoryAssistantMessage {
                    assistant_response_message: assistant,
                }));
            }
            Some("function_call_output") => {
                let user = UserMessage::new("", model).with_context(
                    UserInputMessageContext::new().with_tool_results(vec![ToolResult::success(
                        item["call_id"].as_str().unwrap(),
                        item["output"].as_str().unwrap(),
                    )]),
                );
                history.push(Message::User(HistoryUserMessage {
                    user_input_message: user,
                }));
            }
            _ if item["role"] == "user" => {
                history.push(Message::User(HistoryUserMessage::new(
                    item["content"].as_str().unwrap(),
                    model,
                )));
            }
            _ if item["role"] == "assistant" => {
                let mut assistant = AssistantMessage::new(item["content"].as_str().unwrap());
                assistant.reasoning_content = pending_reasoning.take();
                history.push(Message::Assistant(HistoryAssistantMessage {
                    assistant_response_message: assistant,
                }));
            }
            other => panic!("未知真机 input 项: {other:?}"),
        }
    }
    assert!(
        pending_reasoning.is_none(),
        "reasoning 必须归属后续 assistant"
    );
    let tools = root["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .map(|tool| Tool {
                    tool_specification: ToolSpecification {
                        name: tool["name"].as_str().unwrap().into(),
                        description: tool["description"].as_str().unwrap().into(),
                        input_schema: InputSchema::from_json(tool["parameters"].clone()),
                    },
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let current_content = if current_tool_output { "" } else { current["content"].as_str().unwrap() };
    let mut current_context = UserInputMessageContext::new().with_tools(tools);
    if current_tool_output {
        current_context = current_context.with_tool_results(vec![ToolResult::success(
            current["call_id"].as_str().unwrap(),
            current["output"].as_str().unwrap(),
        )]);
    }
    let current_message = UserInputMessage::new(current_content, model).with_context(current_context);
    let state = ConversationState::new(metadata["kiro:conversation_id"].as_str().unwrap())
        .with_current_message(CurrentMessage::new(current_message))
        .with_history(history)
        .with_agent_continuation_id(metadata["kiro:agent_continuation_id"].as_str().unwrap());
    let mut state = state;
    state.root_conversation_id = Some(
        metadata["kiro:root_conversation_id"]
            .as_str()
            .unwrap()
            .into(),
    );
    state.agent_task_type = metadata
        .get("kiro:agent_task_type")
        .and_then(Value::as_str)
        .map(str::to_string);
    let reasoning = root.get("reasoning").map(|reasoning| {
        let mut fields = serde_json::Map::new();
        if let Some(effort) = reasoning.get("effort") {
            fields.insert("output_config".into(), serde_json::json!({"effort":effort}));
        }
        if reasoning.get("type").is_some() || reasoning.get("summary").is_some() {
            fields.insert(
                "thinking".into(),
                serde_json::json!({"type":reasoning.get("type"),"display":reasoning.get("summary")}),
            );
        }
        Value::Object(fields)
    });
    let mode = metadata["kiro:mode_identifier"].as_str().unwrap();
    let request = KiroRequest {
        conversation_state: state,
        profile_arn: root
            .get("profileArn")
            .and_then(Value::as_str)
            .map(str::to_string),
        additional_model_request_fields: reasoning,
        agent_mode: Some(mode.into()),
        system_prompt: root
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_string),
    };
    let profile = ResponseBodyProfile {
        default_v2_mode: mode == "default-v2",
        session_title: metadata["kiro:agent_mode"] == "session-title",
        is_cli39: false,
    };
    (request, profile)
}

/// document 的键序不是 Smithy 成员序；工作区 Value 既定排序只在 parameters 子树归一。
fn canonical_parameters(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(position) = rest.find("\"parameters\":") {
        let value_start = position + "\"parameters\":".len();
        out.push_str(&rest[..value_start]);
        let bytes = rest.as_bytes();
        let mut depth = 0_usize;
        let mut in_string = false;
        let mut escaped = false;
        let mut end = None;
        for (index, byte) in bytes[value_start..].iter().copied().enumerate() {
            let absolute = value_start + index;
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(absolute + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end = end.expect("parameters document 必须完整");
        let value: Value = serde_json::from_str(&rest[value_start..end]).unwrap();
        out.push_str(&serde_json::to_string(&value).unwrap());
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn assert_golden(raw: &str) {
    let (request, profile) = fixture_request(raw);
    let actual = crate::responses::request_body_with_profile(&request, profile).unwrap();
    let expected = canonical_parameters(raw.trim_end());
    assert_eq!(actual, expected);
}

#[test]
fn 静态_reasoning信封外层rename与成员序() {
    let signed =
        AssistantMessage::new("").with_reasoning_content(ReasoningContent::ReasoningText {
            reasoning_text: ReasoningText {
                text: "思考".into(),
                signature: "sig".into(),
            },
        });
    let redacted = AssistantMessage::new("").with_reasoning_content(ReasoningContent::Redacted {
        redacted_content: "QUJD".into(),
    });
    let state = ConversationState::new("03c28f0c-f525-ee50-1234-56789abcdef0")
        .with_current_message(CurrentMessage::new(UserInputMessage::new(
            "current",
            "claude-sonnet-5.5",
        )))
        .with_history(vec![
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: signed,
            }),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: redacted,
            }),
        ]);
    let request = KiroRequest {
        conversation_state: state,
        profile_arn: None,
        additional_model_request_fields: None,
        agent_mode: Some("vibe".into()),
        system_prompt: None,
    };
    let body = crate::responses::request_body(&request).unwrap();
    let value: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        value["input"][0]["encrypted_content"],
        r#"{"reasoningText":{"text":"思考","signature":"sig"}}"#
    );
    assert_eq!(
        value["input"][1]["encrypted_content"],
        r#"{"redactedContent":"QUJD"}"#
    );
}

#[test]
fn 真机_1_6_42_claude_single_tool全body结构golden_document按caio键序() {
    assert_golden(include_str!(
        "fixtures/responses_body_claude_single_tool.json"
    ));
}

#[test]
fn 真机_1_6_42_claude_multiturn全body结构golden_document按caio键序() {
    assert_golden(include_str!(
        "fixtures/responses_body_claude_multiturn.json"
    ));
}

#[test]
fn 真机_1_6_42_auto_single全body结构golden_document按caio键序() {
    assert_golden(include_str!("fixtures/responses_body_auto_single.json"));
}

#[test]
fn 真机_1_6_42_auto_multiturn全body结构golden_document按caio键序() {
    assert_golden(include_str!("fixtures/responses_body_auto_multiturn.json"));
}
