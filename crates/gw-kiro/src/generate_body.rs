//! 1.6.42 KiroRuntime Generate 的 Smithy 序列化视图。
//!
//! 只借用原 `KiroRequest`，不改历史 runtime/q-rest/q 的 serde 字节，也不做 Value 往返。

use serde::Serialize;
use serde_json::Value;

use crate::kiro_types::conversation::{
    AssistantMessage, ConversationState, CurrentMessage, KiroDocument, KiroImage, Message,
    ReasoningContent, UserInputMessage, UserInputMessageContext, UserMessage,
};
use crate::kiro_types::request::KiroRequest;
use crate::kiro_types::tool::{Tool, ToolResult, ToolUseEntry};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateRequest<'a> {
    conversation_state: GenerateConversationState<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile_arn: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_mode: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    additional_model_request_fields: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_prompt: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateConversationState<'a> {
    current_message: GenerateCurrentMessage<'a>,
    chat_trigger_type: &'a str,
    conversation_id: String,
    history: Vec<GenerateMessage<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_continuation_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_task_type: Option<&'a str>,
    root_conversation_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateCurrentMessage<'a> {
    user_input_message: GenerateUser<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateUser<'a> {
    content: &'a str,
    #[serde(skip_serializing_if = "context_is_omit")]
    user_input_message_context: GenerateContextField<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<&'a str>,
    #[serde(skip_serializing_if = "slice_is_empty")]
    images: &'a [KiroImage],
    #[serde(skip_serializing_if = "slice_is_empty")]
    documents: &'a [KiroDocument],
    model_id: &'a str,
}

/// `userInputMessageContext` 的结构层三态:省略 / 原样 / **强制空对象**。
///
/// CLI39 标题需要「current 一定带 `userInputMessageContext:{}`」,但**不能**靠序列化后
/// 字符串替换:current 带工具时原文里根本没有可匹配的 needle,历史里与 current 同内容的
/// 消息还会让替换命中错的那一条。这里在结构层直接决定,不看 current 实际带了什么。
enum GenerateContextField<'a> {
    Omit,
    Value(GenerateContext<'a>),
    ForceEmpty,
}

fn context_is_omit(field: &GenerateContextField<'_>) -> bool {
    matches!(field, GenerateContextField::Omit)
}

impl Serialize for GenerateContextField<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            // 正常不会走到(被 skip_serializing_if 跳过);兜底成空对象而不是 panic。
            GenerateContextField::Omit | GenerateContextField::ForceEmpty => {
                let map = serializer.serialize_map(Some(0))?;
                map.end()
            }
            GenerateContextField::Value(context) => context.serialize(serializer),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateContext<'a> {
    #[serde(skip_serializing_if = "slice_is_empty")]
    tool_results: &'a [ToolResult],
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<GenerateTool<'a>>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateTool<'a> {
    tool_specification: GenerateToolSpecification<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateToolSpecification<'a> {
    input_schema: &'a crate::kiro_types::tool::InputSchema,
    name: &'a str,
    description: &'a str,
}

#[derive(Serialize)]
#[serde(untagged, rename_all = "camelCase", rename_all_fields = "camelCase")]
enum GenerateMessage<'a> {
    User {
        user_input_message: GenerateUser<'a>,
    },
    Assistant {
        assistant_response_message: GenerateAssistant<'a>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerateAssistant<'a> {
    content: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_uses: Option<&'a [ToolUseEntry]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<&'a ReasoningContent>,
}

fn slice_is_empty<T>(values: &&[T]) -> bool {
    values.is_empty()
}

impl<'a> GenerateUser<'a> {
    /// `force_empty_context` 只给 CLI39 标题用:结构层强制输出空 context,
    /// current 原本带工具/工具结果也一律丢弃。
    fn from_current_with(message: &'a UserInputMessage, force_empty_context: bool) -> Self {
        Self {
            content: &message.content,
            user_input_message_context: if force_empty_context {
                GenerateContextField::ForceEmpty
            } else {
                context(&message.user_input_message_context)
            },
            origin: message.origin.as_deref(),
            images: &message.images,
            documents: &message.documents,
            model_id: &message.model_id,
        }
    }

    fn from_history(message: &'a UserMessage) -> Self {
        Self {
            content: &message.content,
            user_input_message_context: context(&message.user_input_message_context),
            origin: message.origin.as_deref(),
            images: &message.images,
            documents: &message.documents,
            model_id: &message.model_id,
        }
    }
}

fn context(context: &UserInputMessageContext) -> GenerateContextField<'_> {
    let tools = (context.tools_present || !context.tools.is_empty())
        .then(|| context.tools.iter().map(GenerateTool::from).collect());
    if context.tool_results.is_empty() && tools.is_none() {
        return GenerateContextField::Omit;
    }
    GenerateContextField::Value(GenerateContext {
        tool_results: &context.tool_results,
        tools,
    })
}

impl<'a> From<&'a Tool> for GenerateTool<'a> {
    fn from(tool: &'a Tool) -> Self {
        let specification = &tool.tool_specification;
        Self {
            tool_specification: GenerateToolSpecification {
                input_schema: &specification.input_schema,
                name: &specification.name,
                description: &specification.description,
            },
        }
    }
}

impl<'a> GenerateCurrentMessage<'a> {
    fn from_current_with(message: &'a CurrentMessage, force_empty_context: bool) -> Self {
        Self {
            user_input_message: GenerateUser::from_current_with(
                &message.user_input_message,
                force_empty_context,
            ),
        }
    }
}

impl<'a> From<&'a CurrentMessage> for GenerateCurrentMessage<'a> {
    fn from(message: &'a CurrentMessage) -> Self {
        Self::from_current_with(message, false)
    }
}

impl<'a> From<&'a AssistantMessage> for GenerateAssistant<'a> {
    fn from(message: &'a AssistantMessage) -> Self {
        Self {
            content: &message.content,
            tool_uses: message.tool_uses.as_deref(),
            reasoning_content: message.reasoning_content.as_ref(),
        }
    }
}

impl<'a> GenerateConversationState<'a> {
    fn from_state_with(state: &'a ConversationState, force_empty_current_context: bool) -> Self {
        let conversation_id = crate::responses::session_id(&state.conversation_id);
        let root_conversation_id = state
            .root_conversation_id
            .as_deref()
            .map(crate::responses::session_id)
            .unwrap_or_else(|| conversation_id.clone());
        Self {
            current_message: GenerateCurrentMessage::from_current_with(
                &state.current_message,
                force_empty_current_context,
            ),
            chat_trigger_type: state.chat_trigger_type.as_deref().unwrap_or("MANUAL"),
            conversation_id,
            history: state
                .history
                .iter()
                .map(|message| match message {
                    Message::User(user) => GenerateMessage::User {
                        user_input_message: GenerateUser::from_history(&user.user_input_message),
                    },
                    Message::Assistant(assistant) => GenerateMessage::Assistant {
                        assistant_response_message: GenerateAssistant::from(
                            &assistant.assistant_response_message,
                        ),
                    },
                })
                .collect(),
            agent_continuation_id: state.agent_continuation_id.as_deref(),
            agent_task_type: state.agent_task_type.as_deref(),
            root_conversation_id,
        }
    }
}

fn request_body_with_title(
    request: &KiroRequest,
    force_empty_current_context: bool,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&GenerateRequest {
        conversation_state: GenerateConversationState::from_state_with(
            &request.conversation_state,
            force_empty_current_context,
        ),
        profile_arn: request.profile_arn.as_deref(),
        agent_mode: request.agent_mode.as_deref(),
        additional_model_request_fields: request.additional_model_request_fields.as_ref(),
        system_prompt: request.system_prompt.as_deref(),
    })
}

/// 只供 `Wire::KiroRuntime` 调用；旧端点不得借此序列化。
pub(crate) fn request_body(request: &KiroRequest) -> Result<String, serde_json::Error> {
    request_body_with_title(request, false)
}

/// CLI39 标题在 **current** user 上结构层强制空上下文对象 `{}`;
/// 其他正文继续走同一 Smithy 成员序,历史消息一律不动。
pub(crate) fn request_body_cli39(
    request: &KiroRequest,
    session_title: bool,
) -> Result<String, serde_json::Error> {
    request_body_with_title(request, session_title)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kiro_types::conversation::{
        CachePoint, ClientCacheConfig, HistoryAssistantMessage, HistoryUserMessage, ReasoningText,
    };
    use crate::kiro_types::tool::{InputSchema, ToolSpecification};

    fn request() -> KiroRequest {
        let tool = Tool {
            tool_specification: ToolSpecification {
                name: "read_file".into(),
                description: "读取文件".into(),
                input_schema: InputSchema::from_json(serde_json::json!({})),
            },
        };
        let mut current = UserInputMessage::new("new", "claude-sonnet-5.5")
            .with_context(UserInputMessageContext::new().with_tools(vec![tool]));
        current.cache_point = Some(CachePoint::ephemeral());
        current.client_cache_config = Some(ClientCacheConfig::default());
        let mut history_user = UserMessage::new("old", "claude-sonnet-5.5");
        history_user.cache_point = Some(CachePoint::ephemeral());
        history_user.client_cache_config = Some(ClientCacheConfig::default());
        let assistant = AssistantMessage::new("answer")
            .with_tool_uses(vec![ToolUseEntry::new("call-1", "read_file")])
            .with_reasoning_content(ReasoningContent::ReasoningText {
                reasoning_text: ReasoningText {
                    text: "think".into(),
                    signature: "sig".into(),
                },
            });
        let state = ConversationState::new("03c28f0c-f525-ee50-1234-56789abcdef0")
            .with_chat_trigger_type("MANUAL")
            .with_current_message(CurrentMessage::new(current))
            .with_history(vec![
                Message::User(HistoryUserMessage {
                    user_input_message: history_user,
                }),
                Message::Assistant(HistoryAssistantMessage {
                    assistant_response_message: assistant,
                }),
            ])
            .with_agent_continuation_id("continuation-1")
            .with_agent_task_type("vibe");
        KiroRequest {
            conversation_state: state,
            profile_arn: Some("arn:placeholder".into()),
            additional_model_request_fields: Some(
                serde_json::json!({"output_config":{"effort":"high"}}),
            ),
            agent_mode: Some("vibe".into()),
            system_prompt: None,
        }
    }

    #[test]
    fn 静态_generate完整成员序且cache字段不上线() {
        let body = request_body(&request()).unwrap();
        let expected = concat!(
            r#"{"conversationState":{"currentMessage":{"userInputMessage":{"content":"new","userInputMessageContext":{"tools":[{"toolSpecification":{"inputSchema":{"json":{}},"name":"read_file","description":"读取文件"}}]},"origin":"AI_EDITOR","modelId":"claude-sonnet-5.5"}},"chatTriggerType":"MANUAL","conversationId":"03c28f0c-f525-4e50-9234-56789abcdef0","history":[{"userInputMessage":{"content":"old","origin":"AI_EDITOR","modelId":"claude-sonnet-5.5"}},{"assistantResponseMessage":{"content":"answer","toolUses":[{"toolUseId":"call-1","name":"read_file","input":{}}],"reasoningContent":{"reasoningText":{"text":"think","signature":"sig"}}}}],"agentContinuationId":"continuation-1","agentTaskType":"vibe","rootConversationId":"03c28f0c-f525-4e50-9234-56789abcdef0"},"profileArn":"arn:placeholder","agentMode":"vibe","additionalModelRequestFields":{"output_config":{"effort":"high"}}}"#,
        );
        assert_eq!(body, expected);
        assert!(!body.contains("cachePoint"));
        assert!(!body.contains("clientCacheConfig"));
    }

    #[test]
    fn 静态_generate空history与root自填() {
        let mut request = request();
        request.conversation_state.history.clear();
        request.conversation_state.root_conversation_id = None;
        let body = request_body(&request).unwrap();
        assert!(body.contains(r#""history":[],"agentContinuationId""#));
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            value["conversationState"]["rootConversationId"],
            value["conversationState"]["conversationId"]
        );
    }

    #[test]
    fn 静态_generate_system_prompt在顶层末位() {
        let mut request = request();
        request.system_prompt = Some("系统提示".into());
        let body = request_body(&request).unwrap();
        assert!(body.ends_with(r#","systemPrompt":"系统提示"}"#));
    }

    #[test]
    fn 静态_generate区分tools缺失显式空数组及results_only() {
        let mut request = request();
        request
            .conversation_state
            .current_message
            .user_input_message
            .user_input_message_context = UserInputMessageContext::new();
        let missing = request_body(&request).unwrap();
        assert!(!missing.contains("userInputMessageContext"));

        request
            .conversation_state
            .current_message
            .user_input_message
            .user_input_message_context = UserInputMessageContext::new().with_tools(Vec::new());
        let explicit = request_body(&request).unwrap();
        assert!(explicit.contains(r#""userInputMessageContext":{"tools":[]}"#));
        let responses = crate::responses::request_body(&request).unwrap();
        let responses: Value = serde_json::from_str(&responses).unwrap();
        assert!(
            responses.get("tools").is_none(),
            "Responses 空 tools 仍省略"
        );

        request
            .conversation_state
            .current_message
            .user_input_message
            .user_input_message_context = UserInputMessageContext::new()
            .with_tool_results(vec![ToolResult::success("call-1", "ok")]);
        let results_only = request_body(&request).unwrap();
        assert!(results_only.contains("toolResults"));
        assert!(!results_only.contains(r#""tools":[]"#));
    }

    fn assert_no_underscore_keys(value: &Value, path: &str) {
        match value {
            Value::Object(object) => {
                for (key, child) in object {
                    assert!(!key.contains('_'), "下划线键: {path}.{key}");
                    assert_no_underscore_keys(child, &format!("{path}.{key}"));
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    assert_no_underscore_keys(child, &format!("{path}[{index}]"));
                }
            }
            _ => {}
        }
    }

    #[test]
    fn 静态_history全部条目类型递归无下划线键() {
        let model = "claude-sonnet-5.5";
        let tool_result_user = UserMessage::new("", model).with_context(
            UserInputMessageContext::new()
                .with_tool_results(vec![ToolResult::success("call-1", "结果")]),
        );
        let assistant = AssistantMessage::new("answer")
            .with_tool_uses(vec![ToolUseEntry::new("call-1", "read_file")])
            .with_reasoning_content(ReasoningContent::ReasoningText {
                reasoning_text: ReasoningText {
                    text: "think".into(),
                    signature: "sig".into(),
                },
            });
        let media_user = UserMessage::new("media", model)
            .with_images(vec![KiroImage::from_base64("PNG", "aW1n")])
            .with_documents(vec![KiroDocument::from_base64("doc", "md", "ZG9j")]);
        let state = ConversationState::new("03c28f0c-f525-ee50-1234-56789abcdef0")
            .with_chat_trigger_type("MANUAL")
            .with_current_message(CurrentMessage::new(UserInputMessage::new("current", model)))
            .with_history(vec![
                Message::User(HistoryUserMessage::new("plain", model)),
                Message::User(HistoryUserMessage {
                    user_input_message: tool_result_user,
                }),
                Message::Assistant(HistoryAssistantMessage {
                    assistant_response_message: assistant,
                }),
                Message::User(HistoryUserMessage {
                    user_input_message: media_user,
                }),
            ]);
        let request = KiroRequest {
            conversation_state: state,
            profile_arn: None,
            additional_model_request_fields: None,
            agent_mode: Some("vibe".into()),
            system_prompt: None,
        };
        let body = request_body(&request).unwrap();
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_no_underscore_keys(&value, "$");
        let history = value["conversationState"]["history"].as_array().unwrap();
        assert!(history[0].get("userInputMessage").is_some());
        assert!(history[1].get("userInputMessage").is_some());
        assert!(history[2].get("assistantResponseMessage").is_some());
        assert!(history[3].get("userInputMessage").is_some());
    }

    /// 反例 A:标题请求的 current **带了工具** —— 结构层仍必须输出空 context。
    #[test]
    fn cli39标题带工具也结构层强制空context() {
        let request = request();
        assert!(
            !request
                .conversation_state
                .current_message
                .user_input_message
                .user_input_message_context
                .tools
                .is_empty(),
            "夹具的 current 必须带工具"
        );
        let body = request_body_cli39(&request, true).unwrap();
        assert!(
            body.contains(r#""content":"new","userInputMessageContext":{},"origin""#),
            "{body}"
        );
        assert!(!body.contains("toolSpecification"), "标题不得带工具: {body}");
        // 非标题不受影响:同一份请求照常带工具。
        let normal = request_body_cli39(&request, false).unwrap();
        assert!(normal.contains("toolSpecification"));
    }

    /// 反例 B:历史里有与 current 内容完全相同、且无 context 的 user 消息 ——
    /// 空 context 只能落在 **current**,历史那条不得被插入。
    #[test]
    fn cli39标题空context只落在current不动历史() {
        let mut request = request();
        let model = "claude-sonnet-5.5";
        request
            .conversation_state
            .current_message
            .user_input_message
            .content = "same".into();
        request.conversation_state.history.insert(
            0,
            Message::User(HistoryUserMessage::new("same", model)),
        );
        let body = request_body_cli39(&request, true).unwrap();
        let value: Value = serde_json::from_str(&body).unwrap();
        let current = &value["conversationState"]["currentMessage"]["userInputMessage"];
        assert_eq!(current["userInputMessageContext"], serde_json::json!({}));
        let history = value["conversationState"]["history"].as_array().unwrap();
        let same = &history[0]["userInputMessage"];
        assert_eq!(same["content"], "same");
        assert!(
            same.get("userInputMessageContext").is_none(),
            "历史消息不得被插入空 context: {body}"
        );
    }
}
