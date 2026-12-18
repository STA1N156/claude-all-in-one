//! Kiro `conversationState` → `/v1/responses`(CreateResponse)请求体。
//!
//! 在 `auto` 选中 Responses 或显式 `responses` 时使用（见 [`crate::endpoint`]）。
//!
//! 形状以早期 IdC 真机（report12b §8.4–§8.5）、report13 §7 与 R23 1.7.43 实抓为准；
//! 早期转换结构交叉参考 `_notes/kiro-1.4.121/review-k31/FINDINGS.md`：
//!
//! | 本文件 | 客户端 | 内容 |
//! |---|---|---|
//! | [`CreateResponseRequest::from`] | `PUs`@5709506 | 顶层键序 `model,input,(instructions),tools,stream,origin,profileArn,metadata,reasoning` |
//! | [`message_items`] | `PEr` / `xUs` | 历史 + 当前轮逐条铺平 |
//! | [`reasoning_item`] | `kUs` / `REr`@5706213 | `encrypted_content` 是 JSON 字符串信封 |
//! | `tools` | `RUs` | `{type:"function",name,description,parameters}`,无名工具跳过 |
//! | [`response_reasoning`] | `OUs` + `Smr/bmr/Emr` | `reasoning:{type,effort,summary}`,缺省字段省略 |
//!
//! `instructions` 只在服务端实验 `system_field_injection` 打开且首条 system 可抽取时写；
//! 默认(抓包所见)仍是 system 作为 user + "I will follow these instructions." 铺在 input 里。
//! 工具结果不带错误标记:客户端 `PEr` 根本不读 `status`(Responses 里没有对应字段)。

use serde::Serialize;

use crate::kiro_types::conversation::{
    AssistantMessage, KiroDocument, KiroImage, Message, ReasoningContent, UserInputMessage,
    UserMessage,
};
use crate::kiro_types::request::{
    KiroRequest, DEFAULT_AGENT_MODE, DEFAULT_V2_AGENT_MODE, SUB_AGENT_AGENT_MODE,
};
use crate::kiro_types::tool::{ToolResult, ToolUseEntry};

/// 旧入口的 IDE origin；CLI39 由独立入口显式传 `KIRO_CLI`。
pub(crate) const IDE_ORIGIN: &str = "AI_EDITOR";
/// spec 任务的 `kiro:agent_task_type` 取值(官方 KAS `AgentTaskType.SPEC_TASK`)。
const SPEC_TASK_TYPE: &str = "spectask";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateResponseRequest {
    model: String,
    input: Vec<ResponseInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ResponseTool>,
    stream: bool,
    origin: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile_arn: Option<String>,
    metadata: ResponseMetadata,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ResponseReasoning>,
}

#[derive(Debug, Serialize)]
struct ResponseMetadata {
    #[serde(rename = "kiro:agent_mode")]
    agent_mode: String,
    #[serde(rename = "kiro:mode_identifier")]
    mode_identifier: String,
    #[serde(
        rename = "kiro:agent_task_type",
        skip_serializing_if = "Option::is_none"
    )]
    agent_task_type: Option<String>,
    #[serde(rename = "kiro:conversation_id")]
    conversation_id: String,
    #[serde(rename = "kiro:root_conversation_id")]
    root_conversation_id: String,
    #[serde(
        rename = "kiro:agent_continuation_id",
        skip_serializing_if = "Option::is_none"
    )]
    agent_continuation_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct ResponseReasoning {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    thinking_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
}

#[derive(Debug, Serialize)]
struct ResponseTool {
    #[serde(rename = "type")]
    tool_type: &'static str,
    name: String,
    description: String,
    parameters: ResponseParameters,
}

/// Responses 工具参数包装：存在抓包保序原文时按原文写出，否则回退 `Value`。
#[derive(Debug)]
struct ResponseParameters {
    json: serde_json::Value,
    raw_json: Option<String>,
}

impl Serialize for ResponseParameters {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(raw) = &self.raw_json {
            if let Ok(raw_value) = serde_json::value::RawValue::from_string(raw.clone()) {
                return raw_value.serialize(serializer);
            }
        }
        self.json.serialize(serializer)
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ResponseInput {
    Message {
        role: &'static str,
        content: MessageContent,
    },
    Reasoning {
        #[serde(rename = "type")]
        item_type: &'static str,
        summary: [(); 0],
        encrypted_content: String,
    },
    FunctionCallOutput {
        #[serde(rename = "type")]
        item_type: &'static str,
        call_id: String,
        output: String,
    },
    FunctionCall {
        #[serde(rename = "type")]
        item_type: &'static str,
        call_id: String,
        name: String,
        arguments: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum ContentPart {
    #[serde(rename = "input_text")]
    Text { text: String },
    #[serde(rename = "input_image")]
    Image { image_url: String },
    #[serde(rename = "input_file")]
    File { filename: String, file_data: String },
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ResponseBodyProfile {
    pub default_v2_mode: bool,
    pub session_title: bool,
    /// 显式的 ksk_ 判据(由 `machine_id::is_api_key_credential` 得出)。
    /// **不得**用 `origin == KIRO_CLI` 反推:非 ksk_ 的 `kiro_system_mode=kiro_cli`
    /// 账号同样发 `KIRO_CLI` origin,靠 origin 推断会让它们的标题请求字节变化。
    pub is_cli39: bool,
}

/// 序列化成 `/v1/responses` 请求体；默认是 feature 未开启时的 vibe 主对话。
pub fn request_body(request: &KiroRequest) -> Result<String, serde_json::Error> {
    request_body_with_profile(request, ResponseBodyProfile::default())
}

/// 两个 mode 字段与 feature 快照同源；标题只覆盖 agent_mode，不改 mode_identifier。
pub(crate) fn request_body_with_profile(
    request: &KiroRequest,
    profile: ResponseBodyProfile,
) -> Result<String, serde_json::Error> {
    request_body_with_profile_and_origin(request, profile, IDE_ORIGIN)
}

/// 新模式按目标档案切换 `origin`；旧入口始终传 IDE 原值。
pub(crate) fn request_body_with_profile_and_origin(
    request: &KiroRequest,
    profile: ResponseBodyProfile,
    origin: &'static str,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&CreateResponseRequest::from_profile_and_origin(
        request, profile, origin,
    ))
}

/// 每个用户轮次一个新的 `agent_continuation_id`(客户端 `_I()` = randomUUID,处理每条新用户消息时
/// 重置);同一次请求内的重试复用(调用方在第一次序列化前调用一次即可,已有则不动)。
///
/// 注意:converter 在 `agent_continuation` 开关打开时会填一个**稳定**派生值,那是给旧协议的
/// A/B;走 /v1/responses 时以客户端行为为准,所以这里不看已有值是谁写的 —— 只有调用方
/// 在同一请求内重复调用时才保留。
pub fn fresh_continuation_id(request: &mut KiroRequest) {
    request.conversation_state.agent_continuation_id = Some(uuid::Uuid::new_v4().to_string());
}

/// 1.6.42 的 conversation/root ID：无前缀、合法 v4 UUID 外观。
///
/// caio 不能改成每轮 `randomUUID()`，否则按客户端会话派生的缓存粘性会消失。正常输入已经是
/// 原 sha256 的前 16 字节，这里仅按 RFC 4122 设置版本位 4 和变体位，其余熵不变；历史遗留
/// `sess_` 只剥前缀。异常的非 UUID 输入用原串 sha256 派生，保证纯序列化重复调用仍稳定。
pub(crate) fn session_id(raw: &str) -> String {
    use sha2::{Digest, Sha256};

    let bare = raw.strip_prefix("sess_").unwrap_or(raw);
    let bytes = match uuid::Uuid::parse_str(bare) {
        Ok(parsed) => *parsed.as_bytes(),
        Err(_) => {
            let digest = Sha256::digest(bare.as_bytes());
            let mut bytes = [0_u8; 16];
            bytes.copy_from_slice(&digest[..16]);
            bytes
        }
    };
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .hyphenated()
        .to_string()
}

impl From<&KiroRequest> for CreateResponseRequest {
    fn from(request: &KiroRequest) -> Self {
        Self::from_profile(request, ResponseBodyProfile::default())
    }
}

impl CreateResponseRequest {
    fn from_profile(request: &KiroRequest, profile: ResponseBodyProfile) -> Self {
        Self::from_profile_and_origin(request, profile, IDE_ORIGIN)
    }

    fn from_profile_and_origin(
        request: &KiroRequest,
        profile: ResponseBodyProfile,
        origin: &'static str,
    ) -> Self {
        let state = &request.conversation_state;
        let current = &state.current_message.user_input_message;
        // 只按 agent_mode 与**显式 ksk_ 标志**判定;origin 只是报文内容,不是判据。
        let adapted = matches!(
            request.agent_mode.as_deref(),
            Some(DEFAULT_V2_AGENT_MODE | SUB_AGENT_AGENT_MODE)
        ) || profile.is_cli39;
        let mut input = Vec::new();
        for message in &state.history {
            match message {
                Message::User(user) => input.extend(user_items(&user.user_input_message)),
                Message::Assistant(assistant) => {
                    input.extend(assistant_items(&assistant.assistant_response_message, adapted))
                }
            }
        }
        input.extend(current_items(current));
        // 真机 default-v2 由 vibe_to_default_v2_routing_enabled 决定；未开启时保留 vibe。
        let mode_identifier = if profile.default_v2_mode {
            "default-v2".to_string()
        } else {
            request
                .agent_mode
                .clone()
                .unwrap_or_else(|| DEFAULT_AGENT_MODE.to_string())
        };
        let agent_mode = if profile.session_title {
            "session-title".to_string()
        } else if request.agent_mode.as_deref()
            == Some(crate::kiro_types::request::SUB_AGENT_AGENT_MODE)
        {
            crate::kiro_types::request::SUB_AGENT_AGENT_MODE.to_string()
        } else {
            mode_identifier.clone()
        };
        // 主执行是 self-rooted:root 缺省时等于 conversationId(客户端序列化兜底逻辑);
        // 子代理的 root 指向主对话(见 converter::wire_conversation_ids)。两者同一套成型。
        let conversation_id = session_id(&state.conversation_id);
        let root_conversation_id = state
            .root_conversation_id
            .as_deref()
            .map(session_id)
            .unwrap_or_else(|| conversation_id.clone());
        Self {
            model: current.model_id.clone(),
            input,
            instructions: request.system_prompt.clone(),
            tools: current
                .user_input_message_context
                .tools
                .iter()
                .filter(|tool| !tool.tool_specification.name.is_empty())
                .map(|tool| ResponseTool {
                    tool_type: "function",
                    name: tool.tool_specification.name.clone(),
                    description: tool.tool_specification.description.clone(),
                    parameters: ResponseParameters {
                        json: tool.tool_specification.input_schema.json.clone(),
                        raw_json: tool.tool_specification.input_schema.raw_json.clone(),
                    },
                })
                .collect(),
            stream: true,
            origin,
            profile_arn: request.profile_arn.clone(),
            metadata: ResponseMetadata {
                mode_identifier,
                agent_mode,
                // 只转发 spec 任务;官方枚举值是 `spectask`(KAS `AgentTaskType.SPEC_TASK`),
                // 不是 `spec`。vibe 主对话官方不写这个字段。
                agent_task_type: state
                    .agent_task_type
                    .as_deref()
                    .filter(|kind| matches!(*kind, "spec" | "spectask"))
                    .map(|_| SPEC_TASK_TYPE.to_string()),
                root_conversation_id,
                conversation_id,
                agent_continuation_id: state.agent_continuation_id.clone(),
            },
            reasoning: response_reasoning(request.additional_model_request_fields.as_ref()),
        }
    }
}

/// `OUs`:从 additionalModelRequestFields 取 `thinking.type` / `output_config.effort`(或
/// `reasoning.effort`)/ `thinking.display`,三者全无则整个字段省略(不是 null)。
fn response_reasoning(fields: Option<&serde_json::Value>) -> Option<ResponseReasoning> {
    let fields = fields?;
    let non_empty = |v: Option<&serde_json::Value>| {
        v.and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let thinking = fields.get("thinking").filter(|v| v.is_object());
    let thinking_type = non_empty(thinking.and_then(|t| t.get("type")));
    let summary = non_empty(thinking.and_then(|t| t.get("display")));
    let effort = ["output_config", "reasoning"]
        .into_iter()
        .find_map(|key| non_empty(fields.get(key).and_then(|v| v.get("effort"))));
    if thinking_type.is_none() && effort.is_none() && summary.is_none() {
        return None;
    }
    Some(ResponseReasoning {
        thinking_type,
        effort,
        summary,
    })
}

fn current_items(message: &UserInputMessage) -> Vec<ResponseInput> {
    message_items(
        &message.content,
        &message.images,
        &message.documents,
        &message.user_input_message_context.tool_results,
    )
}

fn user_items(message: &UserMessage) -> Vec<ResponseInput> {
    message_items(
        &message.content,
        &message.images,
        &message.documents,
        &message.user_input_message_context.tool_results,
    )
}

/// `PEr` 的 user 分支:先每个工具结果一条 `function_call_output`(text 块用单个换行拼接),
/// 再是 user 消息 —— 有附件时 content 是数组(可选 input_text 在前、图片、文档),
/// 只有文本时 content 是字符串,空文本且无附件则不出这一条。
fn message_items(
    content: &str,
    images: &[KiroImage],
    documents: &[KiroDocument],
    tool_results: &[ToolResult],
) -> Vec<ResponseInput> {
    let mut out = Vec::new();
    for result in tool_results {
        let output = result
            .content
            .iter()
            .map(|part| {
                part.get("text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
            })
            .collect::<Vec<_>>()
            .join("\n");
        out.push(ResponseInput::FunctionCallOutput {
            item_type: "function_call_output",
            call_id: result.tool_use_id.clone(),
            output,
        });
    }
    let mut attachments = Vec::new();
    for image in images.iter().filter(|image| !image.source.bytes.is_empty()) {
        attachments.push(ContentPart::Image {
            image_url: format!(
                "data:image/{};base64,{}",
                image.format.to_ascii_lowercase(),
                image.source.bytes
            ),
        });
    }
    for document in documents.iter().filter(|doc| !doc.source.bytes.is_empty()) {
        let format = document.format.to_ascii_lowercase();
        attachments.push(ContentPart::File {
            filename: format!("{}.{}", document.name, format),
            file_data: format!(
                "data:{};base64,{}",
                document_mime(&format),
                document.source.bytes
            ),
        });
    }
    if attachments.is_empty() {
        if !content.is_empty() {
            out.push(ResponseInput::Message {
                role: "user",
                content: MessageContent::Text(content.to_string()),
            });
        }
    } else {
        let mut parts = Vec::with_capacity(attachments.len() + 1);
        if !content.is_empty() {
            parts.push(ContentPart::Text {
                text: content.to_string(),
            });
        }
        parts.extend(attachments);
        out.push(ResponseInput::Message {
            role: "user",
            content: MessageContent::Parts(parts),
        });
    }
    out
}

/// 客户端 MIME 表(`z1p`);表外扩展名用 `application/octet-stream`,不丢弃。
fn document_mime(format: &str) -> &'static str {
    match format {
        "pdf" => "application/pdf",
        "csv" => "text/csv",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "html" => "text/html",
        "txt" => "text/plain",
        "md" => "text/markdown",
        _ => "application/octet-stream",
    }
}

/// `PEr` 的 assistant 分支:reasoning → 正文(非空才出)→ 每个 toolUse 一条 function_call。
fn assistant_items(message: &AssistantMessage, adapted: bool) -> Vec<ResponseInput> {
    let mut out = Vec::new();
    if let Some(item) = message.reasoning_content.as_ref().and_then(reasoning_item) {
        out.push(item);
    }
    if !message.content.is_empty() {
        out.push(ResponseInput::Message {
            role: "assistant",
            content: MessageContent::Text(message.content.clone()),
        });
    }
    for tool in message.tool_uses.as_deref().unwrap_or(&[]) {
        out.push(function_call(tool, adapted));
    }
    out
}

/// `kUs` + `REr`:`encrypted_content` 是 JSON **字符串**:
/// - 签名思考 → `{"reasoningText":{"text":…,"signature":…}}`;客户端只回放 text 与 signature
///   都非空的思考(`K$s`),缺一个就整条不发;
/// - redacted → `{"redactedContent":"<base64>"}`(caio 存的就是 base64 原文)。
/// 这段历史思考在 `/v1/responses` 上会不会真的发出去(与 [`reasoning_item`] 同一判定)。
pub(crate) fn replays_reasoning(reasoning: &ReasoningContent) -> bool {
    reasoning_item(reasoning).is_some()
}

#[derive(Serialize)]
struct SignedReasoningEnvelope<'a> {
    #[serde(rename = "reasoningText")]
    reasoning_text: SignedReasoningText<'a>,
}

#[derive(Serialize)]
struct SignedReasoningText<'a> {
    text: &'a str,
    signature: &'a str,
}

#[derive(Serialize)]
struct RedactedReasoningEnvelope<'a> {
    #[serde(rename = "redactedContent")]
    redacted_content: &'a str,
}

fn encrypted_envelope(value: &impl Serialize) -> Option<String> {
    match serde_json::to_string(value) {
        Ok(json) => Some(json),
        Err(error) => {
            tracing::warn!(%error, "reasoning 信封序列化失败，省略该历史项");
            None
        }
    }
}

fn reasoning_item(reasoning: &ReasoningContent) -> Option<ResponseInput> {
    let encrypted_content = match reasoning {
        ReasoningContent::ReasoningText { reasoning_text } => {
            if reasoning_text.text.is_empty() || reasoning_text.signature.is_empty() {
                return None;
            }
            encrypted_envelope(&SignedReasoningEnvelope {
                reasoning_text: SignedReasoningText {
                    text: &reasoning_text.text,
                    signature: &reasoning_text.signature,
                },
            })?
        }
        ReasoningContent::Redacted { redacted_content } => {
            if redacted_content.is_empty() {
                return None;
            }
            encrypted_envelope(&RedactedReasoningEnvelope { redacted_content })?
        }
    };
    Some(ResponseInput::Reasoning {
        item_type: "reasoning",
        summary: [],
        encrypted_content,
    })
}

/// `arguments`:字符串原样；新档案的原生工具按 R23 字段顺序序列化。
fn function_call(tool: &ToolUseEntry, adapted: bool) -> ResponseInput {
    let arguments = match &tool.input {
        serde_json::Value::String(raw) => raw.clone(),
        serde_json::Value::Null => "{}".to_string(),
        serde_json::Value::Object(object) if adapted => ordered_native_arguments(&tool.name, object),
        other => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string()),
    };
    ResponseInput::FunctionCall {
        item_type: "function_call",
        call_id: tool.tool_use_id.clone(),
        name: tool.name.clone(),
        arguments,
    }
}

fn ordered_native_arguments(
    name: &str,
    object: &serde_json::Map<String, serde_json::Value>,
) -> String {
    let order: &[&str] = match name {
        "execute_bash" => &["command", "description", "cwd", "timeout"],
        "read_file" => &["path", "offset", "limit"],
        "fs_write" => &["path", "text"],
        "str_replace" => &["path", "oldStr", "newStr", "replace_all"],
        "web_fetch" => &["url", "mode", "searchPhrase"],
        "invoke_sub_agent" => &[
            "name",
            "prompt",
            "explanation",
            "preset",
            "contextFiles",
            "specTask",
        ],
        "load_resource" => &["id"],
        "tool_call" => &["tool_id", "arguments"],
        _ => &[],
    };
    let mut parts = Vec::with_capacity(object.len());
    for key in order {
        if let Some(value) = object.get(*key) {
            parts.push(format!(
                "{}:{}",
                serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into()),
                serde_json::to_string(value).unwrap_or_else(|_| "null".into())
            ));
        }
    }
    for (key, value) in object {
        if order.contains(&key.as_str()) {
            continue;
        }
        parts.push(format!(
            "{}:{}",
            serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into()),
            serde_json::to_string(value).unwrap_or_else(|_| "null".into())
        ));
    }
    format!("{{{}}}", parts.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kiro_types::conversation::{
        ConversationState, CurrentMessage, HistoryAssistantMessage, HistoryUserMessage,
        ReasoningText, UserInputMessageContext,
    };
    use crate::kiro_types::tool::{InputSchema, Tool, ToolSpecification};

    fn tool(name: &str) -> Tool {
        Tool {
            tool_specification: ToolSpecification {
                name: name.into(),
                description: "Read a file".into(),
                input_schema: InputSchema::from_json(serde_json::json!({"type":"object"})),
            },
        }
    }

    /// 子代理:`kiro:root_conversation_id` 指向主对话(与主对话的 conversation_id 同一套成型)。
    #[test]
    fn subagent_root_points_at_main_conversation() {
        let mut sub = state();
        sub.conversation_id = "2f1c0b8e-0000-4000-8000-0000000000aa".into();
        sub.root_conversation_id = Some("2f1c0b8e-0000-4000-8000-000000000001".into());
        let req = request(sub, None);
        let v: serde_json::Value = serde_json::from_str(&request_body(&req).unwrap()).unwrap();
        let md = &v["metadata"];
        assert_eq!(
            md["kiro:root_conversation_id"],
            "2f1c0b8e-0000-4000-8000-000000000001"
        );
        assert_eq!(
            md["kiro:conversation_id"],
            "2f1c0b8e-0000-4000-8000-0000000000aa"
        );
    }

    fn state() -> ConversationState {
        let mut history_user = UserMessage::new("old question", "claude-opus-5.5");
        let mut two_part = ToolResult::success("tu0", "line1");
        two_part.content.push(
            serde_json::json!({"text": "line2"})
                .as_object()
                .unwrap()
                .clone(),
        );
        history_user.user_input_message_context.tool_results = vec![two_part];
        history_user
            .images
            .push(KiroImage::from_base64("PNG", "aW1n"));
        history_user
            .documents
            .push(KiroDocument::from_base64("notes", "md", "ZG9j"));
        let assistant = AssistantMessage::new("old answer")
            .with_tool_uses(vec![ToolUseEntry::new("tu1", "read_file")
                .with_input(serde_json::json!({"path":"a.rs"}))])
            .with_reasoning_content(ReasoningContent::ReasoningText {
                reasoning_text: ReasoningText {
                    text: "thinking".into(),
                    signature: "sig".into(),
                },
            });
        let current = UserInputMessage::new("new question", "claude-opus-5.5").with_context(
            UserInputMessageContext::new().with_tools(vec![tool("read_file"), tool("")]),
        );
        ConversationState::new("2f1c0b8e-0000-4000-8000-000000000001")
            .with_current_message(CurrentMessage::new(current))
            .with_history(vec![
                Message::User(HistoryUserMessage {
                    user_input_message: history_user,
                }),
                Message::Assistant(HistoryAssistantMessage {
                    assistant_response_message: assistant,
                }),
            ])
    }

    fn request(state: ConversationState, amrf: Option<serde_json::Value>) -> KiroRequest {
        KiroRequest {
            conversation_state: state,
            profile_arn: Some("arn:test".into()),
            additional_model_request_fields: amrf,
            agent_mode: Some("vibe".into()),
            system_prompt: None,
        }
    }

    fn minimal_request(model: &str) -> KiroRequest {
        let current = UserInputMessage::new("hi", model);
        let state = ConversationState::new("2f1c0b8e-0000-4000-8000-000000000001")
            .with_current_message(CurrentMessage::new(current));
        request(state, None)
    }

    #[test]
    fn 真机_1_6_42_metadata主对话与标题body原始字符串() {
        let id = "2f1c0b8e-0000-4000-8000-000000000001";
        let main = request_body_with_profile(
            &minimal_request("claude-sonnet-5.5"),
            ResponseBodyProfile {
                default_v2_mode: true,
                session_title: false,
                is_cli39: false,
            },
        )
        .unwrap();
        assert_eq!(
            main,
            format!(
                r#"{{"model":"claude-sonnet-5.5","input":[{{"role":"user","content":"hi"}}],"stream":true,"origin":"AI_EDITOR","profileArn":"arn:test","metadata":{{"kiro:agent_mode":"default-v2","kiro:mode_identifier":"default-v2","kiro:conversation_id":"{id}","kiro:root_conversation_id":"{id}"}}}}"#
            )
        );
        let title = request_body_with_profile(
            &minimal_request("simple-task"),
            ResponseBodyProfile {
                default_v2_mode: true,
                session_title: true,
                is_cli39: false,
            },
        )
        .unwrap();
        assert_eq!(
            title,
            format!(
                r#"{{"model":"simple-task","input":[{{"role":"user","content":"hi"}}],"stream":true,"origin":"AI_EDITOR","profileArn":"arn:test","metadata":{{"kiro:agent_mode":"session-title","kiro:mode_identifier":"default-v2","kiro:conversation_id":"{id}","kiro:root_conversation_id":"{id}"}}}}"#
            )
        );
    }

    #[test]
    fn 静态_1_6_42_完整请求形状() {
        let mut req = request(
            state(),
            Some(serde_json::json!({"output_config": {"effort": "medium"}})),
        );
        fresh_continuation_id(&mut req);
        let body = request_body_with_profile(
            &req,
            ResponseBodyProfile {
                default_v2_mode: true,
                session_title: false,
                is_cli39: false,
            },
        )
        .unwrap();
        // 顶层键序与 1.6.42 真机一致。
        assert!(
            body.starts_with("{\"model\":\"claude-opus-5.5\",\"input\":"),
            "{body}"
        );
        // serde_json::Value 会把键排序,键序只能在原始字符串上看(顶层键第一次出现的位置)。
        let positions: Vec<usize> = [
            "\"model\":",
            "\"input\":",
            "\"tools\":",
            "\"stream\":",
            "\"origin\":",
            "\"profileArn\":",
            "\"metadata\":",
            "\"reasoning\":",
        ]
        .iter()
        .map(|k| body.find(k).unwrap_or_else(|| panic!("缺 {k}")))
        .collect();
        assert!(
            positions.windows(2).all(|w| w[0] < w[1]),
            "顶层键序不对: {body}"
        );
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["origin"], "AI_EDITOR");
        assert_eq!(v["stream"], true);
        assert!(v.get("instructions").is_none());
        // 抓包里 opus-5.5 的 reasoning 只有 effort。
        assert_eq!(v["reasoning"], serde_json::json!({"effort": "medium"}));
        let md = &v["metadata"];
        assert_eq!(md["kiro:agent_mode"], "default-v2");
        assert_eq!(md["kiro:mode_identifier"], "default-v2");
        assert_eq!(
            md["kiro:conversation_id"],
            "2f1c0b8e-0000-4000-8000-000000000001"
        );
        assert_eq!(md["kiro:root_conversation_id"], md["kiro:conversation_id"]);
        assert!(md["kiro:agent_continuation_id"].as_str().unwrap().len() == 36);
        assert!(md.get("kiro:agent_task_type").is_none());
        // 无名工具被跳过。
        assert_eq!(v["tools"].as_array().unwrap().len(), 1);
        assert_eq!(v["tools"][0]["type"], "function");
        let input = v["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "function_call_output");
        assert_eq!(
            input[0]["output"], "line1\nline2",
            "多个 text 块用单个换行拼接"
        );
        assert_eq!(input[1]["role"], "user");
        assert_eq!(
            input[1]["content"][0],
            serde_json::json!({"type":"input_text","text":"old question"})
        );
        assert_eq!(
            input[1]["content"][1]["image_url"],
            "data:image/png;base64,aW1n"
        );
        assert_eq!(input[1]["content"][2]["filename"], "notes.md");
        assert_eq!(
            input[1]["content"][2]["file_data"],
            "data:text/markdown;base64,ZG9j"
        );
        assert_eq!(input[2]["type"], "reasoning");
        assert_eq!(input[2]["summary"], serde_json::json!([]));
        let envelope: serde_json::Value =
            serde_json::from_str(input[2]["encrypted_content"].as_str().unwrap()).unwrap();
        assert_eq!(
            envelope,
            serde_json::json!({"reasoningText": {"text": "thinking", "signature": "sig"}})
        );
        assert_eq!(
            input[3],
            serde_json::json!({"role":"assistant","content":"old answer"})
        );
        assert_eq!(input[4]["type"], "function_call");
        assert_eq!(input[4]["arguments"], "{\"path\":\"a.rs\"}");
        assert_eq!(
            input[5],
            serde_json::json!({"role":"user","content":"new question"})
        );
        assert_eq!(input.len(), 6);
    }

    #[test]
    fn unsigned_or_empty_reasoning_is_not_replayed() {
        for (text, sig) in [("t", ""), ("", "s")] {
            let r = ReasoningContent::ReasoningText {
                reasoning_text: ReasoningText {
                    text: text.into(),
                    signature: sig.into(),
                },
            };
            assert!(reasoning_item(&r).is_none(), "text={text:?} sig={sig:?}");
        }
        let red = ReasoningContent::Redacted {
            redacted_content: "QUJD".into(),
        };
        let ResponseInput::Reasoning {
            encrypted_content, ..
        } = reasoning_item(&red).unwrap()
        else {
            panic!("redacted 应生成 reasoning item");
        };
        assert_eq!(encrypted_content, r#"{"redactedContent":"QUJD"}"#);
    }

    #[test]
    fn missing_reasoning_fields_are_omitted_and_full_set_maps_through() {
        let bare = || {
            ConversationState::new("c").with_current_message(CurrentMessage::new(
                UserInputMessage::new("hi", "claude-sonnet-5.5"),
            ))
        };
        let v: serde_json::Value = serde_json::from_str(
            &request_body(&KiroRequest {
                conversation_state: bare(),
                profile_arn: None,
                additional_model_request_fields: None,
                agent_mode: None,
                system_prompt: None,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(v.get("reasoning").is_none());
        assert!(v.get("profileArn").is_none());
        assert!(v.get("tools").is_none());
        assert_eq!(v["metadata"]["kiro:agent_mode"], "vibe");
        assert!(v["metadata"].get("kiro:agent_continuation_id").is_none());
        let full = response_reasoning(Some(&serde_json::json!({
            "thinking": {"type": "adaptive", "display": "summarized"},
            "output_config": {"effort": "high"}
        })))
        .unwrap();
        assert_eq!(full.thinking_type.as_deref(), Some("adaptive"));
        assert_eq!(full.effort.as_deref(), Some("high"));
        assert_eq!(full.summary.as_deref(), Some("summarized"));
        // 空串当缺省(客户端 `n.length>0` 判定)。
        assert!(
            response_reasoning(Some(&serde_json::json!({"output_config": {"effort": ""}})))
                .is_none()
        );
    }

    #[test]
    fn 静态_system_injection时instructions位于input之后() {
        let mut request = minimal_request("claude-sonnet-5.5");
        request.system_prompt = Some("系统提示".into());
        let body = request_body(&request).unwrap();
        assert!(body.starts_with(
            r#"{"model":"claude-sonnet-5.5","input":[{"role":"user","content":"hi"}],"instructions":"系统提示","stream":true"#
        ));
    }

    #[test]
    fn continuation_is_fresh_per_turn() {
        let mut a = request(state(), None);
        let mut b = request(state(), None);
        fresh_continuation_id(&mut a);
        fresh_continuation_id(&mut b);
        assert_ne!(
            a.conversation_state.agent_continuation_id,
            b.conversation_state.agent_continuation_id
        );
        let legacy = session_id("sess_x");
        assert!(!legacy.starts_with("sess_"));
        assert_eq!(uuid::Uuid::parse_str(&legacy).unwrap().get_version_num(), 4);
    }

    #[test]
    fn session_id_is_stable_v4_uuid() {
        // caio 派生值的版本位/变体位是随机的(真实样例 `…-ee50-…`)。
        let raw = "03c28f0c-f525-ee50-1234-56789abcdef0";
        let id = session_id(raw);
        let parsed = uuid::Uuid::parse_str(&id).unwrap();
        assert_eq!(parsed.get_version_num(), 4);
        assert_eq!(parsed.get_variant(), uuid::Variant::RFC4122);
        // 只动版本/变体位:其余字节不变,同一输入恒等(格式切换时缓存冷一次)。
        assert_eq!(id, "03c28f0c-f525-4e50-9234-56789abcdef0");
        assert_eq!(session_id(raw), id);
        assert_eq!(session_id(&id), id);
        assert_eq!(
            session_id(&format!("sess_{raw}")),
            id,
            "旧格式与新格式一一对应"
        );
        // 不同会话仍不同。
        assert_ne!(session_id("03c28f0c-f525-ee50-1234-56789abcdef1"), id);
    }

    #[test]
    fn spec_task_type_is_the_only_one_forwarded() {
        let mut s = state();
        s.agent_task_type = Some("vibe".into());
        let v: serde_json::Value =
            serde_json::from_str(&request_body(&request(s, None)).unwrap()).unwrap();
        assert!(v["metadata"].get("kiro:agent_task_type").is_none());
        for kind in ["spec", "spectask"] {
            let mut s = state();
            s.agent_task_type = Some(kind.into());
            let v: serde_json::Value =
                serde_json::from_str(&request_body(&request(s, None)).unwrap()).unwrap();
            assert_eq!(v["metadata"]["kiro:agent_task_type"], "spectask", "{kind}");
        }
    }
}
