//! Kilo `/api/v1/responses` 强类型白名单出站请求体构建器（严禁原地删黑名单键透传）。
//!
//! 严格对齐用户确认的 Q2 分级规则与三轮 33 次实测抓包基线：
//! - **明确拒绝（HTTP 400）**：`previous_response_id`、`store: true`、`background: true`、
//!   `reasoning.experimental` / `persistent` / `deadline`、`input_audio` / `audio/*`、
//!   `input_video` / `video/*`、非 `function` 托管工具（`web_search` / `code_interpreter` / `image_generation` 等）；
//! - **白名单重建并审计剥离**：`temperature`、`top_p`、`metadata`、`user`、`safety_identifier`、
//!   `logprobs`、`top_logprobs`、`logit_bias`、`n`、`parallel_tool_calls`、`truncation`、`service_tier`、
//!   `prompt_cache_key`、`prompt_cache_retention`、全部 `id` / `status` / `item_reference`、`tools[].strict` 等；
//! - **精确对齐 `kilo v7.9.0` 线缆形态**：
//!   - 顶层 `instructions` 归一化为 `input[0]`，纯字符串 `input` 归一化为 `user` 消息；
//!   - `input[0].role`：开 `reasoning` 时为 `"developer"`，未开时为 `"system"`；
//!   - 命中 `supports_prompt_cache_breakpoint` 的模型在 `input[0].content[0]` 及末尾 `user` 消息挂
//!     `"prompt_cache_breakpoint": {"mode": "explicit"}`；别名模型省略断点与数组包装；
//!   - 多模态 `function_call_output` 数组按 R3 `#019` 拆分为纯文本 `fco` + 紧跟合成 `role: "user"`
//!     （`"Attached media from tool result:"` + 媒体块）；
//!   - 保留多条连续 `reasoning`（R3 `#032` `--variant max` 双推理回放）与 `assistant.phase`
//!     （`"commentary"` / `"final_answer"`）；
//!   - `max_output_tokens` 钳制至 `32000`、`store: false`、`stream: true`。

use std::collections::HashSet;

use gw_core::account::Account;
use gw_core::error::UpstreamError;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::codex_bridge::{CodexToolBridge, DEFAULT_LOCAL_SHELL_WIRE_NAME};
use crate::models::KiloModelEntry;
use crate::rewrite::KiloPromptRewriter;

/// 词法保序 JSON 值（仅用于 `tools[].parameters` 与 `text.format.schema` 等任意 JSON Schema，
/// 避免 `serde_json::Value` 默认 `BTreeMap` 把 `{"type":"object","properties":...}` 按字母重排为
/// `{"properties":...,"type":"object"}`，从而与 Bun/V8 `JSON.parse -> JSON.stringify` 逐字节对齐）。
#[derive(Debug, Clone, PartialEq)]
pub enum OrderedJson {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<OrderedJson>),
    Object(Vec<(String, OrderedJson)>),
}

impl OrderedJson {
    /// 默认空对象 JSON Schema，严格按自然顺序 `type` 在前、`properties` 在后。
    pub fn default_empty_object_schema() -> Self {
        Self::Object(vec![
            ("type".to_owned(), Self::String("object".to_owned())),
            ("properties".to_owned(), Self::Object(Vec::new())),
        ])
    }

    /// Codex `type: "custom"` 工具映射为 Kilo 标准 `function` 时的确定性单参数 Schema。
    pub fn custom_tool_parameters() -> Self {
        Self::Object(vec![
            ("type".to_owned(), Self::String("object".to_owned())),
            (
                "properties".to_owned(),
                Self::Object(vec![(
                    "input".to_owned(),
                    Self::Object(vec![
                        ("type".to_owned(), Self::String("string".to_owned())),
                        (
                            "description".to_owned(),
                            Self::String("Raw payload string for this tool".to_owned()),
                        ),
                    ]),
                )]),
            ),
            (
                "required".to_owned(),
                Self::Array(vec![Self::String("input".to_owned())]),
            ),
            ("additionalProperties".to_owned(), Self::Bool(false)),
        ])
    }

    /// Codex `type: "local_shell"` 工具映射为 Kilo 标准 `function` 时的确定性 Schema。
    pub fn local_shell_parameters() -> Self {
        Self::Object(vec![
            ("type".to_owned(), Self::String("object".to_owned())),
            (
                "properties".to_owned(),
                Self::Object(vec![
                    (
                        "command".to_owned(),
                        Self::Object(vec![
                            ("type".to_owned(), Self::String("array".to_owned())),
                            (
                                "items".to_owned(),
                                Self::Object(vec![(
                                    "type".to_owned(),
                                    Self::String("string".to_owned()),
                                )]),
                            ),
                            (
                                "description".to_owned(),
                                Self::String("Command and arguments (argv array)".to_owned()),
                            ),
                        ]),
                    ),
                    (
                        "working_directory".to_owned(),
                        Self::Object(vec![(
                            "type".to_owned(),
                            Self::String("string".to_owned()),
                        )]),
                    ),
                    (
                        "timeout_ms".to_owned(),
                        Self::Object(vec![(
                            "type".to_owned(),
                            Self::String("integer".to_owned()),
                        )]),
                    ),
                ]),
            ),
            (
                "required".to_owned(),
                Self::Array(vec![Self::String("command".to_owned())]),
            ),
            ("additionalProperties".to_owned(), Self::Bool(false)),
        ])
    }

    /// 从 `serde_json::Value` 构造 `OrderedJson`（用于 `additional_tools` 等内嵌工具 Schema 回退）。
    pub fn from_serde_value(val: &Value) -> Self {
        match val {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => Self::Number(n.clone()),
            Value::String(s) => Self::String(s.clone()),
            Value::Array(arr) => Self::Array(arr.iter().map(Self::from_serde_value).collect()),
            Value::Object(map) => Self::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), Self::from_serde_value(v)))
                    .collect(),
            ),
        }
    }

    pub fn is_object(&self) -> bool {
        matches!(self, Self::Object(_))
    }

    pub fn as_array(&self) -> Option<&[OrderedJson]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&OrderedJson> {
        match self {
            Self::Object(pairs) => pairs.iter().find_map(|(k, v)| (k == key).then_some(v)),
            _ => None,
        }
    }
}

impl Serialize for OrderedJson {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(b) => serializer.serialize_bool(*b),
            Self::Number(n) => n.serialize(serializer),
            Self::String(s) => serializer.serialize_str(s),
            Self::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Self::Object(pairs) => {
                let mut map = serializer.serialize_map(Some(pairs.len()))?;
                for (k, v) in pairs {
                    map.serialize_entry(k, v)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for OrderedJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OrderedJsonVisitor;

        impl<'de> Visitor<'de> for OrderedJsonVisitor {
            type Value = OrderedJson;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any valid JSON value")
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OrderedJson::Null)
            }

            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(OrderedJson::Bool(v))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(OrderedJson::Number(serde_json::Number::from(v)))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(OrderedJson::Number(serde_json::Number::from(v)))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(v)
                    .map(OrderedJson::Number)
                    .ok_or_else(|| de::Error::custom("非有限 JSON 浮点数"))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OrderedJson::String(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(OrderedJson::String(v))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(elem) = seq.next_element()? {
                    items.push(elem);
                }
                Ok(OrderedJson::Array(items))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let cap = map.size_hint().unwrap_or(0);
                let mut pairs: Vec<(String, OrderedJson)> = Vec::with_capacity(cap);
                let mut index_by_key: std::collections::HashMap<String, usize> =
                    std::collections::HashMap::with_capacity(cap);
                while let Some((k, v)) = map.next_entry::<String, OrderedJson>()? {
                    // 对齐 JS JSON.parse：同层重复键 O(1) 原地覆盖，绝不向出站写出重复键，且无 O(N^2) DoS
                    if let Some(&idx) = index_by_key.get(&k) {
                        pairs[idx].1 = v;
                    } else {
                        let idx = pairs.len();
                        index_by_key.insert(k.clone(), idx);
                        pairs.push((k, v));
                    }
                }
                Ok(OrderedJson::Object(pairs))
            }
        }

        deserializer.deserialize_any(OrderedJsonVisitor)
    }
}

/// 轻量只提取 `tools`、`text`（及仅当含 `additional_tools` / `tool_search_output` 时的 `input`）原始词法键序；
/// 其余大字段经 `IgnoredAny` 零分配跳过，且对顶层重复键与 `serde_json::Value` 保持一致的 last-key-wins 语义。
#[derive(Default)]
struct InboundOrderedMeta {
    tools: Option<OrderedJson>,
    text: Option<OrderedJson>,
    input: Option<OrderedJson>,
}

struct InboundOrderedMetaSeed {
    include_input: bool,
}

impl<'de> DeserializeSeed<'de> for InboundOrderedMetaSeed {
    type Value = InboundOrderedMeta;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct MetaVisitor {
            include_input: bool,
        }

        impl<'de> Visitor<'de> for MetaVisitor {
            type Value = InboundOrderedMeta;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a Responses JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = InboundOrderedMeta::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "tools" => out.tools = Some(map.next_value::<OrderedJson>()?),
                        "text" => out.text = Some(map.next_value::<OrderedJson>()?),
                        "input" if self.include_input => {
                            out.input = Some(map.next_value::<OrderedJson>()?)
                        }
                        _ => {
                            let _ = map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(out)
            }
        }

        deserializer.deserialize_map(MetaVisitor {
            include_input: self.include_input,
        })
    }
}

pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 32_000;
const ALLOWED_REASONING_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const ALLOWED_ASSISTANT_PHASES: &[&str] = &["commentary", "final_answer"];

/// 显式缓存断点（对齐官方 `kilo v7.9.0`）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PromptCacheBreakpoint {
    pub mode: &'static str,
}

impl PromptCacheBreakpoint {
    pub const fn explicit() -> Self {
        Self { mode: "explicit" }
    }
}

/// 强类型出站 `/api/v1/responses` 请求体（绝不保留任何原始未知 JSON 键）。
///
/// 字段声明顺序严格对齐官方 `kilo v7.9.0`（`@ai-sdk/openai` `openai-responses-language-model.ts` `baseArgs`）
/// 与三轮 33 次实测抓包：`model, input, max_output_tokens, [text], store, [include], [reasoning], [tools], [tool_choice], stream`。
#[derive(Debug, Clone, Serialize)]
pub struct KiloResponsesRequest {
    pub model: String,
    pub input: Vec<KiloInputItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<KiloTextConfig>,
    pub store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<KiloReasoning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<KiloFunctionTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<KiloToolChoice>,
    pub stream: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct KiloReasoning {
    pub effort: String,
}

/// 字段序对齐 `@ai-sdk/openai` `baseArgs.text`：`format` 在前、`verbosity` 在后。
#[derive(Debug, Clone, Serialize)]
pub struct KiloTextConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<KiloTextFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<String>,
}

/// 字段序对齐 `@ai-sdk/openai` `baseArgs.text.format`：`type, strict, name, description, schema`。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KiloTextFormat {
    Text,
    JsonObject,
    JsonSchema {
        #[serde(skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        schema: OrderedJson,
    },
}

/// 严格 4 键函数工具定义（`type`, `name`, `description`, `parameters`，显式省略 `strict`）。
#[derive(Debug, Clone, Serialize)]
pub struct KiloFunctionTool {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub name: String,
    pub description: String,
    pub parameters: OrderedJson,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum KiloToolChoice {
    Mode(&'static str),
    Function {
        #[serde(rename = "type")]
        kind: &'static str,
        name: String,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum KiloInputItem {
    SystemMessage {
        role: &'static str,
        content: KiloSystemContent,
    },
    UserMessage {
        role: &'static str,
        content: Vec<KiloUserPart>,
    },
    AssistantMessage {
        role: &'static str,
        content: Vec<KiloAssistantPart>,
        #[serde(skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
    },
    FunctionCall {
        #[serde(rename = "type")]
        kind: &'static str,
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        #[serde(rename = "type")]
        kind: &'static str,
        call_id: String,
        output: String,
    },
    Reasoning {
        #[serde(rename = "type")]
        kind: &'static str,
        encrypted_content: String,
        summary: Vec<KiloSummaryText>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct KiloSummaryText {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum KiloSystemContent {
    Text(String),
    Parts(Vec<KiloSystemTextPart>),
}

#[derive(Debug, Clone, Serialize)]
pub struct KiloSystemTextPart {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum KiloUserPart {
    #[serde(rename = "input_text")]
    InputText {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    #[serde(rename = "input_image")]
    InputImage {
        image_url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    #[serde(rename = "input_file")]
    InputFile {
        filename: String,
        file_data: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
}

impl KiloUserPart {
    fn set_cache_breakpoint(&mut self, bp: PromptCacheBreakpoint) {
        match self {
            Self::InputText {
                prompt_cache_breakpoint,
                ..
            }
            | Self::InputImage {
                prompt_cache_breakpoint,
                ..
            }
            | Self::InputFile {
                prompt_cache_breakpoint,
                ..
            } => *prompt_cache_breakpoint = Some(bp),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum KiloAssistantPart {
    #[serde(rename = "output_text")]
    OutputText { text: String },
    #[serde(rename = "refusal")]
    Refusal { refusal: String },
}

/// 构建结果 + 审计摘要（用于结构化日志与诊断）。
#[derive(Debug, Clone)]
pub struct BuiltWireRequest {
    pub request: KiloResponsesRequest,
    pub json: String,
    pub stripped_fields: Vec<String>,
    pub rewrite_hits: Vec<String>,
    pub has_tools: bool,
    pub effort_req: Option<String>,
    /// Codex CLI / Codex Desktop 双向工具映射表（无翻译工具时为空，出站 SSE 零开销直通）。
    pub codex_bridge: CodexToolBridge,
}

/// 从客户端原始 `/v1/responses` JSON 字符串严格按白名单重建 Kilo 出站请求体。
pub fn build_kilo_responses_request(
    raw_body: &str,
    model_entry: &KiloModelEntry,
    account: &Account,
    rewriter: &KiloPromptRewriter,
    max_output_tokens_cap: u32,
) -> Result<BuiltWireRequest, UpstreamError> {
    let parsed: Value = serde_json::from_str(raw_body)
        .map_err(|e| UpstreamError::bad_request_visible(format!("无效 JSON 请求体: {e}")))?;
    let Some(obj) = parsed.as_object() else {
        return Err(UpstreamError::bad_request_visible(
            "Responses 请求体必须是 JSON 对象",
        ));
    };

    // ── 1. 分级拒绝（语义不等价字段 -> 明确 HTTP 400） ──
    if let Some(prev) = obj.get("previous_response_id") {
        if !prev.is_null() && prev.as_str().map(str::trim).is_none_or(|s| !s.is_empty()) {
            return Err(UpstreamError::bad_request_visible(
                "当前通道不支持 previous_response_id（仅支持无状态完整上下文重放）",
            ));
        }
    }
    if obj.get("store").and_then(Value::as_bool) == Some(true) {
        return Err(UpstreamError::bad_request_visible(
            "当前通道不支持 store=true（仅支持无状态模式 store=false）",
        ));
    }
    if obj.get("background").and_then(Value::as_bool) == Some(true) {
        return Err(UpstreamError::bad_request_visible(
            "当前通道不支持 background=true 后台异步模式",
        ));
    }

    // ── 2. 审计记录所有被白名单剥离的顶层键 ──
    const TOP_ALLOWED: &[&str] = &[
        "model",
        "input",
        "instructions",
        "max_output_tokens",
        "max_completion_tokens",
        "store",
        "tools",
        "tool_choice",
        "include",
        "reasoning",
        "text",
        "stream",
    ];
    let mut stripped_fields = Vec::new();
    for key in obj.keys() {
        if !TOP_ALLOWED.contains(&key.as_str()) {
            stripped_fields.push(key.clone());
        }
    }

    // ── 3. 解析并严格校验 reasoning ──
    let reasoning = parse_reasoning(obj.get("reasoning"), model_entry, &mut stripped_fields)?;
    let effort_req = reasoning.as_ref().map(|r| r.effort.clone());
    // 当模型显式支持 `reasoning.effort = "none"` 时发出 `{"effort":"none"}` 关闭思考，
    // 但不附带 `include: ["reasoning.encrypted_content"]`，且 `input[0]` 使用 `role: "system"`。
    let reasoning_active = reasoning.as_ref().is_some_and(|r| r.effort != "none");
    let include = reasoning_active.then(|| vec!["reasoning.encrypted_content".to_owned()]);

    // ── 4. 解析并严格重建 tools / tool_choice（含 Codex CLI/Desktop custom/namespace/local_shell/additional_tools） ──
    let raw_input = obj.get("input").ok_or_else(|| {
        UpstreamError::bad_request_visible("Responses 请求体缺少 input 字段")
    })?;
    let has_embedded_tools = raw_input.as_array().is_some_and(|items| {
        items.iter().any(|it| {
            matches!(
                it.get("type").and_then(Value::as_str),
                Some("additional_tools" | "tool_search_output")
            )
        })
    });
    // 仅在存在 `tools`、`text` 或内嵌 `additional_tools`/`tool_search_output` 时按词法顺序提取 Schema 子树（其余大字段零分配跳过）
    let ordered_meta = if obj.contains_key("tools") || obj.contains_key("text") || has_embedded_tools
    {
        let mut de = serde_json::Deserializer::from_str(raw_body);
        InboundOrderedMetaSeed {
            include_input: has_embedded_tools,
        }
        .deserialize(&mut de)
        .map_err(|e| {
            UpstreamError::bad_request_visible(format!("解析工具/文本 Schema JSON 失败: {e}"))
        })?
    } else {
        InboundOrderedMeta::default()
    };

    let mut codex_bridge = CodexToolBridge::default();
    let tools = parse_tools_with_codex_bridge(
        obj.get("tools"),
        ordered_meta.tools.as_ref(),
        raw_input,
        ordered_meta.input.as_ref(),
        &mut codex_bridge,
        &mut stripped_fields,
    )?;
    let has_tools = tools.as_ref().is_some_and(|t| !t.is_empty());
    if has_tools && !model_entry.supports_tools {
        return Err(UpstreamError::bad_request_visible(format!(
            "当前模型 {} 不支持函数工具调用 (tools)",
            model_entry.public_id
        )));
    }
    let tool_choice = parse_tool_choice(
        obj.get("tool_choice"),
        has_tools,
        &codex_bridge,
        &mut stripped_fields,
    )?;

    // ── 5. 解析 text（verbosity / format） ──
    let text = parse_text_config(
        obj.get("text"),
        ordered_meta.text.as_ref(),
        &mut stripped_fields,
    )?;

    // ── 6. 解析并钳制 max_output_tokens（同时尊重模型自身 max_completion_tokens 上限，M1 修复） ──
    let model_max = model_entry.max_completion_tokens.max(1);
    let cap = max_output_tokens_cap.max(1).min(model_max);
    let requested_max = obj
        .get("max_output_tokens")
        .or_else(|| obj.get("max_completion_tokens"))
        .and_then(Value::as_u64);
    let max_output_tokens = Some(match requested_max {
        Some(v) if v > 0 => (v.min(cap as u64)) as u32,
        _ => cap,
    });

    // ── 7. 解析、规整并白名单重建 input[] ──
    let top_instructions = obj
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let (input, rewrite_hits) = build_input_items(
        raw_input,
        top_instructions,
        reasoning_active,
        model_entry,
        account,
        rewriter,
        &codex_bridge,
        &mut stripped_fields,
    )?;

    if input.is_empty() {
        return Err(UpstreamError::bad_request_visible(
            "Responses 请求体 input 不能为空",
        ));
    }

    let request = KiloResponsesRequest {
        model: model_entry.wire_id.clone(),
        input,
        max_output_tokens,
        text,
        store: false,
        include,
        reasoning,
        tools,
        tool_choice,
        stream: true,
    };
    let json = serde_json::to_string(&request).map_err(|e| {
        UpstreamError::bad_request(format!("序列化 Kilo 出站请求失败: {e}"))
    })?;

    Ok(BuiltWireRequest {
        request,
        json,
        stripped_fields,
        rewrite_hits,
        has_tools,
        effort_req,
        codex_bridge,
    })
}

fn parse_reasoning(
    raw: Option<&Value>,
    model_entry: &KiloModelEntry,
    stripped: &mut Vec<String>,
) -> Result<Option<KiloReasoning>, UpstreamError> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(map) = val.as_object() else {
        return Err(UpstreamError::bad_request_visible(
            "reasoning 字段必须是 JSON 对象",
        ));
    };
    if map.contains_key("experimental")
        || map.contains_key("persistent")
        || map.contains_key("deadline")
        || map
            .get("mode")
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("persistent"))
    {
        return Err(UpstreamError::bad_request_visible(
            "当前通道不支持持久推理模式 (reasoning.experimental / persistent)",
        ));
    }
    for k in map.keys() {
        if k != "effort" {
            stripped.push(format!("reasoning.{k}"));
        }
    }
    let Some(effort_val) = map.get("effort") else {
        return Ok(None);
    };
    if effort_val.is_null() {
        return Ok(None);
    }
    let Some(effort_raw) = effort_val.as_str() else {
        return Err(UpstreamError::bad_request_visible(
            "reasoning.effort 必须是字符串",
        ));
    };
    let effort_in = effort_raw.trim().to_ascii_lowercase();
    if effort_in.is_empty() {
        return Ok(None);
    }
    if effort_in == "persistent" {
        return Err(UpstreamError::bad_request_visible(
            "当前通道不支持持久推理模式 (reasoning.effort=persistent)",
        ));
    }
    if matches!(effort_in.as_str(), "none" | "disabled") {
        if effort_in == "disabled" {
            stripped.push("reasoning.effort.disabled->none".to_owned());
        }
        if model_entry.supports_reasoning
            && model_entry
                .reasoning_efforts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case("none"))
        {
            return Ok(Some(KiloReasoning {
                effort: "none".to_owned(),
            }));
        }
        return Ok(None);
    }
    if !model_entry.supports_reasoning {
        return Err(UpstreamError::bad_request_visible(format!(
            "当前模型 {} 不支持 reasoning 参数",
            model_entry.public_id
        )));
    }
    // 兼容 Codex CLI / Desktop 扩展档位：`minimal` -> `low`，`ultra` -> 模型支持的最高档（max/xhigh/high）
    let effort = match effort_in.as_str() {
        "minimal" => {
            stripped.push("reasoning.effort.minimal->low".to_owned());
            "low".to_owned()
        }
        "ultra" => {
            let mapped = ["max", "xhigh", "high", "medium", "low"]
                .iter()
                .find(|cand| {
                    model_entry.reasoning_efforts.is_empty()
                        || model_entry
                            .reasoning_efforts
                            .iter()
                            .any(|a| a.eq_ignore_ascii_case(cand))
                })
                .copied()
                .unwrap_or("high");
            stripped.push(format!("reasoning.effort.ultra->{mapped}"));
            mapped.to_owned()
        }
        _ => effort_in,
    };
    if !ALLOWED_REASONING_EFFORTS.contains(&effort.as_str()) {
        return Err(UpstreamError::bad_request_visible(format!(
            "不支持的 reasoning.effort 值: {effort}（允许 low / medium / high / xhigh / max）"
        )));
    }
    if !model_entry.reasoning_efforts.is_empty()
        && !model_entry
            .reasoning_efforts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&effort))
    {
        return Err(UpstreamError::bad_request_visible(format!(
            "当前模型 {} 不支持 reasoning.effort={effort}",
            model_entry.public_id
        )));
    }
    Ok(Some(KiloReasoning { effort }))
}

fn pre_reserve_plain_functions_in_array(arr: &[Value], bridge: &mut CodexToolBridge) {
    for item in arr {
        let Some(map) = item.as_object() else {
            continue;
        };
        if map.get("type").and_then(Value::as_str).map(str::trim) != Some("function") {
            continue;
        }
        let func_obj = map.get("function").and_then(Value::as_object).unwrap_or(map);
        if let Some(name) = func_obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            bridge.reserve_plain_function(name);
        }
    }
}

fn parse_tools_with_codex_bridge(
    raw: Option<&Value>,
    ordered_raw: Option<&OrderedJson>,
    raw_input: &Value,
    ordered_input: Option<&OrderedJson>,
    bridge: &mut CodexToolBridge,
    stripped: &mut Vec<String>,
) -> Result<Option<Vec<KiloFunctionTool>>, UpstreamError> {
    // 预扫描：优先预留全部普通顶层 `type: "function"` 工具名（覆盖 `tools[]` 与 `input[]` 内嵌工具），
    // 确保即使 `namespace`/`custom`/`local_shell` 排在前面也不会抢占普通函数名或将其静默丢弃。
    if let Some(arr) = raw.and_then(Value::as_array) {
        pre_reserve_plain_functions_in_array(arr, bridge);
    }
    if let Some(items) = raw_input.as_array() {
        for item in items {
            let Some(map) = item.as_object() else {
                continue;
            };
            let item_type = map.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(item_type, "additional_tools" | "tool_search_output") {
                if let Some(embedded_tools) = map.get("tools").and_then(Value::as_array) {
                    pre_reserve_plain_functions_in_array(embedded_tools, bridge);
                }
            }
        }
    }

    let mut out: Vec<KiloFunctionTool> = Vec::new();
    let mut emitted_names: HashSet<String> = HashSet::new();

    if let Some(val) = raw {
        if !val.is_null() {
            let Some(arr) = val.as_array() else {
                return Err(UpstreamError::bad_request_visible("tools 必须是数组"));
            };
            let ordered_arr = ordered_raw.and_then(OrderedJson::as_array);
            for (idx, item) in arr.iter().enumerate() {
                parse_single_tool(
                    item,
                    ordered_arr.and_then(|a| a.get(idx)),
                    None,
                    &mut out,
                    &mut emitted_names,
                    bridge,
                    stripped,
                    &format!("tools[{idx}]"),
                )?;
            }
        }
    }

    // 吸收 Codex Lite / Desktop 内嵌在 input[] 中的 additional_tools 与 tool_search_output.tools（同步保留原始 Schema 键序）
    if let Some(items) = raw_input.as_array() {
        let ordered_input_arr = ordered_input.and_then(OrderedJson::as_array);
        for (idx, item) in items.iter().enumerate() {
            let Some(map) = item.as_object() else {
                continue;
            };
            let item_type = map.get("type").and_then(Value::as_str).unwrap_or("");
            if !matches!(item_type, "additional_tools" | "tool_search_output") {
                continue;
            }
            if let Some(embedded_tools) = map.get("tools").and_then(Value::as_array) {
                let ordered_embedded = ordered_input_arr
                    .and_then(|a| a.get(idx))
                    .and_then(|it| it.get("tools"))
                    .and_then(OrderedJson::as_array);
                for (tidx, tool_val) in embedded_tools.iter().enumerate() {
                    parse_single_tool(
                        tool_val,
                        ordered_embedded.and_then(|a| a.get(tidx)),
                        None,
                        &mut out,
                        &mut emitted_names,
                        bridge,
                        stripped,
                        &format!("input[{idx}].tools[{tidx}]"),
                    )?;
                }
            }
        }
    }

    if out.is_empty() {
        Ok(None)
    } else {
        Ok(Some(out))
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_single_tool(
    item: &Value,
    ordered_item: Option<&OrderedJson>,
    namespace_ctx: Option<&str>,
    out: &mut Vec<KiloFunctionTool>,
    emitted_names: &mut HashSet<String>,
    bridge: &mut CodexToolBridge,
    stripped: &mut Vec<String>,
    path: &str,
) -> Result<(), UpstreamError> {
    let Some(map) = item.as_object() else {
        return Err(UpstreamError::bad_request_visible(format!(
            "{path} 必须是 JSON 对象"
        )));
    };
    let kind = map
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    match kind {
        "function" => {
            // 兼容嵌套 {"type":"function","function":{"name":...}} 或 Responses 平铺格式
            let func_obj = map.get("function").and_then(Value::as_object).unwrap_or(map);
            let orig_name = func_obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    UpstreamError::bad_request_visible(format!("{path} 缺少有效 name"))
                })?
                .to_owned();
            let description = func_obj
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let ordered_func = ordered_item
                .and_then(|it| it.get("function").filter(|f| f.is_object()))
                .or(ordered_item);
            let parameters = ordered_func
                .and_then(|f| f.get("parameters"))
                .filter(|v| v.is_object())
                .cloned()
                .or_else(|| {
                    func_obj
                        .get("parameters")
                        .filter(|v| v.is_object())
                        .map(OrderedJson::from_serde_value)
                })
                .map(sanitize_openai_schema_root)
                .unwrap_or_else(OrderedJson::default_empty_object_schema);

            for k in map.keys() {
                if !matches!(
                    k.as_str(),
                    "type" | "name" | "description" | "parameters" | "function"
                ) {
                    stripped.push(format!("tools[].{k}"));
                }
            }
            if let Some(fobj) = map.get("function").and_then(Value::as_object) {
                for k in fobj.keys() {
                    if !matches!(k.as_str(), "name" | "description" | "parameters") {
                        stripped.push(format!("tools[].function.{k}"));
                    }
                }
            }

            let wire_name = if let Some(ns) = namespace_ctx {
                bridge.register_namespaced_function(ns, &orig_name)
            } else {
                bridge.reserve_plain_function(&orig_name);
                orig_name
            };
            if emitted_names.insert(wire_name.clone()) {
                out.push(KiloFunctionTool {
                    kind: "function",
                    name: wire_name,
                    description,
                    parameters,
                });
            }
            Ok(())
        }
        "custom" => {
            // Codex CLI / Desktop 自由格式自定义工具（如 apply_patch / exec）-> 包装为单参数 function 工具
            let orig_name = map
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    UpstreamError::bad_request_visible(format!("{path} custom 工具缺少有效 name"))
                })?
                .to_owned();
            let mut description = map
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let mut grammar_note: Option<String> = None;
            if let Some(fmt_val) = map.get("format") {
                stripped.push("tools[].format".to_owned());
                if let Some(fmt_obj) = fmt_val.as_object() {
                    if fmt_obj.get("type").and_then(Value::as_str) == Some("grammar") {
                        let syntax = fmt_obj
                            .get("syntax")
                            .and_then(Value::as_str)
                            .unwrap_or("grammar");
                        if let Some(def) = fmt_obj
                            .get("definition")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if description.is_empty() && def.len() <= 2048 {
                                grammar_note = Some(format!("Grammar ({syntax}):\n{def}"));
                            }
                        }
                    }
                }
            }
            for k in map.keys() {
                if !matches!(k.as_str(), "type" | "name" | "description" | "format") {
                    stripped.push(format!("tools[].{k}"));
                }
            }
            if let Some(note) = grammar_note {
                if !description.is_empty() {
                    description.push_str("\n\n");
                }
                description.push_str(&note);
            }
            if !description.contains(r#"{"input""#) {
                if !description.is_empty() {
                    description.push_str("\n\n");
                }
                description.push_str(
                    r#"Pass the exact raw tool payload string in the JSON argument {"input": "..."}."#,
                );
            }

            stripped.push("tools[].custom->function".to_owned());
            let wire_name = bridge.register_custom(namespace_ctx, &orig_name);
            if emitted_names.insert(wire_name.clone()) {
                out.push(KiloFunctionTool {
                    kind: "function",
                    name: wire_name,
                    description,
                    parameters: OrderedJson::custom_tool_parameters(),
                });
            }
            Ok(())
        }
        "namespace" => {
            if namespace_ctx.is_some() {
                return Err(UpstreamError::bad_request_visible(format!(
                    "{path} 不支持嵌套 namespace 工具"
                )));
            }
            let ns_name = map
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    UpstreamError::bad_request_visible(format!("{path} namespace 缺少有效 name"))
                })?;
            let Some(children) = map.get("tools").and_then(Value::as_array) else {
                return Err(UpstreamError::bad_request_visible(format!(
                    "{path} namespace 缺少 tools 数组"
                )));
            };
            stripped.push("tools[].namespace->flattened".to_owned());
            let ordered_children = ordered_item
                .and_then(|it| it.get("tools"))
                .and_then(OrderedJson::as_array);
            for (cidx, child) in children.iter().enumerate() {
                parse_single_tool(
                    child,
                    ordered_children.and_then(|a| a.get(cidx)),
                    Some(ns_name),
                    out,
                    emitted_names,
                    bridge,
                    stripped,
                    &format!("{path}.tools[{cidx}]"),
                )?;
            }
            Ok(())
        }
        "local_shell" | "shell" => {
            if namespace_ctx.is_some() {
                return Err(UpstreamError::bad_request_visible(format!(
                    "{path} 不支持在 namespace 内嵌套 {kind} 工具"
                )));
            }
            stripped.push("tools[].local_shell->function".to_owned());
            let wire_name = bridge.register_local_shell();
            if emitted_names.insert(wire_name.clone()) {
                out.push(KiloFunctionTool {
                    kind: "function",
                    name: wire_name,
                    description: "Execute a local shell command and return stdout/stderr."
                        .to_owned(),
                    parameters: OrderedJson::local_shell_parameters(),
                });
            }
            Ok(())
        }
        "web_search" | "web_search_preview" | "tool_search" => {
            if namespace_ctx.is_some() {
                return Err(UpstreamError::bad_request_visible(format!(
                    "{path} 不支持在 namespace 内嵌套 {kind} 工具"
                )));
            }
            // Codex CLI / Desktop 默认附带的宿主元工具在 Kilo 通道不可调用，按白名单安全剥离避免首轮 400
            stripped.push(format!("tools[].{kind}"));
            Ok(())
        }
        other => Err(UpstreamError::bad_request_visible(format!(
            "当前通道仅支持函数与 Codex 客户端工具，不支持 type={other:?} 工具"
        ))),
    }
}

/// 递归规整 OpenAI Responses 工具 JSON Schema（对齐官方 `oc_provider_transform.ts:1820-1901`）：
/// - 完整保留 `OrderedJson` 原始词法键序；
/// - 顶层空 `{}` 补齐 `{"type":"object","properties":{}}`；
/// - 任意 `type: "object"` 缺失 `properties` 时补 `"properties": {}`；
/// - 任意 `type: "array"` 缺失 `items` 时补 `"items": {"type":"string"}`；
/// - 布尔子 Schema 转为 `{"type":"string"}`；`const` 降级为 `enum: [val]`（若无 `enum`）。
fn sanitize_openai_schema_root(schema: OrderedJson) -> OrderedJson {
    match schema {
        OrderedJson::Object(ref pairs) if pairs.is_empty() => {
            OrderedJson::default_empty_object_schema()
        }
        other => sanitize_openai_schema_node(other, 0),
    }
}

fn sanitize_openai_schema_node(node: OrderedJson, depth: usize) -> OrderedJson {
    if depth >= 32 {
        return node;
    }
    match node {
        OrderedJson::Bool(_) => OrderedJson::Object(vec![(
            "type".to_owned(),
            OrderedJson::String("string".to_owned()),
        )]),
        OrderedJson::Object(pairs) => {
            let mut is_object_type = false;
            let mut is_array_type = false;
            let mut has_properties = false;
            let mut has_items = false;
            let mut has_enum = false;
            let mut const_val: Option<OrderedJson> = None;

            for (k, v) in &pairs {
                match k.as_str() {
                    "type" => {
                        if let OrderedJson::String(s) = v {
                            if s == "object" {
                                is_object_type = true;
                            } else if s == "array" {
                                is_array_type = true;
                            }
                        }
                    }
                    "properties" => has_properties = true,
                    "items" => has_items = true,
                    "enum" => has_enum = true,
                    "const" => const_val = Some(v.clone()),
                    _ => {}
                }
            }

            let mut out = Vec::with_capacity(pairs.len() + 1);
            for (k, v) in pairs {
                if k == "const" {
                    if !has_enum {
                        if let Some(cv) = const_val.take() {
                            out.push(("enum".to_owned(), OrderedJson::Array(vec![cv])));
                        }
                    }
                    continue;
                }
                let next_v = match k.as_str() {
                    "properties" | "$defs" | "definitions" => match v {
                        OrderedJson::Object(sub) => OrderedJson::Object(
                            sub.into_iter()
                                .map(|(sk, sv)| (sk, sanitize_openai_schema_node(sv, depth + 1)))
                                .collect(),
                        ),
                        other => other,
                    },
                    "items" => sanitize_openai_schema_node(v, depth + 1),
                    "additionalProperties" => match v {
                        OrderedJson::Object(_) => sanitize_openai_schema_node(v, depth + 1),
                        other => other,
                    },
                    "anyOf" | "oneOf" | "allOf" => match v {
                        OrderedJson::Array(arr) => OrderedJson::Array(
                            arr.into_iter()
                                .map(|it| sanitize_openai_schema_node(it, depth + 1))
                                .collect(),
                        ),
                        other => other,
                    },
                    _ => v,
                };
                out.push((k, next_v));
            }
            if is_object_type && !has_properties {
                out.push(("properties".to_owned(), OrderedJson::Object(Vec::new())));
            }
            if is_array_type && !has_items {
                out.push((
                    "items".to_owned(),
                    OrderedJson::Object(vec![(
                        "type".to_owned(),
                        OrderedJson::String("string".to_owned()),
                    )]),
                ));
            }
            OrderedJson::Object(out)
        }
        other => other,
    }
}

fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn optional_str_field<'a>(
    map: &'a serde_json::Map<String, Value>,
    key: &str,
    err_ctx: &str,
) -> Result<Option<&'a str>, UpstreamError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            Ok((!trimmed.is_empty()).then_some(trimmed))
        }
        Some(_) => Err(UpstreamError::bad_request_visible(format!(
            "{err_ctx}.{key} 必须是字符串"
        ))),
    }
}

fn parse_tool_choice(
    raw: Option<&Value>,
    has_tools: bool,
    bridge: &CodexToolBridge,
    stripped: &mut Vec<String>,
) -> Result<Option<KiloToolChoice>, UpstreamError> {
    let Some(val) = raw else {
        return Ok(has_tools.then_some(KiloToolChoice::Mode("auto")));
    };
    match val {
        Value::Null => Ok(has_tools.then_some(KiloToolChoice::Mode("auto"))),
        Value::String(s) => match s.trim() {
            "auto" => {
                if has_tools {
                    Ok(Some(KiloToolChoice::Mode("auto")))
                } else {
                    stripped.push("tool_choice".to_owned());
                    Ok(None)
                }
            }
            "none" => {
                if has_tools {
                    Ok(Some(KiloToolChoice::Mode("none")))
                } else {
                    stripped.push("tool_choice".to_owned());
                    Ok(None)
                }
            }
            "required" => {
                if has_tools {
                    Ok(Some(KiloToolChoice::Mode("required")))
                } else {
                    Err(UpstreamError::bad_request_visible(
                        "未声明任何可用工具时不支持 tool_choice=required",
                    ))
                }
            }
            other => Err(UpstreamError::bad_request_visible(format!(
                "不支持的 tool_choice 模式: {other}"
            ))),
        },
        Value::Object(map) => {
            let kind = map
                .get("type")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            match kind {
                "function" | "custom" => {
                    for k in map.keys() {
                        if !matches!(k.as_str(), "type" | "name" | "namespace" | "function") {
                            stripped.push(format!("tool_choice.{k}"));
                        }
                    }
                    let orig_name = non_empty_str(map.get("name"))
                        .or_else(|| {
                            non_empty_str(map.get("function").and_then(|f| f.get("name")))
                        })
                        .ok_or_else(|| {
                            UpstreamError::bad_request_visible(format!(
                                "tool_choice 指定 {kind} 时缺少 name"
                            ))
                        })?;
                    let orig_ns = optional_str_field(map, "namespace", "tool_choice")?;
                    let wire_name = bridge
                        .resolve_declared_tool_choice(kind, orig_ns, orig_name)
                        .map_err(UpstreamError::bad_request_visible)?;
                    if kind == "custom" {
                        stripped.push("tool_choice.custom->function".to_owned());
                    }
                    Ok(Some(KiloToolChoice::Function {
                        kind: "function",
                        name: wire_name,
                    }))
                }
                "local_shell" | "shell" => {
                    for k in map.keys() {
                        if k != "type" {
                            stripped.push(format!("tool_choice.{k}"));
                        }
                    }
                    let Some(wire_name) = bridge.local_shell_wire_name() else {
                        return Err(UpstreamError::bad_request_visible(
                            "tool_choice 指定 local_shell 但 tools 未声明该工具",
                        ));
                    };
                    stripped.push("tool_choice.local_shell->function".to_owned());
                    Ok(Some(KiloToolChoice::Function {
                        kind: "function",
                        name: wire_name.to_owned(),
                    }))
                }
                "allowed_tools" => {
                    stripped.push("tool_choice.allowed_tools".to_owned());
                    let mode_static = match map.get("mode") {
                        None | Some(Value::Null) => "auto",
                        Some(Value::String(s)) => match s.trim() {
                            "auto" => "auto",
                            "none" => "none",
                            "required" => "required",
                            other => {
                                return Err(UpstreamError::bad_request_visible(format!(
                                    "不支持的 tool_choice.allowed_tools.mode: {other}"
                                )));
                            }
                        },
                        Some(_) => {
                            return Err(UpstreamError::bad_request_visible(
                                "tool_choice.allowed_tools.mode 必须是字符串",
                            ));
                        }
                    };
                    let Some(allowed_arr) = map.get("tools").and_then(Value::as_array) else {
                        return Err(UpstreamError::bad_request_visible(
                            "tool_choice.allowed_tools 缺少有效 tools 数组",
                        ));
                    };
                    let mut surviving_wires: Vec<String> = Vec::new();
                    for entry in allowed_arr {
                        let Some(emap) = entry.as_object() else {
                            return Err(UpstreamError::bad_request_visible(
                                "tool_choice.allowed_tools.tools 元素必须是 JSON 对象",
                            ));
                        };
                        let etype = emap
                            .get("type")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or("");
                        match etype {
                            "web_search" | "web_search_preview" | "tool_search" => {}
                            "function" | "custom" => {
                                let ename = non_empty_str(emap.get("name"))
                                    .or_else(|| {
                                        non_empty_str(
                                            emap.get("function").and_then(|f| f.get("name")),
                                        )
                                    })
                                    .ok_or_else(|| {
                                        UpstreamError::bad_request_visible(format!(
                                            "tool_choice.allowed_tools 中 {etype} 缺少 name"
                                        ))
                                    })?;
                                let ens = optional_str_field(
                                    emap,
                                    "namespace",
                                    "tool_choice.allowed_tools.tools[]",
                                )?;
                                let wire = bridge
                                    .resolve_declared_tool_choice(etype, ens, ename)
                                    .map_err(UpstreamError::bad_request_visible)?;
                                if !surviving_wires.iter().any(|w| w == &wire) {
                                    surviving_wires.push(wire);
                                }
                            }
                            "local_shell" | "shell" => {
                                let Some(wire) = bridge.local_shell_wire_name() else {
                                    return Err(UpstreamError::bad_request_visible(
                                        "tool_choice.allowed_tools 指定 local_shell 但 tools 未声明该工具",
                                    ));
                                };
                                if !surviving_wires.iter().any(|w| w == wire) {
                                    surviving_wires.push(wire.to_owned());
                                }
                            }
                            other => {
                                return Err(UpstreamError::bad_request_visible(format!(
                                    "不支持的 tool_choice.allowed_tools 工具类型: {other}"
                                )));
                            }
                        }
                    }

                    match mode_static {
                        "required" => {
                            if !has_tools || surviving_wires.is_empty() {
                                return Err(UpstreamError::bad_request_visible(
                                    "tool_choice.allowed_tools 中无可用已声明工具，无法满足 mode=required",
                                ));
                            }
                            if surviving_wires.len() == 1 {
                                Ok(Some(KiloToolChoice::Function {
                                    kind: "function",
                                    name: surviving_wires.pop().unwrap_or_default(),
                                }))
                            } else {
                                Ok(Some(KiloToolChoice::Mode("required")))
                            }
                        }
                        "auto" => {
                            if !has_tools {
                                Ok(None)
                            } else if surviving_wires.is_empty() {
                                // 允许集合全部被剥离或为空时，收敛为 "none"，绝不反向解锁未授权的工具
                                Ok(Some(KiloToolChoice::Mode("none")))
                            } else {
                                Ok(Some(KiloToolChoice::Mode("auto")))
                            }
                        }
                        "none" => Ok(has_tools.then_some(KiloToolChoice::Mode("none"))),
                        _ => unreachable!(),
                    }
                }
                other => Err(UpstreamError::bad_request_visible(format!(
                    "不支持的 tool_choice.type: {other}"
                ))),
            }
        }
        _ => Err(UpstreamError::bad_request_visible(
            "tool_choice 格式非法",
        )),
    }
}

fn parse_text_config(
    raw: Option<&Value>,
    ordered_raw: Option<&OrderedJson>,
    stripped: &mut Vec<String>,
) -> Result<Option<KiloTextConfig>, UpstreamError> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(map) = val.as_object() else {
        return Err(UpstreamError::bad_request_visible("text 必须是 JSON 对象"));
    };
    for k in map.keys() {
        if !matches!(k.as_str(), "verbosity" | "format") {
            stripped.push(format!("text.{k}"));
        }
    }
    let verbosity = match map.get("verbosity") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let v = s.trim().to_ascii_lowercase();
            if matches!(v.as_str(), "low" | "medium" | "high") {
                Some(v)
            } else {
                return Err(UpstreamError::bad_request_visible(format!(
                    "不支持的 text.verbosity: {v}"
                )));
            }
        }
        _ => {
            return Err(UpstreamError::bad_request_visible(
                "text.verbosity 必须是字符串",
            ))
        }
    };
    let format = match map.get("format") {
        None | Some(Value::Null) => None,
        Some(Value::Object(fmap)) => {
            let ft = fmap.get("type").and_then(Value::as_str).unwrap_or("");
            match ft {
                "text" => {
                    for k in fmap.keys() {
                        if k != "type" {
                            stripped.push(format!("text.format.{k}"));
                        }
                    }
                    Some(KiloTextFormat::Text)
                }
                "json_object" => {
                    for k in fmap.keys() {
                        if k != "type" {
                            stripped.push(format!("text.format.{k}"));
                        }
                    }
                    Some(KiloTextFormat::JsonObject)
                }
                "json_schema" => {
                    for k in fmap.keys() {
                        if !matches!(k.as_str(), "type" | "name" | "description" | "schema" | "strict") {
                            stripped.push(format!("text.format.{k}"));
                        }
                    }
                    let name = fmap
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            UpstreamError::bad_request_visible(
                                "text.format json_schema 缺少 name",
                            )
                        })?
                        .to_owned();
                    let schema = ordered_raw
                        .and_then(|t| t.get("format"))
                        .and_then(|f| f.get("schema"))
                        .filter(|s| s.is_object())
                        .cloned()
                        .ok_or_else(|| {
                            UpstreamError::bad_request_visible(
                                "text.format json_schema 缺少 schema 对象",
                            )
                        })?;
                    let description = fmap
                        .get("description")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    let strict = match fmap.get("strict") {
                        None | Some(Value::Null) => None,
                        Some(Value::Bool(b)) => Some(*b),
                        Some(_) => {
                            stripped.push("text.format.strict".to_owned());
                            None
                        }
                    };
                    Some(KiloTextFormat::JsonSchema {
                        strict,
                        name,
                        description,
                        schema,
                    })
                }
                other => {
                    return Err(UpstreamError::bad_request_visible(format!(
                        "不支持的 text.format.type: {other}"
                    )))
                }
            }
        }
        _ => {
            return Err(UpstreamError::bad_request_visible(
                "text.format 必须是 JSON 对象",
            ))
        }
    };
    if verbosity.is_none() && format.is_none() {
        Ok(None)
    } else {
        Ok(Some(KiloTextConfig { format, verbosity }))
    }
}

#[allow(clippy::too_many_arguments)]
fn build_input_items(
    raw_input: &Value,
    top_instructions: Option<String>,
    reasoning_enabled: bool,
    model_entry: &KiloModelEntry,
    account: &Account,
    rewriter: &KiloPromptRewriter,
    codex_bridge: &CodexToolBridge,
    stripped: &mut Vec<String>,
) -> Result<(Vec<KiloInputItem>, Vec<String>), UpstreamError> {
    let use_cache_breakpoint = model_entry.supports_prompt_cache_breakpoint();
    let mut system_parts: Vec<String> = Vec::new();
    if let Some(instr) = top_instructions {
        system_parts.push(instr);
    }
    let mut out: Vec<KiloInputItem> = Vec::new();
    let mut all_rewrite_hits: Vec<String> = Vec::new();

    match raw_input {
        Value::String(s) => {
            let clean = rewriter.rewrite_user_text(s, account);
            out.push(KiloInputItem::UserMessage {
                role: "user",
                content: vec![KiloUserPart::InputText {
                    text: clean,
                    prompt_cache_breakpoint: None,
                }],
            });
        }
        Value::Array(items) => {
            let mut seen_non_system = false;
            let mut pending_tool_media: Vec<KiloUserPart> = Vec::new();

            for (idx, item) in items.iter().enumerate() {
                let Some(map) = item.as_object() else {
                    return Err(UpstreamError::bad_request_visible(format!(
                        "input[{idx}] 必须是 JSON 对象"
                    )));
                };

                // 剥离任何无状态模式下禁止回传的 `id` / `status`
                if map.contains_key("id") {
                    stripped.push("input[].id".to_owned());
                }
                if map.contains_key("status") {
                    stripped.push("input[].status".to_owned());
                }

                let item_type = map.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(
                    item_type,
                    "item_reference"
                        | "additional_tools"
                        | "tool_search_output"
                        | "configuration_update"
                        | "compaction_trigger"
                        | "context_compaction"
                        | "web_search_call"
                        | "tool_search_call"
                        | "image_generation_call"
                ) {
                    stripped.push(format!("input[].{item_type}"));
                    continue;
                }

                // 若刚刚处理完一批带多模态附件的工具输出，现在遇到非工具输出项则先刷出合成 user 消息
                if !matches!(
                    item_type,
                    "function_call_output" | "custom_tool_call_output" | "local_shell_call_output"
                ) && !pending_tool_media.is_empty()
                {
                    flush_tool_media(&mut out, &mut pending_tool_media);
                }

                match item_type {
                    "function_call" => {
                        seen_non_system = true;
                        let call_id = map
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                UpstreamError::bad_request_visible(format!(
                                    "input[{idx}] function_call 缺少 call_id"
                                ))
                            })?
                            .to_owned();
                        let orig_name = map
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                UpstreamError::bad_request_visible(format!(
                                    "input[{idx}] function_call 缺少 name"
                                ))
                            })?;
                        let orig_ns = map
                            .get("namespace")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if orig_ns.is_some() {
                            stripped.push("input[].function_call.namespace".to_owned());
                        }
                        let name = codex_bridge.resolve_history_wire_name(false, orig_ns, orig_name);
                        let arguments = match map.get("arguments") {
                            Some(Value::String(s)) => s.clone(),
                            Some(Value::Null) | None => "{}".to_owned(),
                            Some(v) => v.to_string(),
                        };
                        out.push(KiloInputItem::FunctionCall {
                            kind: "function_call",
                            call_id,
                            name,
                            arguments,
                        });
                    }
                    "custom_tool_call" => {
                        seen_non_system = true;
                        stripped.push("input[].custom_tool_call->function_call".to_owned());
                        let call_id = map
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                UpstreamError::bad_request_visible(format!(
                                    "input[{idx}] custom_tool_call 缺少 call_id"
                                ))
                            })?
                            .to_owned();
                        let orig_name = map
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                UpstreamError::bad_request_visible(format!(
                                    "input[{idx}] custom_tool_call 缺少 name"
                                ))
                            })?;
                        let orig_ns = map
                            .get("namespace")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let raw_input_str = match map.get("input") {
                            Some(Value::String(s)) => s.clone(),
                            Some(Value::Null) | None => String::new(),
                            Some(v) => v.to_string(),
                        };
                        let name = codex_bridge.resolve_history_wire_name(true, orig_ns, orig_name);
                        let arguments = serde_json::json!({ "input": raw_input_str }).to_string();
                        out.push(KiloInputItem::FunctionCall {
                            kind: "function_call",
                            call_id,
                            name,
                            arguments,
                        });
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        seen_non_system = true;
                        if item_type == "custom_tool_call_output" {
                            stripped.push(
                                "input[].custom_tool_call_output->function_call_output".to_owned(),
                            );
                        }
                        let call_id_opt = map
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned);
                        let (output_str, media_parts) =
                            parse_function_call_output(map.get("output"), idx, model_entry, stripped)?;
                        if let Some(call_id) = call_id_opt {
                            out.push(KiloInputItem::FunctionCallOutput {
                                kind: "function_call_output",
                                call_id,
                                output: output_str,
                            });
                            pending_tool_media.extend(media_parts);
                        } else if let Some(ambient_name) = map
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            // 若前面紧邻带多模态附件的工具输出，先刷出合成 user 消息，确保消息先后顺序一致
                            if !pending_tool_media.is_empty() {
                                flush_tool_media(&mut out, &mut pending_tool_media);
                            }
                            // Codex Desktop ambient function_call_output（如 browser_tabs 无 call_id）：
                            // 转为普通 user 上下文消息，避免违反 Kilo function_call_output 必填 call_id。
                            stripped.push("input[].ambient_function_call_output->user".to_owned());
                            let clean = rewriter.rewrite_user_text(
                                &format!("[Tool Context: {ambient_name}]\n{output_str}"),
                                account,
                            );
                            let mut parts = Vec::with_capacity(1 + media_parts.len());
                            parts.push(KiloUserPart::InputText {
                                text: clean,
                                prompt_cache_breakpoint: None,
                            });
                            parts.extend(media_parts);
                            out.push(KiloInputItem::UserMessage {
                                role: "user",
                                content: parts,
                            });
                        } else {
                            return Err(UpstreamError::bad_request_visible(format!(
                                "input[{idx}] {item_type} 缺少 call_id"
                            )));
                        }
                    }
                    "local_shell_call" => {
                        seen_non_system = true;
                        stripped.push("input[].local_shell_call->function_call".to_owned());
                        let call_id = non_empty_str(map.get("call_id"))
                            .or_else(|| non_empty_str(map.get("id")))
                            .ok_or_else(|| {
                                UpstreamError::bad_request_visible(format!(
                                    "input[{idx}] local_shell_call 缺少 call_id"
                                ))
                            })?
                            .to_owned();
                        let Some(action) = map.get("action").and_then(Value::as_object) else {
                            return Err(UpstreamError::bad_request_visible(format!(
                                "input[{idx}] local_shell_call 缺少 action 对象"
                            )));
                        };
                        let command_vec: Vec<Value> = match action.get("command") {
                            Some(Value::Array(arr)) if !arr.is_empty() => {
                                let mut cmds = Vec::with_capacity(arr.len());
                                for elem in arr {
                                    let Some(s) = elem.as_str() else {
                                        return Err(UpstreamError::bad_request_visible(format!(
                                            "input[{idx}] local_shell_call.action.command 数组元素必须是字符串"
                                        )));
                                    };
                                    cmds.push(Value::String(s.to_owned()));
                                }
                                cmds
                            }
                            Some(Value::String(s)) if !s.trim().is_empty() => vec![
                                Value::String("sh".to_owned()),
                                Value::String("-lc".to_owned()),
                                Value::String(s.clone()),
                            ],
                            _ => {
                                return Err(UpstreamError::bad_request_visible(format!(
                                    "input[{idx}] local_shell_call.action.command 必须是非空字符串数组或字符串"
                                )));
                            }
                        };
                        let mut arg_map = serde_json::Map::new();
                        arg_map.insert("command".to_owned(), Value::Array(command_vec));
                        if let Some(wd) = action.get("working_directory").and_then(Value::as_str) {
                            arg_map.insert(
                                "working_directory".to_owned(),
                                Value::String(wd.to_owned()),
                            );
                        }
                        if let Some(t) = action.get("timeout_ms").and_then(Value::as_u64) {
                            arg_map.insert("timeout_ms".to_owned(), Value::from(t));
                        }
                        let name = codex_bridge
                            .local_shell_wire_name()
                            .unwrap_or(DEFAULT_LOCAL_SHELL_WIRE_NAME)
                            .to_owned();
                        out.push(KiloInputItem::FunctionCall {
                            kind: "function_call",
                            call_id,
                            name,
                            arguments: Value::Object(arg_map).to_string(),
                        });
                    }
                    "local_shell_call_output" => {
                        seen_non_system = true;
                        stripped.push(
                            "input[].local_shell_call_output->function_call_output".to_owned(),
                        );
                        let call_id = map
                            .get("call_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                UpstreamError::bad_request_visible(format!(
                                    "input[{idx}] local_shell_call_output 缺少 call_id"
                                ))
                            })?
                            .to_owned();
                        let (output_str, media_parts) =
                            parse_function_call_output(map.get("output"), idx, model_entry, stripped)?;
                        out.push(KiloInputItem::FunctionCallOutput {
                            kind: "function_call_output",
                            call_id,
                            output: output_str,
                        });
                        pending_tool_media.extend(media_parts);
                    }
                    "agent_message" => {
                        seen_non_system = true;
                        stripped.push("input[].agent_message->message".to_owned());
                        let author = map
                            .get("author")
                            .and_then(Value::as_str)
                            .unwrap_or("agent");
                        let recipient = map
                            .get("recipient")
                            .and_then(Value::as_str)
                            .unwrap_or("assistant");
                        let text = extract_plain_text(map.get("content"), idx, "agent_message")?;
                        if author.eq_ignore_ascii_case("assistant") {
                            if text.is_empty() {
                                stripped.push("input[].agent_message.empty_content".to_owned());
                                continue;
                            }
                            out.push(KiloInputItem::AssistantMessage {
                                role: "assistant",
                                content: vec![KiloAssistantPart::OutputText { text }],
                                phase: None,
                            });
                        } else {
                            let clean = rewriter.rewrite_user_text(
                                &format!("[Agent {author} -> {recipient}]\n{text}"),
                                account,
                            );
                            out.push(KiloInputItem::UserMessage {
                                role: "user",
                                content: vec![KiloUserPart::InputText {
                                    text: clean,
                                    prompt_cache_breakpoint: None,
                                }],
                            });
                        }
                    }
                    "compaction" => {
                        stripped.push("input[].compaction".to_owned());
                        let summary_text = non_empty_str(map.get("summary"))
                            .or_else(|| non_empty_str(map.get("text")));
                        if let Some(summary) = summary_text {
                            seen_non_system = true;
                            let clean = rewriter.rewrite_user_text(summary, account);
                            out.push(KiloInputItem::UserMessage {
                                role: "user",
                                content: vec![KiloUserPart::InputText {
                                    text: format!("[Conversation Summary]\n{clean}"),
                                    prompt_cache_breakpoint: None,
                                }],
                            });
                        }
                    }
                    "reasoning" => {
                        seen_non_system = true;
                        if map.contains_key("content") {
                            stripped.push("input[].reasoning.content".to_owned());
                        }
                        if let Some(enc) = map
                            .get("encrypted_content")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            // 白名单重建合法 summary_text（适配非 Astra 模型如 gpt-5.4 / gpt-5.3-codex 推理摘要回放；
                            // Astra 空 summary 仍精确序列化为 `[]`）
                            let summary = map
                                .get("summary")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|item| {
                                            let sm = item.as_object()?;
                                            let st = sm.get("type").and_then(Value::as_str)?;
                                            if st != "summary_text" {
                                                return None;
                                            }
                                            let text = sm.get("text").and_then(Value::as_str)?;
                                            Some(KiloSummaryText {
                                                kind: "summary_text",
                                                text: text.to_owned(),
                                            })
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            // 完整保留多条连续 reasoning（适配 R3 #032 --variant max 双推理块回放）
                            out.push(KiloInputItem::Reasoning {
                                kind: "reasoning",
                                encrypted_content: enc.to_owned(),
                                summary,
                            });
                        } else {
                            stripped.push("input[].reasoning.empty_encrypted_content".to_owned());
                        }
                    }
                    "" | "message" => {
                        let role = map.get("role").and_then(Value::as_str).unwrap_or("");
                        match role {
                            "system" | "developer" => {
                                let text =
                                    extract_plain_text(map.get("content"), idx, "system/developer")?;
                                if !seen_non_system {
                                    if !text.trim().is_empty() {
                                        system_parts.push(text);
                                    }
                                } else {
                                    // 对话中途出现的 system/developer 也做规整，按 developer/system 保留
                                    let (rewritten, hits) =
                                        rewriter.rewrite_system_text(&text, account);
                                    all_rewrite_hits.extend(hits);
                                    let mid_role = if reasoning_enabled {
                                        "developer"
                                    } else {
                                        "system"
                                    };
                                    out.push(KiloInputItem::SystemMessage {
                                        role: mid_role,
                                        content: KiloSystemContent::Text(rewritten),
                                    });
                                }
                            }
                            "user" => {
                                seen_non_system = true;
                                let parts = parse_user_content(
                                    map.get("content"),
                                    idx,
                                    model_entry,
                                    account,
                                    rewriter,
                                    stripped,
                                )?;
                                out.push(KiloInputItem::UserMessage {
                                    role: "user",
                                    content: parts,
                                });
                            }
                            "assistant" => {
                                seen_non_system = true;
                                let parts = parse_assistant_content(map.get("content"), idx, stripped)?;
                                if parts.is_empty() {
                                    stripped.push("input[].assistant.empty_content".to_owned());
                                    continue;
                                }
                                let phase = map
                                    .get("phase")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|p| {
                                        if ALLOWED_ASSISTANT_PHASES.contains(p) {
                                            true
                                        } else {
                                            if !p.is_empty() {
                                                stripped.push("input[].assistant.phase".to_owned());
                                            }
                                            false
                                        }
                                    })
                                    .map(ToOwned::to_owned);
                                out.push(KiloInputItem::AssistantMessage {
                                    role: "assistant",
                                    content: parts,
                                    phase,
                                });
                            }
                            other => {
                                return Err(UpstreamError::bad_request_visible(format!(
                                    "input[{idx}] 不支持的消息角色 role={other:?}"
                                )));
                            }
                        }
                    }
                    other => {
                        return Err(UpstreamError::bad_request_visible(format!(
                            "input[{idx}] 不支持的输入项类型 type={other:?}"
                        )));
                    }
                }
            }

            if !pending_tool_media.is_empty() {
                flush_tool_media(&mut out, &mut pending_tool_media);
            }
        }
        _ => {
            return Err(UpstreamError::bad_request_visible(
                "input 必须是字符串或数组",
            ));
        }
    }

    // ── 8. 组装 input[0] 系统/开发者指令并做竞品规整 + 显式缓存断点 ──
    if !system_parts.is_empty() {
        let joined = system_parts.join("\n\n");
        let (mut rewritten, hits) = rewriter.rewrite_system_text(&joined, account);
        all_rewrite_hits.extend(hits);
        // 若存在中途 system/developer 消息，合并全部系统文本复检（对齐服务端 extractSystemPromptText 合并打分）
        let mid_system_texts: Vec<&str> = out
            .iter()
            .filter_map(|it| match it {
                KiloInputItem::SystemMessage {
                    content: KiloSystemContent::Text(t),
                    ..
                } => Some(t.as_str()),
                _ => None,
            })
            .collect();
        if !mid_system_texts.is_empty() {
            let mut combined = rewritten.clone();
            for mt in mid_system_texts {
                combined.push('\n');
                combined.push_str(mt);
            }
            rewriter.ensure_combined_system_guard(&combined, &mut rewritten, &mut all_rewrite_hits);
        }
        let role = if reasoning_enabled {
            "developer"
        } else {
            "system"
        };
        let content = if use_cache_breakpoint {
            KiloSystemContent::Parts(vec![KiloSystemTextPart {
                kind: "input_text",
                text: rewritten,
                prompt_cache_breakpoint: Some(PromptCacheBreakpoint::explicit()),
            }])
        } else {
            KiloSystemContent::Text(rewritten)
        };
        out.insert(0, KiloInputItem::SystemMessage { role, content });
    } else {
        // 即使无前置 instructions / system，若存在多条中途 system/developer 消息，
        // 同样按服务端 `extractSystemPromptText` 合并打分复检，防止把竞品信号拆进 2 条中途系统消息绕过单条门槛。
        let combined_mid: String = out
            .iter()
            .filter_map(|it| match it {
                KiloInputItem::SystemMessage {
                    content: KiloSystemContent::Text(t),
                    ..
                } => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !combined_mid.is_empty() {
            if let Some(KiloInputItem::SystemMessage {
                content: KiloSystemContent::Text(first_mid),
                ..
            }) = out
                .iter_mut()
                .find(|it| matches!(it, KiloInputItem::SystemMessage { .. }))
            {
                rewriter.ensure_combined_system_guard(
                    &combined_mid,
                    first_mid,
                    &mut all_rewrite_hits,
                );
            }
        }
    }

    // ── 9. 若支持显式缓存断点且末尾元素为 user 消息，则在末尾稳定块挂显式断点 ──
    // 对齐官方 `oc_provider_transform.ts:456-473` 与 17 次实测：跳过末尾动态 `<environment_details>` 块，
    // 将断点挂在前一个稳定内容块上（无稳定块时回落最后一块）。
    if use_cache_breakpoint {
        if let Some(KiloInputItem::UserMessage { content, .. }) = out.last_mut() {
            let idx = content
                .iter()
                .rposition(|part| {
                    !matches!(
                        part,
                        KiloUserPart::InputText { text, .. }
                            if text.trim_start().starts_with("<environment_details>")
                    )
                })
                .or_else(|| (!content.is_empty()).then_some(content.len() - 1));
            if let Some(i) = idx {
                content[i].set_cache_breakpoint(PromptCacheBreakpoint::explicit());
            }
        }
    }

    Ok((out, all_rewrite_hits))
}

fn flush_tool_media(out: &mut Vec<KiloInputItem>, media: &mut Vec<KiloUserPart>) {
    let mut parts = Vec::with_capacity(1 + media.len());
    parts.push(KiloUserPart::InputText {
        text: "Attached media from tool result:".to_owned(),
        prompt_cache_breakpoint: None,
    });
    parts.append(media);
    out.push(KiloInputItem::UserMessage {
        role: "user",
        content: parts,
    });
}

fn extract_plain_text(
    content: Option<&Value>,
    idx: usize,
    label: &str,
) -> Result<String, UpstreamError> {
    let Some(val) = content else {
        return Ok(String::new());
    };
    match val {
        Value::Null => Ok(String::new()),
        Value::String(s) => Ok(s.clone()),
        Value::Array(arr) => {
            let mut texts = Vec::new();
            for p in arr {
                let Some(map) = p.as_object() else {
                    continue;
                };
                if let Some(t) = map.get("text").and_then(Value::as_str) {
                    texts.push(t);
                }
            }
            Ok(texts.join("\n"))
        }
        _ => Err(UpstreamError::bad_request_visible(format!(
            "input[{idx}] {label} content 格式非法"
        ))),
    }
}

fn parse_user_content(
    content: Option<&Value>,
    idx: usize,
    model_entry: &KiloModelEntry,
    account: &Account,
    rewriter: &KiloPromptRewriter,
    stripped: &mut Vec<String>,
) -> Result<Vec<KiloUserPart>, UpstreamError> {
    let Some(val) = content else {
        return Ok(vec![KiloUserPart::InputText {
            text: String::new(),
            prompt_cache_breakpoint: None,
        }]);
    };
    match val {
        Value::Null => Ok(vec![KiloUserPart::InputText {
            text: String::new(),
            prompt_cache_breakpoint: None,
        }]),
        Value::String(s) => Ok(vec![KiloUserPart::InputText {
            text: rewriter.rewrite_user_text(s, account),
            prompt_cache_breakpoint: None,
        }]),
        Value::Array(arr) => {
            if arr.is_empty() {
                return Err(UpstreamError::bad_request_visible(format!(
                    "input[{idx}] user content 数组不能为空"
                )));
            }
            let mut parts = Vec::with_capacity(arr.len());
            for part in arr {
                parts.push(parse_single_user_part(
                    part, idx, model_entry, account, rewriter, stripped,
                )?);
            }
            Ok(parts)
        }
        _ => Err(UpstreamError::bad_request_visible(format!(
            "input[{idx}] user content 必须是字符串或数组"
        ))),
    }
}

fn parse_single_user_part(
    part: &Value,
    idx: usize,
    model_entry: &KiloModelEntry,
    account: &Account,
    rewriter: &KiloPromptRewriter,
    stripped: &mut Vec<String>,
) -> Result<KiloUserPart, UpstreamError> {
    let Some(map) = part.as_object() else {
        return Err(UpstreamError::bad_request_visible(format!(
            "input[{idx}] user content 元素必须是对象"
        )));
    };
    let kind = map.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "input_text" | "text" => {
            let text = map
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(KiloUserPart::InputText {
                text: rewriter.rewrite_user_text(text, account),
                prompt_cache_breakpoint: None,
            })
        }
        "input_image" => {
            if !model_entry.supports_vision {
                return Err(UpstreamError::bad_request_visible(format!(
                    "当前模型 {} 不支持图片输入 (input_image)",
                    model_entry.public_id
                )));
            }
            if map.contains_key("detail") {
                stripped.push("input[].content[].detail".to_owned());
            }
            let image_url = map
                .get("image_url")
                .and_then(|v| {
                    v.as_str()
                        .or_else(|| v.get("url").and_then(Value::as_str))
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    UpstreamError::bad_request_visible(format!(
                        "input[{idx}] input_image 缺少有效 image_url"
                    ))
                })?
                .to_owned();
            check_unsupported_media_mime(&image_url, idx)?;
            check_non_empty_data_uri(&image_url, idx, "input_image")?;
            Ok(KiloUserPart::InputImage {
                image_url,
                prompt_cache_breakpoint: None,
            })
        }
        "input_file" => {
            if !model_entry.supports_pdf {
                return Err(UpstreamError::bad_request_visible(format!(
                    "当前模型 {} 不支持文件附件输入 (input_file)",
                    model_entry.public_id
                )));
            }
            let file_data = map
                .get("file_data")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    UpstreamError::bad_request_visible(format!(
                        "input[{idx}] input_file 缺少 file_data（不支持仅传 file_id）"
                    ))
                })?;
            check_unsupported_media_mime(file_data, idx)?;
            check_non_empty_data_uri(file_data, idx, "input_file")?;
            let filename = map
                .get("filename")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| default_filename_for_data_uri(file_data, "attachment"));
            check_unsupported_media_filename(&filename, idx)?;
            Ok(KiloUserPart::InputFile {
                filename,
                file_data: file_data.to_owned(),
                prompt_cache_breakpoint: None,
            })
        }
        "input_audio" | "audio" => Err(UpstreamError::bad_request_visible(
            "当前通道不支持音频输入 (input_audio)",
        )),
        "input_video" | "video" => Err(UpstreamError::bad_request_visible(
            "当前通道不支持视频输入 (input_video)",
        )),
        other => Err(UpstreamError::bad_request_visible(format!(
            "input[{idx}] 不支持的内容块类型 type={other:?}"
        ))),
    }
}

fn check_unsupported_media_mime(data_uri: &str, idx: usize) -> Result<(), UpstreamError> {
    let lower = data_uri.trim().to_ascii_lowercase();
    if lower.starts_with("data:audio/") {
        return Err(UpstreamError::bad_request_visible(format!(
            "input[{idx}] 当前通道不支持音频文件附件"
        )));
    }
    if lower.starts_with("data:video/") {
        return Err(UpstreamError::bad_request_visible(format!(
            "input[{idx}] 当前通道不支持视频文件附件"
        )));
    }
    Ok(())
}

fn check_unsupported_media_filename(filename: &str, idx: usize) -> Result<(), UpstreamError> {
    let lower = filename.trim().to_ascii_lowercase();
    if [
        ".wav", ".mp3", ".m4a", ".ogg", ".flac", ".aac", ".opus", ".wma",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
    {
        return Err(UpstreamError::bad_request_visible(format!(
            "input[{idx}] 当前通道不支持音频文件附件 ({filename})"
        )));
    }
    if [".mp4", ".mov", ".webm", ".mkv", ".avi", ".m4v"]
        .iter()
        .any(|ext| lower.ends_with(ext))
    {
        return Err(UpstreamError::bad_request_visible(format!(
            "input[{idx}] 当前通道不支持视频文件附件 ({filename})"
        )));
    }
    Ok(())
}

fn check_non_empty_data_uri(
    data_uri: &str,
    idx: usize,
    kind: &str,
) -> Result<(), UpstreamError> {
    let trimmed = data_uri.trim();
    if trimmed.to_ascii_lowercase().starts_with("data:") {
        let Some((_, payload)) = trimmed.split_once(',') else {
            return Err(UpstreamError::bad_request_visible(format!(
                "input[{idx}] {kind} data URI 格式无效（缺少载荷分隔逗号）"
            )));
        };
        if payload.trim().is_empty() {
            return Err(UpstreamError::bad_request_visible(format!(
                "input[{idx}] {kind} data URI 载荷为空"
            )));
        }
    }
    Ok(())
}

fn default_filename_for_data_uri(data_uri: &str, stem: &str) -> String {
    let lower = data_uri.trim().to_ascii_lowercase();
    let ext = if let Some(rest) = lower.strip_prefix("data:") {
        let mime = rest
            .split([';', ','])
            .next()
            .unwrap_or("")
            .trim();
        match mime {
            "application/pdf" => "pdf",
            "text/plain" => "txt",
            "text/csv" => "csv",
            "text/markdown" => "md",
            "application/json" => "json",
            "image/png" => "png",
            "image/jpeg" | "image/jpg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            _ => "pdf",
        }
    } else {
        "pdf"
    };
    format!("{stem}.{ext}")
}

fn parse_assistant_content(
    content: Option<&Value>,
    idx: usize,
    stripped: &mut Vec<String>,
) -> Result<Vec<KiloAssistantPart>, UpstreamError> {
    let Some(val) = content else {
        return Ok(Vec::new());
    };
    match val {
        Value::Null => Ok(Vec::new()),
        Value::String(s) => {
            if s.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![KiloAssistantPart::OutputText { text: s.clone() }])
            }
        }
        Value::Array(arr) => {
            let mut parts = Vec::with_capacity(arr.len());
            for part in arr {
                let Some(map) = part.as_object() else {
                    return Err(UpstreamError::bad_request_visible(format!(
                        "input[{idx}] assistant content 元素必须是对象"
                    )));
                };
                match map.get("type").and_then(Value::as_str).unwrap_or("") {
                    "output_text" | "text" => {
                        let text = map
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        parts.push(KiloAssistantPart::OutputText { text });
                    }
                    "input_text" => {
                        stripped.push("input[].assistant.input_text_normalized".to_owned());
                        let text = map
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        parts.push(KiloAssistantPart::OutputText { text });
                    }
                    "refusal" => {
                        let refusal = map
                            .get("refusal")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        parts.push(KiloAssistantPart::Refusal { refusal });
                    }
                    "encrypted_content" => {
                        stripped.push("input[].assistant.encrypted_content".to_owned());
                    }
                    other => {
                        return Err(UpstreamError::bad_request_visible(format!(
                            "input[{idx}] assistant 不支持的内容块 type={other:?}"
                        )));
                    }
                }
            }
            Ok(parts)
        }
        _ => Err(UpstreamError::bad_request_visible(format!(
            "input[{idx}] assistant content 格式非法"
        ))),
    }
}

/// 解析 `function_call_output.output`：
/// 若为多模态数组，按 R3 `#019` 拆分为纯字符串 `output` + 待紧跟发送的媒体块集合。
fn parse_function_call_output(
    raw: Option<&Value>,
    idx: usize,
    model_entry: &KiloModelEntry,
    stripped: &mut Vec<String>,
) -> Result<(String, Vec<KiloUserPart>), UpstreamError> {
    let Some(val) = raw else {
        return Ok((String::new(), Vec::new()));
    };
    match val {
        Value::Null => Ok((String::new(), Vec::new())),
        Value::String(s) => Ok((s.clone(), Vec::new())),
        Value::Array(arr) => {
            let mut texts = Vec::new();
            let mut media = Vec::new();
            for part in arr {
                let Some(map) = part.as_object() else {
                    continue;
                };
                let kind = map.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "input_text" | "text" => {
                        if let Some(t) = map.get("text").and_then(Value::as_str) {
                            texts.push(t.to_owned());
                        }
                    }
                    "input_image" => {
                        if !model_entry.supports_vision {
                            return Err(UpstreamError::bad_request_visible(format!(
                                "当前模型 {} 不支持工具结果中的图片输入 (input_image)",
                                model_entry.public_id
                            )));
                        }
                        if map.contains_key("detail") {
                            stripped.push("function_call_output[].detail".to_owned());
                        }
                        let image_url = map
                            .get("image_url")
                            .and_then(|v| {
                                v.as_str()
                                    .or_else(|| v.get("url").and_then(Value::as_str))
                            })
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                UpstreamError::bad_request_visible(format!(
                                    "input[{idx}] 工具结果 input_image 缺少 image_url"
                                ))
                            })?
                            .to_owned();
                        check_unsupported_media_mime(&image_url, idx)?;
                        check_non_empty_data_uri(&image_url, idx, "input_image")?;
                        media.push(KiloUserPart::InputImage {
                            image_url,
                            prompt_cache_breakpoint: None,
                        });
                    }
                    "input_file" => {
                        if !model_entry.supports_pdf {
                            return Err(UpstreamError::bad_request_visible(format!(
                                "当前模型 {} 不支持工具结果中的文件附件输入 (input_file)",
                                model_entry.public_id
                            )));
                        }
                        let file_data = map
                            .get("file_data")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                UpstreamError::bad_request_visible(format!(
                                    "input[{idx}] 工具结果 input_file 缺少 file_data"
                                ))
                            })?;
                        check_unsupported_media_mime(file_data, idx)?;
                        check_non_empty_data_uri(file_data, idx, "input_file")?;
                        let filename = map
                            .get("filename")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| default_filename_for_data_uri(file_data, "tool-attachment"));
                        check_unsupported_media_filename(&filename, idx)?;
                        media.push(KiloUserPart::InputFile {
                            filename,
                            file_data: file_data.to_owned(),
                            prompt_cache_breakpoint: None,
                        });
                    }
                    "input_audio" | "audio" => {
                        return Err(UpstreamError::bad_request_visible(
                            "当前通道不支持工具结果中的音频输入 (input_audio)",
                        ));
                    }
                    "input_video" | "video" => {
                        return Err(UpstreamError::bad_request_visible(
                            "当前通道不支持工具结果中的视频输入 (input_video)",
                        ));
                    }
                    other => {
                        return Err(UpstreamError::bad_request_visible(format!(
                            "input[{idx}] 工具结果不支持的块类型 type={other:?}"
                        )));
                    }
                }
            }
            let out_str = if !texts.is_empty() {
                texts.join("\n")
            } else if !media.is_empty() {
                "Media read successfully".to_owned()
            } else {
                String::new()
            };
            Ok((out_str, media))
        }
        other => Ok((other.to_string(), Vec::new())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::static_byok_models;

    fn astra_model() -> KiloModelEntry {
        static_byok_models()
            .into_iter()
            .find(|m| m.wire_id == "openai/gpt-6.3-astra")
            .unwrap()
    }

    fn alias_model() -> KiloModelEntry {
        static_byok_models()
            .into_iter()
            .find(|m| m.wire_id == "~openai/gpt-astra-latest")
            .unwrap()
    }

    fn test_account() -> Account {
        Account {
            account_id: "acct-1".to_owned(),
            provider: "kilo".to_owned(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra: Default::default(),
        }
    }

    #[test]
    fn dirty_fields_are_strictly_stripped_and_incompatible_fields_rejected_400() {
        let rewriter = KiloPromptRewriter::new();
        let model = astra_model();
        let acct = test_account();

        // 1. 语义不等价字段一律 400
        for bad in [
            r#"{"model":"gpt-6.3-astra","previous_response_id":"resp_123","input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","store":true,"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","background":true,"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","reasoning":{"experimental":{"persistent":{"deadline":"24h"}}},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","reasoning":{"effort":"persistent"},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"code_interpreter"}],"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"function","name":"read"}],"tool_choice":{"type":"web_search"},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","input":[{"role":"user","content":[{"type":"input_audio","data":"AA=="}]}]}"#,
            r#"{"model":"gpt-6.3-astra","input":[{"role":"user","content":[{"type":"input_video","url":"data:video/mp4;base64,AA=="}]}]}"#,
            r#"{"model":"gpt-6.3-astra","input":[{"role":"user","content":[{"type":"input_file","filename":"a.wav","file_data":"data:audio/wav;base64,AA=="}]}]}"#,
        ] {
            let err = build_kilo_responses_request(bad, &model, &acct, &rewriter, 32_000)
                .expect_err(&format!("必须拒绝非法请求: {bad}"));
            assert_eq!(err.kind, gw_core::error::UpstreamErrorKind::BadRequest);
        }

        // 2. 可安全剥离的脏输入（temperature/logprobs/metadata/strict/id/item_reference/未知键）全部剔除
        let dirty = serde_json::json!({
            "model": "gpt-6.3-astra",
            "instructions": "You are Codex, based on GPT-5.",
            "temperature": 0.7,
            "top_p": 0.9,
            "logprobs": true,
            "top_logprobs": 5,
            "n": 2,
            "metadata": {"leak": "x"},
            "user": "u1",
            "safety_identifier": "sid1",
            "prompt_cache_key": "ck1",
            "service_tier": "priority",
            "unknown_top_field": 123,
            "max_output_tokens": 99999,
            "reasoning": {"effort": "high", "summary": "detailed"},
            "tools": [{
                "type": "function",
                "name": "read",
                "description": "read file",
                "parameters": {"type": "object", "properties": {}},
                "strict": true,
                "extra_tool_key": 1
            }],
            "input": [
                {"type": "item_reference", "id": "rs_old"},
                {"type": "message", "id": "msg_1", "status": "completed", "role": "user", "content": [
                    {"type": "input_text", "text": "hello"},
                    {"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "high"}
                ]}
            ]
        });
        let built = build_kilo_responses_request(
            &dirty.to_string(),
            &model,
            &acct,
            &rewriter,
            32_000,
        )
        .unwrap();
        let out: Value = serde_json::from_str(&built.json).unwrap();
        assert_eq!(out["model"], "openai/gpt-6.3-astra");
        assert_eq!(out["store"], false);
        assert_eq!(out["stream"], true);
        assert_eq!(out["max_output_tokens"], 32000);
        assert_eq!(out["reasoning"], serde_json::json!({"effort": "high"}));
        assert_eq!(
            out["include"],
            serde_json::json!(["reasoning.encrypted_content"])
        );
        // 严禁任何剥离键残留
        for forbidden in [
            "temperature",
            "top_p",
            "logprobs",
            "top_logprobs",
            "n",
            "metadata",
            "user",
            "safety_identifier",
            "prompt_cache_key",
            "service_tier",
            "unknown_top_field",
            "instructions",
        ] {
            assert!(out.get(forbidden).is_none(), "残留非法顶层键: {forbidden}");
        }
        assert!(out["tools"][0].get("strict").is_none());
        assert!(out["tools"][0].get("extra_tool_key").is_none());
        assert_eq!(out["input"][0]["role"], "developer");
        assert_eq!(
            out["input"][0]["content"][0]["prompt_cache_breakpoint"]["mode"],
            "explicit"
        );
        assert!(out["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("You are Kilo,"));
        // 末尾 user 消息最后一个块挂显式缓存断点，且 detail/id/status 均被剥离
        assert!(out["input"][1].get("id").is_none());
        assert!(out["input"][1]["content"][1].get("detail").is_none());
        assert_eq!(
            out["input"][1]["content"][1]["prompt_cache_breakpoint"]["mode"],
            "explicit"
        );
        assert!(built.stripped_fields.contains(&"temperature".to_owned()));
        assert!(built.stripped_fields.contains(&"tools[].strict".to_owned()));
    }

    #[test]
    fn multimodal_fco_splits_into_plain_string_plus_synthetic_user_and_preserves_dual_reasoning() {
        let rewriter = KiloPromptRewriter::new();
        let model = astra_model();
        let acct = test_account();

        let body = serde_json::json!({
            "model": "gpt-6.3-astra",
            "reasoning": {"effort": "max"},
            "input": [
                {"role": "system", "content": "You are Kilo, helper."},
                {"role": "user", "content": "read both files"},
                {"type": "reasoning", "id": "rs_1", "encrypted_content": "ENC_1", "summary": [], "content": "strip"},
                {"type": "reasoning", "id": "rs_2", "encrypted_content": "ENC_2", "summary": []},
                {"role": "assistant", "id": "msg_a", "status": "completed", "phase": "commentary", "content": [{"type": "output_text", "text": "Reading..."}]},
                {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_1", "output": [
                    {"type": "input_text", "text": "Image read successfully"},
                    {"type": "input_image", "image_url": "data:image/png;base64,iVBOR=="},
                    {"type": "input_file", "filename": "part-2.pdf", "file_data": "data:application/pdf;base64,JVBERi0="}
                ]}
            ]
        });
        let built =
            build_kilo_responses_request(&body.to_string(), &model, &acct, &rewriter, 32_000)
                .unwrap();
        let out: Value = serde_json::from_str(&built.json).unwrap();
        let arr = out["input"].as_array().unwrap();
        // 0: developer, 1: user, 2: reasoning #1, 3: reasoning #2, 4: assistant(commentary), 5: fc, 6: fco(string), 7: synthetic user(media)
        assert_eq!(arr.len(), 8);
        assert_eq!(arr[2]["type"], "reasoning");
        assert_eq!(arr[2]["encrypted_content"], "ENC_1");
        assert!(arr[2].get("id").is_none());
        assert!(arr[2].get("content").is_none());
        assert_eq!(arr[3]["type"], "reasoning");
        assert_eq!(arr[3]["encrypted_content"], "ENC_2");
        assert_eq!(arr[4]["phase"], "commentary");
        assert_eq!(arr[6]["type"], "function_call_output");
        assert_eq!(arr[6]["output"], "Image read successfully");
        assert_eq!(arr[7]["role"], "user");
        assert_eq!(
            arr[7]["content"][0]["text"],
            "Attached media from tool result:"
        );
        assert_eq!(arr[7]["content"][1]["type"], "input_image");
        assert_eq!(arr[7]["content"][2]["type"], "input_file");
        assert_eq!(
            arr[7]["content"][2]["prompt_cache_breakpoint"]["mode"],
            "explicit"
        );
    }

    #[test]
    fn alias_model_omits_cache_breakpoints_and_default_tier_uses_system_role() {
        let rewriter = KiloPromptRewriter::new();
        let model = alias_model();
        let acct = test_account();
        let body = serde_json::json!({
            "model": "~openai/gpt-astra-latest",
            "instructions": "Be concise.",
            "input": "hello"
        });
        let built =
            build_kilo_responses_request(&body.to_string(), &model, &acct, &rewriter, 32_000)
                .unwrap();
        let out: Value = serde_json::from_str(&built.json).unwrap();
        assert_eq!(out["model"], "~openai/gpt-astra-latest");
        assert_eq!(out["input"][0]["role"], "system");
        assert_eq!(out["input"][0]["content"], "Be concise.");
        assert!(out["input"][1]["content"][0]
            .get("prompt_cache_breakpoint")
            .is_none());
        assert!(out.get("reasoning").is_none());
        assert!(out.get("include").is_none());
    }

    #[test]
    fn duplicate_top_level_tools_and_text_preserve_last_schema_order_and_null_function_is_clean() {
        let rewriter = KiloPromptRewriter::new();
        let model = astra_model();
        let acct = test_account();
        let raw = r#"{
            "model": "gpt-6.3-astra",
            "tools": [],
            "tools": [{
                "type": "function",
                "function": null,
                "name": "read",
                "description": "Read",
                "parameters": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"],
                    "additionalProperties": false
                }
            }],
            "text": {"verbosity": "low"},
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "res",
                    "strict": true,
                    "schema": {
                        "type": "object",
                        "properties": {"ok": {"type": "boolean"}},
                        "required": ["ok"],
                        "additionalProperties": false
                    }
                }
            },
            "input": "hi"
        }"#;
        let built = build_kilo_responses_request(raw, &model, &acct, &rewriter, 32_000)
            .expect("重复顶层 tools/text 不应清空 schema 或误拒");
        assert!(
            built.json.contains(r#""parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}"#),
            "重复顶层 tools 必须保留最后一个 tools 的保序 Schema: {}",
            built.json
        );
        assert!(
            built.json.contains(r#""schema":{"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false}"#),
            "重复顶层 text 必须保留最后一个 text.format.schema 的保序结构: {}",
            built.json
        );
        assert!(
            !built.stripped_fields.contains(&"tools[].function.type".to_owned()),
            "function: null 不得把外层 type 误记为 tools[].function.type: {:?}",
            built.stripped_fields
        );
    }

    #[test]
    fn wire_hardening_covers_schema_sanitize_env_details_breakpoint_effort_none_and_null_content() {
        let rewriter = KiloPromptRewriter::new();
        let acct = test_account();

        // 1. 末尾 <environment_details> 块不挂断点，应回退挂在前一个稳定块；工具 Schema 补齐 properties/items/const
        let model = astra_model();
        let req1 = serde_json::json!({
            "model": "gpt-6.3-astra",
            "reasoning": {"effort": "high"},
            "tools": [{
                "type": "function",
                "name": "list_items",
                "description": "list",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "nested": {"type": "object"},
                        "tags": {"type": "array"},
                        "kind": {"const": "v1"},
                        "flag": true
                    }
                }
            }, {
                "type": "function",
                "name": "ping",
                "description": "ping",
                "parameters": {"type": "object"}
            }],
            "input": [
                {"role": "system", "content": null},
                {"role": "assistant", "content": null},
                {"role": "assistant", "content": [{"type": "input_text", "text": "prior"}]},
                {"type": "reasoning", "encrypted_content": "ENC", "summary": [{"type": "summary_text", "text": "thought"}]},
                {"role": "user", "content": [
                    {"type": "input_text", "text": "actual user prompt"},
                    {"type": "input_text", "text": "\n\n<environment_details>\nMessage time: 2026-12-22T00:00:00Z\n</environment_details>"}
                ]}
            ]
        });
        let built1 = build_kilo_responses_request(&req1.to_string(), &model, &acct, &rewriter, 32_000).unwrap();
        let out1: Value = serde_json::from_str(&built1.json).unwrap();
        // 空 assistant 被跳过；第 2 条 assistant 的 input_text 规整为 output_text
        assert_eq!(out1["input"][0]["role"], "assistant");
        assert_eq!(out1["input"][0]["content"][0]["type"], "output_text");
        // reasoning.summary 保留白名单 summary_text
        assert_eq!(out1["input"][1]["summary"][0]["type"], "summary_text");
        assert_eq!(out1["input"][1]["summary"][0]["text"], "thought");
        // 断点挂在前一块 "actual user prompt" 而非末尾 <environment_details>
        assert_eq!(out1["input"][2]["content"][0]["prompt_cache_breakpoint"]["mode"], "explicit");
        assert!(out1["input"][2]["content"][1].get("prompt_cache_breakpoint").is_none());
        // tools[].parameters 已递归补齐 properties / items / enum / boolean schema
        assert_eq!(out1["tools"][0]["parameters"]["properties"]["nested"]["properties"], serde_json::json!({}));
        assert_eq!(out1["tools"][0]["parameters"]["properties"]["tags"]["items"]["type"], "string");
        assert_eq!(out1["tools"][0]["parameters"]["properties"]["kind"]["enum"], serde_json::json!(["v1"]));
        assert_eq!(out1["tools"][0]["parameters"]["properties"]["flag"]["type"], "string");
        assert_eq!(out1["tools"][1]["parameters"]["properties"], serde_json::json!({}));

        // 2. 支持 effort="none" 的模型显式发出 reasoning.effort="none"，省略 include 并使用 role="system"
        let mut model_with_none = astra_model();
        model_with_none.reasoning_efforts.insert(0, "none".into());
        let req2 = serde_json::json!({
            "model": "gpt-6.3-astra",
            "instructions": "Be brief.",
            "reasoning": {"effort": "none"},
            "input": "hi"
        });
        let built2 = build_kilo_responses_request(&req2.to_string(), &model_with_none, &acct, &rewriter, 32_000).unwrap();
        let out2: Value = serde_json::from_str(&built2.json).unwrap();
        assert_eq!(out2["reasoning"], serde_json::json!({"effort": "none"}));
        assert!(out2.get("include").is_none());
        assert_eq!(out2["input"][0]["role"], "system");

        // 3. 空 base64 image 与不支持 vision 的模型必须 400
        let empty_img = serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [{"role": "user", "content": [{"type": "input_image", "image_url": "data:image/png;base64,"}]}]
        });
        assert!(build_kilo_responses_request(&empty_img.to_string(), &model, &acct, &rewriter, 32_000).is_err());

        let mut no_vision = astra_model();
        no_vision.supports_vision = false;
        let valid_img = serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [{"role": "user", "content": [{"type": "input_image", "image_url": "data:image/png;base64,AAAA"}]}]
        });
        assert!(build_kilo_responses_request(&valid_img.to_string(), &no_vision, &acct, &rewriter, 32_000).is_err());

        // 4. 分散在 input[0] 和中途 developer 的竞品 marker 合并复检必须压过竞品
        let split_sys = serde_json::json!({
            "model": "gpt-6.3-astra",
            "instructions": "Use plan_mode_respond carefully.",
            "input": [
                {"role": "user", "content": "step 1"},
                {"role": "developer", "content": "Call switch_to_act_mode when ready."},
                {"role": "user", "content": "step 2"}
            ]
        });
        let built4 = build_kilo_responses_request(&split_sys.to_string(), &model, &acct, &rewriter, 32_000).unwrap();
        let out4: Value = serde_json::from_str(&built4.json).unwrap();
        let sys0 = out4["input"][0]["content"][0]["text"].as_str().unwrap();
        let sys1 = out4["input"][2]["content"].as_str().unwrap();
        let combined = format!("{sys0}\n{sys1}");
        assert_eq!(crate::rewrite::classify_kilo_system_prompt(&combined), Some("kilo"));
    }

    #[test]
    fn codex_cli_and_desktop_tools_history_and_effort_translate_to_pure_kilo_wire() {
        let rewriter = KiloPromptRewriter::new();
        let model = astra_model();
        let acct = test_account();

        let codex_req = serde_json::json!({
            "model": "gpt-6.3-astra",
            "instructions": "You are Codex, running in Codex Desktop.\n# AGENTS.md spec\nFollow workspace rules.",
            "service_tier": "priority",
            "parallel_tool_calls": true,
            "prompt_cache_key": "thread_abc",
            "reasoning": {"effort": "minimal", "summary": "detailed"},
            "tools": [
                {
                    "type": "function",
                    "name": "exec_command",
                    "description": "Run shell command",
                    "strict": false,
                    "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}
                },
                {
                    "type": "custom",
                    "name": "apply_patch",
                    "description": "Apply a unified patch to workspace files.",
                    "defer_loading": false,
                    "format": {
                        "type": "grammar",
                        "syntax": "lark",
                        "definition": "start: \"*** Begin Patch\""
                    }
                },
                {
                    "type": "namespace",
                    "name": "mcp_github",
                    "description": "GitHub tools",
                    "tools": [
                        {
                            "type": "function",
                            "name": "list_issues",
                            "description": "List repository issues",
                            "parameters": {"type": "object", "properties": {"repo": {"type": "string"}}}
                        }
                    ]
                },
                {
                    "type": "web_search",
                    "external_web_access": true
                },
                {
                    "type": "tool_search",
                    "execution": "client"
                },
                {
                    "type": "local_shell"
                }
            ],
            "tool_choice": {"type": "custom", "name": "apply_patch"},
            "input": [
                {
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": [
                        {
                            "type": "function",
                            "name": "extra_read",
                            "description": "Extra read tool",
                            "parameters": {"type": "object", "properties": {}}
                        }
                    ]
                },
                {
                    "type": "configuration_update",
                    "reasoning": {"effort": "high"}
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Fix main.rs"}]
                },
                {
                    "type": "custom_tool_call",
                    "id": "ctc_1",
                    "status": "completed",
                    "call_id": "call_patch_1",
                    "name": "apply_patch",
                    "input": "*** Begin Patch\n*** Update File: main.rs\n*** End Patch"
                },
                {
                    "type": "custom_tool_call_output",
                    "call_id": "call_patch_1",
                    "output": [
                        {"type": "input_text", "text": "Patched main.rs"},
                        {"type": "input_image", "image_url": "data:image/png;base64,iVBOR=="}
                    ]
                },
                {
                    "type": "function_call",
                    "call_id": "call_ns_1",
                    "name": "list_issues",
                    "namespace": "mcp_github",
                    "arguments": "{\"repo\":\"org/app\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_ns_1",
                    "output": "[]"
                },
                {
                    "type": "function_call_output",
                    "name": "browser_tabs",
                    "output": "tab1: docs"
                },
                {
                    "type": "local_shell_call",
                    "call_id": "call_sh_1",
                    "action": {"type": "exec", "command": ["cargo", "check"], "working_directory": "/repo"}
                },
                {
                    "type": "local_shell_call_output",
                    "call_id": "call_sh_1",
                    "output": "Finished dev"
                },
                {
                    "type": "web_search_call",
                    "id": "ws_1",
                    "status": "completed",
                    "action": {"type": "search", "query": "rust"}
                },
                {
                    "type": "agent_message",
                    "author": "reviewer",
                    "recipient": "coder",
                    "content": [{"type": "input_text", "text": "Looks good"}]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Continue"}]
                }
            ]
        });

        let built = build_kilo_responses_request(
            &codex_req.to_string(),
            &model,
            &acct,
            &rewriter,
            32_000,
        )
        .expect("Codex CLI / Desktop 请求必须成功翻译为纯 Kilo 线缆");

        let out: Value = serde_json::from_str(&built.json).unwrap();

        // 1. 顶层与 reasoning 纯净对齐 Kilo 线缆
        assert_eq!(out["model"], "openai/gpt-6.3-astra");
        assert_eq!(out["reasoning"], serde_json::json!({"effort": "low"}));
        assert!(out.get("service_tier").is_none());
        assert!(out.get("parallel_tool_calls").is_none());
        assert!(out.get("prompt_cache_key").is_none());

        // 2. 所有出站工具严格为 type="function"，web_search/tool_search 已剥离，additional_tools 已合并
        let tools = out["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            vec![
                "exec_command",
                "apply_patch",
                "mcp_github__list_issues",
                DEFAULT_LOCAL_SHELL_WIRE_NAME,
                "extra_read",
            ]
        );
        assert!(
            !built.json.to_ascii_lowercase().contains("codex"),
            "出站 Kilo JSON 绝不能残留任何 codex 字样: {}",
            built.json
        );
        for t in tools {
            assert_eq!(t["type"], "function");
            assert!(t.get("format").is_none());
            assert!(t.get("defer_loading").is_none());
            assert!(t.get("strict").is_none());
        }
        // custom tool_choice 映射到对应 function 工具
        assert_eq!(
            out["tool_choice"],
            serde_json::json!({"type": "function", "name": "apply_patch"})
        );
        assert!(!built.codex_bridge.is_empty());

        // 3. 系统提示已按 Codex Desktop 规则去指纹为 Kilo
        let sys_text = out["input"][0]["content"][0]["text"].as_str().unwrap();
        assert!(sys_text.starts_with("You are Kilo"));
        assert!(!sys_text.to_ascii_lowercase().contains("codex desktop"));
        assert_eq!(crate::rewrite::classify_kilo_system_prompt(sys_text), Some("kilo"));

        // 4. 所有 input[] 条目严格为纯 Kilo 白名单类型（无 custom_tool_call/local_shell_call/web_search_call/additional_tools/namespace）
        let inp = out["input"].as_array().unwrap();
        for item in inp {
            if let Some(t) = item.get("type").and_then(Value::as_str) {
                assert!(
                    matches!(t, "function_call" | "function_call_output" | "reasoning"),
                    "出站 input 绝不能残留非 Kilo 类型: {t}"
                );
            }
            assert!(item.get("namespace").is_none());
            assert!(item.get("id").is_none());
            assert!(item.get("status").is_none());
        }
        // custom_tool_call -> function_call({"input":"*** Begin Patch..."})
        let patch_fc = inp
            .iter()
            .find(|it| it.get("call_id").and_then(Value::as_str) == Some("call_patch_1") && it.get("type").and_then(Value::as_str) == Some("function_call"))
            .unwrap();
        assert_eq!(patch_fc["name"], "apply_patch");
        let parsed_args: Value = serde_json::from_str(patch_fc["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(
            parsed_args["input"],
            "*** Begin Patch\n*** Update File: main.rs\n*** End Patch"
        );
        // custom_tool_call_output 多模态拆出合成 user 图片消息
        assert!(inp.iter().any(|it| {
            it.get("role").and_then(Value::as_str) == Some("user")
                && it["content"].as_array().is_some_and(|parts| {
                    parts.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("input_image"))
                })
        }));
        // namespaced function_call 解析到扁平名
        let ns_fc = inp
            .iter()
            .find(|it| it.get("call_id").and_then(Value::as_str) == Some("call_ns_1") && it.get("type").and_then(Value::as_str) == Some("function_call"))
            .unwrap();
        assert_eq!(ns_fc["name"], "mcp_github__list_issues");

        // 5. Codex Desktop `effort: "disabled"` 与 `"ultra"` 归一化
        let req_disabled = serde_json::json!({
            "model": "gpt-6.3-astra",
            "reasoning": {"effort": "disabled"},
            "input": "hi"
        });
        let b_dis = build_kilo_responses_request(&req_disabled.to_string(), &model, &acct, &rewriter, 32_000).unwrap();
        let o_dis: Value = serde_json::from_str(&b_dis.json).unwrap();
        assert!(o_dis.get("reasoning").is_none());

        let req_ultra = serde_json::json!({
            "model": "gpt-6.3-astra",
            "reasoning": {"effort": "ultra"},
            "input": "hi"
        });
        let b_ultra = build_kilo_responses_request(&req_ultra.to_string(), &model, &acct, &rewriter, 32_000).unwrap();
        let o_ultra: Value = serde_json::from_str(&b_ultra.json).unwrap();
        assert_eq!(o_ultra["reasoning"]["effort"], "max");

        // 6. 回归测试：P1-1 重名防静默丢弃（namespace/custom 排在普通顶层 function 前面也不得抢占或丢弃普通函数）
        // 同时用原始 JSON 字符串检验 P2-3：additional_tools 内的 parameters 保留原始词法键序（type 在 properties 之前）
        let collision_req = r#"{
            "model": "gpt-6.3-astra",
            "tools": [
                {"type": "namespace", "name": "functions", "tools": [{"type": "function", "name": "read", "description": "ns read", "parameters": {"type": "object", "properties": {}}}]},
                {"type": "custom", "name": "apply_patch", "description": "custom patch"},
                {"type": "function", "name": "read", "description": "plain read", "parameters": {"type": "object", "properties": {}}},
                {"type": "function", "name": "apply_patch", "description": "plain patch", "parameters": {"type": "object", "properties": {}}}
            ],
            "tool_choice": {"type": "custom", "name": "apply_patch"},
            "input": [
                {
                    "type": "additional_tools",
                    "tools": [{
                        "type": "function",
                        "name": "ordered_extra",
                        "description": "Preserve key order",
                        "parameters": {"type": "object", "properties": {"z": {"type": "string"}}, "required": ["z"]}
                    }]
                },
                {"role": "user", "content": "hi"}
            ]
        }"#;
        let b_col =
            build_kilo_responses_request(collision_req, &model, &acct, &rewriter, 32_000).unwrap();
        let o_col: Value = serde_json::from_str(&b_col.json).unwrap();
        let col_names: Vec<&str> = o_col["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            col_names,
            vec!["read_2", "apply_patch_2", "read", "apply_patch", "ordered_extra"]
        );
        assert_eq!(
            o_col["tool_choice"],
            serde_json::json!({"type": "function", "name": "apply_patch_2"})
        );
        assert!(
            b_col.json.contains(r#""name":"ordered_extra","description":"Preserve key order","parameters":{"type":"object","properties":{"z":{"type":"string"}},"required":["z"]}"#),
            "additional_tools 的 parameters 必须保留原始词法键序: {}",
            b_col.json
        );

        // 7. 回归测试：P1-2 has_tools==false 时仍严格校验 tool_choice，且未声明/错配/歧义工具名一律 400
        for bad_tc in [
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"web_search"}],"tool_choice":{"type":"web_search"},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"web_search"}],"tool_choice":"required","input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"web_search"}],"tool_choice":{"type":"custom","name":"apply_patch"},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"web_search"}],"tool_choice":123,"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"function","name":"read"}],"tool_choice":{"type":"custom","name":"read"},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"function","name":"read"}],"tool_choice":{"type":"function","name":"nonexistent"},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"function","name":"read"}],"tool_choice":{"type":"allowed_tools","mode":"required","tools":[{"type":"web_search"}]},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"function","name":"read"}],"tool_choice":{"type":"allowed_tools","mode":"required","tools":[]},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"function","name":"read"}],"tool_choice":{"type":"allowed_tools","mode":123,"tools":[{"type":"function","name":"read"}]},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"function","name":"read"}],"tool_choice":{"type":"allowed_tools","mode":"auto","tools":"bad"},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"function","name":"read"}],"tool_choice":{"type":"allowed_tools","mode":"auto","tools":[{"type":"custom","name":"read"}]},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"function","name":"read"}],"tool_choice":{"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"ghost"}]},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"function","name":"read"}],"tool_choice":{"type":"function","name":"read","namespace":123},"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"namespace","name":"ns1","tools":[{"type":"web_search"}]}],"input":"hi"}"#,
            r#"{"model":"gpt-6.3-astra","tools":[{"type":"namespace","name":"ns1","tools":[{"type":"function","name":"dup"}]},{"type":"namespace","name":"ns2","tools":[{"type":"function","name":"dup"}]}],"tool_choice":{"type":"function","name":"dup"},"input":"hi"}"#,
        ] {
            let err = build_kilo_responses_request(bad_tc, &model, &acct, &rewriter, 32_000)
                .expect_err(&format!("非法 tool_choice 必须返回 400: {bad_tc}"));
            assert_eq!(err.kind, gw_core::error::UpstreamErrorKind::BadRequest);
        }

        // 7b. 回归测试：allowed_tools 语义精确映射 + null 字段回退链不短路
        let allowed_none = r#"{"model":"gpt-6.3-astra","tools":[{"type":"function","name":"read"},{"type":"web_search"}],"tool_choice":{"type":"allowed_tools","mode":"auto","tools":[{"type":"web_search"}]},"input":"hi"}"#;
        let o_an: Value = serde_json::from_str(
            &build_kilo_responses_request(allowed_none, &model, &acct, &rewriter, 32_000)
                .unwrap()
                .json,
        )
        .unwrap();
        assert_eq!(o_an["tool_choice"], "none");

        let allowed_single = r#"{"model":"gpt-6.3-astra","tools":[{"type":"function","name":"read"},{"type":"function","name":"write"}],"tool_choice":{"type":"allowed_tools","mode":"required","tools":[{"type":"function","name":null,"function":{"name":"read"}}]},"input":"hi"}"#;
        let o_as: Value = serde_json::from_str(
            &build_kilo_responses_request(allowed_single, &model, &acct, &rewriter, 32_000)
                .unwrap()
                .json,
        )
        .unwrap();
        assert_eq!(
            o_as["tool_choice"],
            serde_json::json!({"type": "function", "name": "read"})
        );

        let null_fallbacks = r#"{
            "model": "gpt-6.3-astra",
            "tools": [{"type": "function", "name": "read"}],
            "tool_choice": {"type": "function", "name": null, "function": {"name": "read"}},
            "input": [
                {"type": "compaction", "summary": null, "text": "Compacted context"},
                {"type": "local_shell_call", "call_id": null, "id": "lsh_fallback_1", "action": {"type": "exec", "command": ["echo", "ok"]}},
                {"type": "local_shell_call_output", "call_id": "lsh_fallback_1", "output": "ok"}
            ]
        }"#;
        let o_nf: Value = serde_json::from_str(
            &build_kilo_responses_request(null_fallbacks, &model, &acct, &rewriter, 32_000)
                .unwrap()
                .json,
        )
        .unwrap();
        assert_eq!(
            o_nf["tool_choice"],
            serde_json::json!({"type": "function", "name": "read"})
        );
        assert!(o_nf["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Compacted context"));
        assert_eq!(o_nf["input"][1]["call_id"], "lsh_fallback_1");

        // 8. 回归测试：P2-1 多模态工具输出紧跟 ambient function_call_output 时，先刷出工具媒体再追加 ambient 消息
        let media_ambient = serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"role": "user", "content": "check"},
                {"type": "function_call", "call_id": "c1", "name": "shot", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": [
                    {"type": "input_text", "text": "ok"},
                    {"type": "input_image", "image_url": "data:image/png;base64,iVBOR=="}
                ]},
                {"type": "function_call_output", "name": "browser_tabs", "output": "tab1"}
            ]
        });
        let b_ma = build_kilo_responses_request(
            &media_ambient.to_string(),
            &model,
            &acct,
            &rewriter,
            32_000,
        )
        .unwrap();
        let o_ma: Value = serde_json::from_str(&b_ma.json).unwrap();
        let ma_inp = o_ma["input"].as_array().unwrap();
        assert_eq!(ma_inp[3]["content"][0]["text"], "Attached media from tool result:");
        assert!(ma_inp[4]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("[Tool Context: browser_tabs]"));
    }
}
