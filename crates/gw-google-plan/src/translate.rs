//! Anthropic Messages JSON → Google Gemini Interactions API JSON 协议转换与 Schema 清洗。
//!
//! 关键约束（C1 / S2 / S4 / S5 / M6.1 / L1）：
//! - 使用固定 `#[derive(Serialize)]` 结构体按 Bun/OpenCode 插入序序列化请求体（绝不用 `BTreeMap` 字典序）；
//! - 对 `source.media_type` 实施严格静态白名单校验（仅输出静态 `&'static str`，杜绝用户输入回显到上游 `mime_type`）；
//! - `stop_sequences` 封顶 5 条，并向流解析器暴露 `has_stop_sequences` / `low_max_tokens` 元数据；
//! - 剥离 `x-anthropic-billing-header` 滚动指纹，去除 CAIO 独有模板文案与中文 `"(空)"`；
//! - 完整支持 `developer` / `system` 角色消息、跳过空 `tool_use.id`、`tool_result` 与工具 Schema 均走纯白名单重建（零黑名单、零原样透传）；
//! - `max_tokens` 按语义翻译为 `generation_config.max_output_tokens`（开启思考时对齐 OpenCode 2.5.1 的模型输出上限 `65536`，避免思考耗光小上限导致正文全空）；
//! - 支持从短 TTL [`sig::CallSigCache`] 还原 `emit_thinking == false` 或 `function_call` 真实签名。

use std::collections::{BTreeMap, HashMap, HashSet};

use gw_core::error::UpstreamError;
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::models::ResolvedModel;
use crate::sig::{self, CallSigCache, CallSigScope};

const SKIP_THOUGHT_SIG: &str = "skip_thought_signature_validator";
const MAX_STOP_SEQUENCES: usize = 5;
const LOW_MAX_TOKENS_THRESHOLD: u64 = 16;

/// 转换产物：发往 Google Interactions API 的完整请求体 + 保序 JSON 字符串 + 工具名反查表 + 守卫元数据。
#[derive(Debug, Clone)]
pub struct TranslatedRequest {
    pub body: Value,
    /// 按官方 Bun/OpenCode 字段插入序序列化好的 JSON 请求体字符串（非 `BTreeMap` 字母序）。
    pub body_json: String,
    /// `sanitized_name -> original_client_name`（回流 `tool_use` 时还原客户端原始工具名）。
    pub tool_name_reverse: HashMap<String, String>,
    /// 请求是否携带非空 `stop_sequences`（供 `ProtocolGuard::inspect_silent_empty_output` 排除正常早停）。
    pub has_stop_sequences: bool,
    /// 请求是否设置了极小 `max_tokens`（`<= 16`，供守卫排除正常截断空回复）。
    pub low_max_tokens: bool,
}

#[derive(Serialize)]
struct InteractionsRequest<'a> {
    model: &'static str,
    input: Vec<InputStep>,
    stream: bool,
    store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<ToolDecl>>,
    generation_config: GenerationConfig<'a>,
}

#[derive(Serialize)]
struct ToolDecl {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    parameters: Value,
}

#[derive(Serialize)]
struct GenerationConfig<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_sequences: Option<Vec<String>>,
    thinking_level: &'a str,
    thinking_summaries: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<ToolChoice>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ToolChoice {
    Mode(&'static str),
    Allowed { allowed_tools: AllowedTools },
}

#[derive(Serialize)]
struct AllowedTools {
    mode: &'static str,
    tools: Vec<String>,
}

#[derive(Serialize)]
struct TextPart {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ContentPart {
    Text {
        #[serde(rename = "type")]
        kind: &'static str,
        text: String,
    },
    Media {
        #[serde(rename = "type")]
        kind: &'static str,
        data: String,
        mime_type: &'static str,
    },
}

impl ContentPart {
    fn text(text: impl Into<String>) -> Self {
        Self::Text {
            kind: "text",
            text: text.into(),
        }
    }

    fn media(kind: &'static str, data: impl Into<String>, mime_type: &'static str) -> Self {
        Self::Media {
            kind,
            data: data.into(),
            mime_type,
        }
    }

    fn is_text(&self) -> bool {
        matches!(self, Self::Text { .. })
    }

    fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text, .. } => Some(text.as_str()),
            Self::Media { .. } => None,
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum FunctionResultValue {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Serialize)]
#[serde(untagged)]
enum InputStep {
    UserInput {
        #[serde(rename = "type")]
        kind: &'static str,
        content: Vec<ContentPart>,
    },
    ModelOutput {
        #[serde(rename = "type")]
        kind: &'static str,
        content: Vec<ContentPart>,
    },
    Thought {
        #[serde(rename = "type")]
        kind: &'static str,
        signature: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        summary: Option<Vec<TextPart>>,
    },
    FunctionCall {
        #[serde(rename = "type")]
        kind: &'static str,
        id: String,
        name: String,
        arguments: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    FunctionResult {
        #[serde(rename = "type")]
        kind: &'static str,
        call_id: String,
        name: String,
        result: FunctionResultValue,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },
}

/// 在已按插入序序列化的 Interactions JSON 对象末尾注入 `continuation_token`，不破坏既有字段序。
pub fn inject_continuation_token(body_json: &str, token: &str) -> String {
    let trimmed = body_json.trim_end();
    if let Some(prefix) = trimmed.strip_suffix('}') {
        let tok_json = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".to_string());
        if prefix.trim_end().ends_with('{') {
            return format!("{prefix}\"continuation_token\":{tok_json}}}");
        }
        return format!("{prefix},\"continuation_token\":{tok_json}}}");
    }
    body_json.to_string()
}

/// 将 Anthropic Messages 请求体转换为 Google Interactions API 无状态流式请求体（无外部签名缓存）。
pub fn anthropic_to_interactions(
    body: &Value,
    resolved: &ResolvedModel,
    sig_key: &[u8; 32],
) -> Result<TranslatedRequest, UpstreamError> {
    anthropic_to_interactions_with_sigs(body, resolved, sig_key, None, None)
}

/// 同 [`anthropic_to_interactions`]，并支持从服务端短 TTL [`CallSigCache`] 还原 `emit_thinking == false`
/// 或 `function_call` 真实签名。
pub fn anthropic_to_interactions_with_sigs(
    body: &Value,
    resolved: &ResolvedModel,
    sig_key: &[u8; 32],
    account_id: Option<&str>,
    call_sig_cache: Option<&CallSigCache>,
) -> Result<TranslatedRequest, UpstreamError> {
    let scope = account_id.map(|aid| CallSigScope {
        account_id: aid.to_string(),
        upstream_model: resolved.upstream_model.to_string(),
        ..Default::default()
    });
    anthropic_to_interactions_with_scope(body, resolved, sig_key, scope.as_ref(), call_sig_cache)
}

/// 同 [`anthropic_to_interactions_with_sigs`]，携带完整隔离域 [`CallSigScope`]（含 `client_scope`/`subject_scope`/`conv_scope`，M8）。
pub fn anthropic_to_interactions_with_scope(
    body: &Value,
    resolved: &ResolvedModel,
    sig_key: &[u8; 32],
    call_sig_scope: Option<&CallSigScope>,
    call_sig_cache: Option<&CallSigCache>,
) -> Result<TranslatedRequest, UpstreamError> {
    anthropic_to_interactions_with_scope_and_legacy(
        body,
        resolved,
        sig_key,
        None,
        call_sig_scope,
        call_sig_cache,
    )
}

/// 同 [`anthropic_to_interactions_with_scope`]，并接受可选的历史 `gplan1.` 只读兼容密钥，
/// 用于平滑承接升级前活跃会话的历史思考签名（新轮次仍签发 `Eg_1` 不透明信封）。
pub fn anthropic_to_interactions_with_scope_and_legacy(
    body: &Value,
    resolved: &ResolvedModel,
    sig_key: &[u8; 32],
    legacy_sig_key: Option<&[u8; 32]>,
    call_sig_scope: Option<&CallSigScope>,
    call_sig_cache: Option<&CallSigCache>,
) -> Result<TranslatedRequest, UpstreamError> {
    // 1. system_instruction（先剥离 x-anthropic-billing-header 滚动指纹）
    let mut system_parts: Vec<String> = Vec::new();
    if let Some(sys) = extract_system_instruction(body.get("system")) {
        if !sys.is_empty() {
            system_parts.push(sys);
        }
    }

    // 2. tools + 名称映射（严格 1:1 双向映射，防截断/清洗碰撞）
    let mut tool_name_forward: HashMap<String, String> = HashMap::new();
    let mut tool_name_reverse: HashMap<String, String> = HashMap::new();
    let mut converted_tools: Vec<ToolDecl> = Vec::new();
    let mut tool_index_by_norm: HashMap<String, usize> = HashMap::new();
    if let Some(tools_arr) = body.get("tools").and_then(Value::as_array) {
        for tool in tools_arr {
            let Some(orig_name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            // 跳过 Anthropic 服务端托管工具（无 input_schema 的内置工具，如 web_search）
            let Some(input_schema) = tool.get("input_schema") else {
                continue;
            };
            let norm_name =
                register_tool_name(orig_name, &mut tool_name_forward, &mut tool_name_reverse);

            let desc = tool
                .get("description")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let decl = ToolDecl {
                kind: "function",
                name: norm_name.clone(),
                description: desc,
                parameters: sanitize_gemini_schema(input_schema),
            };
            if let Some(&idx) = tool_index_by_norm.get(&norm_name) {
                converted_tools[idx] = decl;
            } else {
                tool_index_by_norm.insert(norm_name, converted_tools.len());
                converted_tools.push(decl);
            }
        }
    }
    let has_converted_tools = !converted_tools.is_empty();

    // 3. messages → input steps（前导 developer/system 消息并入 system_instruction，不静默丢失）
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| UpstreamError::bad_request("缺少 messages 数组"))?;
    let input_steps = convert_messages(
        messages,
        sig_key,
        legacy_sig_key,
        call_sig_scope,
        call_sig_cache,
        &tool_name_forward,
        &mut system_parts,
    )?;
    if input_steps.is_empty() {
        return Err(UpstreamError::bad_request(
            "messages 不包含可发送的有效内容块",
        ));
    }

    let system_instruction = if system_parts.is_empty() {
        None
    } else {
        Some(system_parts.join("\n"))
    };

    // 4. generation_config（严禁字面透传客户端参数，全部按 Interactions API + OpenCode 2.5.1 语义翻译）
    let client_max_tokens = body
        .get("max_tokens")
        .and_then(Value::as_u64)
        .filter(|&m| m > 0);
    let (max_output_tokens, low_max_tokens) =
        translate_max_output_tokens(client_max_tokens, resolved);

    let (temperature, top_p) = if resolved.allows_sampling_params {
        (
            body.get("temperature")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.0, 2.0)),
            body.get("top_p")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.0, 1.0)),
        )
    } else {
        (None, None)
    };

    let stop_sequences = body
        .get("stop_sequences")
        .and_then(Value::as_array)
        .map(|stops| {
            stops
                .iter()
                .filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_string))
                .take(MAX_STOP_SEQUENCES)
                .collect::<Vec<String>>()
        })
        .filter(|list| !list.is_empty());
    let has_stop_sequences = stop_sequences.is_some();

    let tool_choice = if has_converted_tools {
        body.get("tool_choice")
            .and_then(|tc| convert_tool_choice(tc, &tool_name_forward))
    } else {
        None
    };

    let gen_cfg = GenerationConfig {
        max_output_tokens,
        temperature,
        top_p,
        stop_sequences,
        thinking_level: resolved.thinking_level,
        thinking_summaries: if resolved.emit_thinking { "auto" } else { "none" },
        tool_choice,
    };

    let req_struct = InteractionsRequest {
        model: resolved.upstream_model,
        input: input_steps,
        stream: true,
        store: false,
        system_instruction,
        tools: if has_converted_tools {
            Some(converted_tools)
        } else {
            None
        },
        generation_config: gen_cfg,
    };

    let body_json = serde_json::to_string(&req_struct)
        .map_err(|e| UpstreamError::bad_request(format!("序列化 Interactions 请求失败: {e}")))?;
    let body_val = serde_json::to_value(&req_struct)
        .map_err(|e| UpstreamError::bad_request(format!("构造 Interactions Value 失败: {e}")))?;

    Ok(TranslatedRequest {
        body: body_val,
        body_json,
        tool_name_reverse,
        has_stop_sequences,
        low_max_tokens,
    })
}

/// 将 Anthropic `max_tokens` 按语义翻译为 Interactions API `generation_config.max_output_tokens`：
/// - Interactions API 无独立 `thinking_budget`，`max_output_tokens` 为思考 + 可见输出合算上限；
/// - 开启思考且非极小输出上限（`max_tokens > 16` 或未传）时，对齐真实 OpenCode 2.5.1 对 Gemini 4 的行为，
///   统一映射为模型输出上限 `resolved.max_output_tokens`（65536），杜绝 Codex/Anthropic 适配层
///   `max_tokens: 8192` + `budget_tokens: 4096` 等配置在思考阶段耗尽额度、返回空正文；
/// - 仅在显式关闭思考（`thinking.type == "disabled"`）或显式极小上限（`<= 16`）时按客户端数值夹紧。
fn translate_max_output_tokens(
    client_max_tokens: Option<u64>,
    resolved: &ResolvedModel,
) -> (Option<u64>, bool) {
    if resolved.emit_thinking {
        if let Some(m) = client_max_tokens.filter(|&m| m <= LOW_MAX_TOKENS_THRESHOLD) {
            let clamped = m.clamp(1, resolved.max_output_tokens);
            return (Some(clamped), true);
        }
        return (Some(resolved.max_output_tokens), false);
    }
    match client_max_tokens {
        Some(m) => {
            let clamped = m.clamp(1, resolved.max_output_tokens);
            (Some(clamped), clamped <= LOW_MAX_TOKENS_THRESHOLD)
        }
        None => (Some(resolved.max_output_tokens), false),
    }
}

fn clean_system_text(raw: &str) -> String {
    let stripped = gw_core::normalize::strip_rolling_fingerprints(raw);
    stripped.trim().to_string()
}

fn extract_system_instruction(sys: Option<&Value>) -> Option<String> {
    match sys? {
        Value::String(s) => {
            let cleaned = clean_system_text(s);
            (!cleaned.is_empty()).then_some(cleaned)
        }
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|b| {
                    if b.get("type").and_then(Value::as_str) == Some("text") {
                        b.get("text").and_then(Value::as_str).map(clean_system_text)
                    } else {
                        None
                    }
                })
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

fn convert_tool_choice(tc: &Value, forward: &HashMap<String, String>) -> Option<ToolChoice> {
    let ty = tc.get("type").and_then(Value::as_str)?;
    match ty {
        "auto" => Some(ToolChoice::Mode("auto")),
        "none" => Some(ToolChoice::Mode("none")),
        "any" | "required" => Some(ToolChoice::Mode("any")),
        "tool" => {
            let name = tc.get("name").and_then(Value::as_str)?;
            let mapped = forward.get(name)?.clone();
            Some(ToolChoice::Allowed {
                allowed_tools: AllowedTools {
                    mode: "any",
                    tools: vec![mapped],
                },
            })
        }
        _ => None,
    }
}

fn extract_role_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(s) = content.as_str() {
        let cleaned = clean_system_text(s);
        return (!cleaned.is_empty()).then_some(cleaned);
    }
    if let Some(arr) = content.as_array() {
        let parts: Vec<String> = arr
            .iter()
            .filter_map(|b| {
                if b.get("type").and_then(Value::as_str) == Some("text") {
                    b.get("text").and_then(Value::as_str).map(clean_system_text)
                } else {
                    None
                }
            })
            .filter(|s| !s.is_empty())
            .collect();
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    None
}

/// 对齐 OpenCode 2.5.1（`GoogleInteractions`）：每条独立 `user` / 中途 `system` 消息各自输出一个 `user_input` 步骤，
/// 仅在单条消息内部聚合多 part，不跨相邻消息合并。
fn push_user_input(steps: &mut Vec<InputStep>, parts: Vec<ContentPart>) {
    if parts.is_empty() {
        return;
    }
    steps.push(InputStep::UserInput {
        kind: "user_input",
        content: parts,
    });
}

/// 对齐 OpenCode 2.5.1（`GoogleInteractions`）：每条独立 `assistant` 消息的文本段输出各自 `model_output` 步骤，
/// 不跨相邻消息合并。
fn push_model_output(steps: &mut Vec<InputStep>, parts: Vec<ContentPart>) {
    if parts.is_empty() {
        return;
    }
    steps.push(InputStep::ModelOutput {
        kind: "model_output",
        content: parts,
    });
}

fn flush_deferred_system_texts(
    deferred_system_texts: &mut Vec<String>,
    steps: &mut Vec<InputStep>,
) {
    for text in deferred_system_texts.drain(..) {
        push_user_input(steps, vec![ContentPart::text(text)]);
    }
}

fn convert_messages(
    messages: &[Value],
    sig_key: &[u8; 32],
    legacy_sig_key: Option<&[u8; 32]>,
    call_sig_scope: Option<&CallSigScope>,
    call_sig_cache: Option<&CallSigCache>,
    tool_name_forward: &HashMap<String, String>,
    system_parts: &mut Vec<String>,
) -> Result<Vec<InputStep>, UpstreamError> {
    let mut steps: Vec<InputStep> = Vec::new();
    let mut pending_calls: Vec<(String, String)> = Vec::new();
    let mut deferred_system_texts: Vec<String> = Vec::new();
    let mut call_id_to_name: HashMap<String, String> = HashMap::new();

    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "system" | "developer" => {
                if let Some(text) = extract_role_text(msg.get("content")) {
                    if steps.is_empty() && pending_calls.is_empty() {
                        system_parts.push(text);
                    } else if !pending_calls.is_empty() {
                        // M11: 有未配对的 pending tool_calls 时暂存中间 developer/system 指令，
                        // 待后续 user 消息收集完对应 tool_result 再输出，绝不提前把合法工具调用冲刷成 cancelled。
                        deferred_system_texts.push(text);
                    } else {
                        push_user_input(&mut steps, vec![ContentPart::text(text)]);
                    }
                }
            }
            "user" => {
                convert_user_message(
                    msg.get("content"),
                    &mut steps,
                    &mut pending_calls,
                    &mut deferred_system_texts,
                    &call_id_to_name,
                )?;
            }
            "assistant" => {
                flush_orphan_tool_calls(&mut pending_calls, &mut steps);
                flush_deferred_system_texts(&mut deferred_system_texts, &mut steps);
                convert_assistant_message(
                    msg.get("content"),
                    sig_key,
                    legacy_sig_key,
                    call_sig_scope,
                    call_sig_cache,
                    tool_name_forward,
                    &mut steps,
                    &mut pending_calls,
                    &mut call_id_to_name,
                );
            }
            _ => {}
        }
    }

    flush_orphan_tool_calls(&mut pending_calls, &mut steps);
    flush_deferred_system_texts(&mut deferred_system_texts, &mut steps);
    Ok(steps)
}

fn flush_orphan_tool_calls(pending_calls: &mut Vec<(String, String)>, steps: &mut Vec<InputStep>) {
    for (call_id, name) in pending_calls.drain(..) {
        steps.push(InputStep::FunctionResult {
            kind: "function_result",
            call_id,
            name,
            result: FunctionResultValue::Text("cancelled".to_string()),
            is_error: Some(true),
        });
    }
}

/// 过滤 worker 入站自愈注入的中文空消息占位 `"(空)"`，替换为中性最小文本，避免英文流出现中文 CAIO 指纹。
fn normalize_user_text(text: &str) -> &str {
    if text.trim() == "(空)" {
        "."
    } else {
        text
    }
}

fn convert_user_message(
    content: Option<&Value>,
    steps: &mut Vec<InputStep>,
    pending_calls: &mut Vec<(String, String)>,
    deferred_system_texts: &mut Vec<String>,
    call_id_to_name: &HashMap<String, String>,
) -> Result<(), UpstreamError> {
    let Some(content) = content else {
        return Ok(());
    };
    if let Some(text) = content.as_str() {
        if !text.is_empty() {
            flush_orphan_tool_calls(pending_calls, steps);
            flush_deferred_system_texts(deferred_system_texts, steps);
            push_user_input(steps, vec![ContentPart::text(normalize_user_text(text))]);
        }
        return Ok(());
    }

    let Some(blocks) = content.as_array() else {
        return Ok(());
    };

    let mut user_buf: Vec<ContentPart> = Vec::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let call_id = block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_error = block
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let result_val = convert_tool_result_content(block.get("content"))?;

        if !call_id.trim().is_empty() {
            if let Some(pos) = pending_calls.iter().position(|(id, _)| id == call_id) {
                let (matched_id, name) = pending_calls.remove(pos);
                steps.push(InputStep::FunctionResult {
                    kind: "function_result",
                    call_id: matched_id,
                    name,
                    result: result_val,
                    is_error: is_error.then_some(true),
                });
                continue;
            }
        }

        let degraded = format_degraded_tool_result(
            call_id.trim(),
            call_id_to_name.get(call_id).map(String::as_str),
            is_error,
            &result_val,
        );
        user_buf.push(ContentPart::text(degraded));
    }

    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
            continue;
        }
        if let Some(part) = convert_user_content_block(block)? {
            user_buf.push(part);
        }
    }
    if !user_buf.is_empty() {
        flush_orphan_tool_calls(pending_calls, steps);
        flush_deferred_system_texts(deferred_system_texts, steps);
        push_user_input(steps, user_buf);
    } else if pending_calls.is_empty() {
        flush_deferred_system_texts(deferred_system_texts, steps);
    }
    Ok(())
}

fn summarize_tool_result_value(val: &FunctionResultValue) -> String {
    match val {
        FunctionResultValue::Text(s) => {
            if s.is_empty() {
                "ok".to_string()
            } else {
                s.clone()
            }
        }
        FunctionResultValue::Parts(parts) => {
            let mut texts = Vec::new();
            for part in parts {
                match part {
                    ContentPart::Text { text, .. } if !text.is_empty() => {
                        texts.push(text.clone());
                    }
                    ContentPart::Media { kind, .. } => {
                        texts.push(format!("<{kind}>"));
                    }
                    _ => {}
                }
            }
            if texts.is_empty() {
                "ok".to_string()
            } else {
                texts.join("\n")
            }
        }
    }
}

/// 退化（孤儿/重复/空 ID）tool_result 的中性文本格式（无 CAIO 独有 `[Tool Result (...)]` 模板指纹）。
fn format_degraded_tool_result(
    _call_id: &str,
    tool_name: Option<&str>,
    is_error: bool,
    result_val: &FunctionResultValue,
) -> String {
    let summary = summarize_tool_result_value(result_val);
    match (tool_name, is_error) {
        (Some(name), true) => format!("{name} error: {summary}"),
        (None, true) => format!("error: {summary}"),
        (Some(name), false) => format!("{name}: {summary}"),
        (None, false) => summary,
    }
}

/// 非标准对象形态 `tool_result.content` 允许提取的纯文本/基础载荷键白名单（严禁黑名单删键透传原始对象）。
const TOOL_RESULT_OBJECT_TEXT_KEYS: &[&str] = &[
    "text", "content", "output", "result", "data", "message", "error", "stdout", "stderr", "value",
];

fn extract_whitelisted_tool_result_object(
    obj: &Map<String, Value>,
) -> Result<FunctionResultValue, UpstreamError> {
    // 1. 优先按标准单内容块（text / image / document）走白名单转换
    if obj.get("type").and_then(Value::as_str).is_some() {
        let block_val = Value::Object(obj.clone());
        if let Some(part) = convert_user_content_block(&block_val)? {
            return Ok(match part {
                ContentPart::Text { text, .. } => FunctionResultValue::Text(text),
                media @ ContentPart::Media { .. } => FunctionResultValue::Parts(vec![media]),
            });
        }
    }

    // 2. 非内容块对象：仅按白名单字段提取纯文本/基础值，其余未知键（含 cache_control 等扩展键）一律不进入出站结构
    let mut parts: Vec<String> = Vec::new();
    for &key in TOOL_RESULT_OBJECT_TEXT_KEYS {
        let Some(v) = obj.get(key) else {
            continue;
        };
        match v {
            Value::String(s) if !s.is_empty() => parts.push(s.clone()),
            Value::Bool(b) => parts.push(b.to_string()),
            Value::Number(n) => parts.push(n.to_string()),
            Value::Array(_) => {
                let nested = convert_tool_result_content(Some(v))?;
                let s = summarize_tool_result_value(&nested);
                if !s.is_empty() && s != "ok" {
                    parts.push(s);
                }
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        Ok(FunctionResultValue::Text("ok".to_string()))
    } else {
        Ok(FunctionResultValue::Text(parts.join("\n")))
    }
}

fn convert_tool_result_content(content: Option<&Value>) -> Result<FunctionResultValue, UpstreamError> {
    let Some(c) = content else {
        return Ok(FunctionResultValue::Text("ok".to_string()));
    };
    match c {
        Value::Null => Ok(FunctionResultValue::Text("ok".to_string())),
        Value::String(s) => {
            if s.is_empty() {
                Ok(FunctionResultValue::Text("ok".to_string()))
            } else {
                Ok(FunctionResultValue::Text(s.clone()))
            }
        }
        Value::Array(arr) => {
            let mut has_media = false;
            let mut parts = Vec::new();
            let mut texts = Vec::new();
            for item in arr {
                if let Some(part) = convert_user_content_block(item)? {
                    if !part.is_text() {
                        has_media = true;
                    } else if let Some(t) = part.as_text() {
                        texts.push(t.to_string());
                    }
                    parts.push(part);
                }
            }
            if parts.is_empty() {
                Ok(FunctionResultValue::Text("ok".to_string()))
            } else if has_media {
                Ok(FunctionResultValue::Parts(parts))
            } else {
                let joined = texts.join("\n");
                if joined.is_empty() {
                    Ok(FunctionResultValue::Text("ok".to_string()))
                } else {
                    Ok(FunctionResultValue::Text(joined))
                }
            }
        }
        Value::Object(map) => extract_whitelisted_tool_result_object(map),
        Value::Bool(b) => Ok(FunctionResultValue::Text(b.to_string())),
        Value::Number(n) => Ok(FunctionResultValue::Text(n.to_string())),
    }
}

/// 严格图片 MIME 白名单：仅返回静态 `&'static str`，杜绝用户输入透传回显至上游 `mime_type`（C1）。
fn validate_image_mime(raw: Option<&str>) -> Result<&'static str, UpstreamError> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok("image/png");
    };
    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "image/png" => Ok("image/png"),
        "image/jpeg" | "image/jpg" => Ok("image/jpeg"),
        "image/webp" => Ok("image/webp"),
        "image/gif" => Ok("image/gif"),
        "image/heic" => Ok("image/heic"),
        "image/heif" => Ok("image/heif"),
        _ => Err(UpstreamError::bad_request_with_hint(
            format!("google-plan 拒绝非法图片 media_type: {}", raw.chars().take(64).collect::<String>()),
            "不支持的图片媒体类型",
        )),
    }
}

/// 严格文档/多媒体 MIME 白名单，返回 `(interactions_part_type, canonical_static_mime)`（C1）。
fn validate_document_mime(raw: Option<&str>) -> Result<(&'static str, &'static str), UpstreamError> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(("document", "application/pdf"));
    };
    // 仅在严格纯 token `;charset=<safe>` 形态下剥离参数，其余含空格/分号注入一律拒绝
    let base = match raw.split_once(';') {
        Some((b, param)) => {
            let p = param.trim().to_ascii_lowercase();
            let valid_charset = p.strip_prefix("charset=").is_some_and(|cs| {
                !cs.is_empty()
                    && cs.len() <= 32
                    && cs
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
            });
            if !valid_charset {
                return Err(UpstreamError::bad_request_with_hint(
                    "google-plan 拒绝带非法参数的文档 media_type",
                    "不支持的文档媒体类型",
                ));
            }
            b.trim().to_ascii_lowercase()
        }
        None => raw.to_ascii_lowercase(),
    };

    let matched: Option<(&'static str, &'static str)> = match base.as_str() {
        "image/png" => Some(("image", "image/png")),
        "image/jpeg" | "image/jpg" => Some(("image", "image/jpeg")),
        "image/webp" => Some(("image", "image/webp")),
        "image/gif" => Some(("image", "image/gif")),
        "image/heic" => Some(("image", "image/heic")),
        "image/heif" => Some(("image", "image/heif")),
        "audio/wav" => Some(("audio", "audio/wav")),
        "audio/mp3" => Some(("audio", "audio/mp3")),
        "audio/mpeg" => Some(("audio", "audio/mpeg")),
        "audio/aiff" => Some(("audio", "audio/aiff")),
        "audio/aac" => Some(("audio", "audio/aac")),
        "audio/ogg" => Some(("audio", "audio/ogg")),
        "audio/flac" => Some(("audio", "audio/flac")),
        "audio/mp4" => Some(("audio", "audio/mp4")),
        "audio/webm" => Some(("audio", "audio/webm")),
        "video/mp4" => Some(("video", "video/mp4")),
        "video/mpeg" => Some(("video", "video/mpeg")),
        "video/mov" => Some(("video", "video/mov")),
        "video/quicktime" => Some(("video", "video/quicktime")),
        "video/avi" => Some(("video", "video/avi")),
        "video/x-flv" => Some(("video", "video/x-flv")),
        "video/mpg" => Some(("video", "video/mpg")),
        "video/webm" => Some(("video", "video/webm")),
        "video/wmv" => Some(("video", "video/wmv")),
        "video/3gpp" => Some(("video", "video/3gpp")),
        "application/pdf" => Some(("document", "application/pdf")),
        "text/plain" => Some(("document", "text/plain")),
        "text/markdown" => Some(("document", "text/markdown")),
        "text/csv" => Some(("document", "text/csv")),
        "text/html" => Some(("document", "text/html")),
        "text/xml" => Some(("document", "text/xml")),
        "application/json" => Some(("document", "application/json")),
        "application/xml" => Some(("document", "application/xml")),
        "text/javascript" => Some(("document", "text/javascript")),
        "application/rtf" => Some(("document", "application/rtf")),
        _ => None,
    };
    matched.ok_or_else(|| {
        UpstreamError::bad_request_with_hint(
            format!("google-plan 拒绝非法文档 media_type: {}", raw.chars().take(64).collect::<String>()),
            "不支持的文档媒体类型",
        )
    })
}

fn convert_user_content_block(block: &Value) -> Result<Option<ContentPart>, UpstreamError> {
    let Some(ty) = block.get("type").and_then(Value::as_str) else {
        return Ok(None);
    };
    match ty {
        "text" => {
            let text = block.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                Ok(None)
            } else {
                Ok(Some(ContentPart::text(normalize_user_text(text))))
            }
        }
        "image" => {
            let Some(src) = block.get("source") else {
                return Ok(None);
            };
            let Some(src_type) = src.get("type").and_then(Value::as_str) else {
                return Ok(None);
            };
            if src_type == "base64" {
                let Some(raw_data) = src.get("data").and_then(Value::as_str) else {
                    return Ok(None);
                };
                let data = strip_data_url_prefix(raw_data);
                if data.trim().is_empty() {
                    return Ok(None);
                }
                let mime = validate_image_mime(src.get("media_type").and_then(Value::as_str))?;
                Ok(Some(ContentPart::media("image", data, mime)))
            } else {
                Ok(None)
            }
        }
        "document" => {
            let Some(src) = block.get("source") else {
                return Ok(None);
            };
            let Some(src_type) = src.get("type").and_then(Value::as_str) else {
                return Ok(None);
            };
            if src_type == "base64" {
                let Some(raw_data) = src.get("data").and_then(Value::as_str) else {
                    return Ok(None);
                };
                let data = strip_data_url_prefix(raw_data);
                if data.trim().is_empty() {
                    return Ok(None);
                }
                let (media_kind, mime) =
                    validate_document_mime(src.get("media_type").and_then(Value::as_str))?;
                Ok(Some(ContentPart::media(media_kind, data, mime)))
            } else if src_type == "text" {
                let text = src.get("data").and_then(Value::as_str).unwrap_or("");
                if text.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(ContentPart::text(text)))
                }
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn convert_assistant_message(
    content: Option<&Value>,
    sig_key: &[u8; 32],
    legacy_sig_key: Option<&[u8; 32]>,
    call_sig_scope: Option<&CallSigScope>,
    call_sig_cache: Option<&CallSigCache>,
    tool_name_forward: &HashMap<String, String>,
    steps: &mut Vec<InputStep>,
    pending_calls: &mut Vec<(String, String)>,
    call_id_to_name: &mut HashMap<String, String>,
) {
    let Some(content) = content else {
        return;
    };
    if let Some(text) = content.as_str() {
        if !text.is_empty() {
            push_model_output(steps, vec![ContentPart::text(text)]);
        }
        return;
    }

    let Some(blocks) = content.as_array() else {
        return;
    };

    // 预扫描本轮 assistant 消息里通过验签的签名包（支持新版 Eg_1 AEAD 与历史 gplan1. 只读兼容），收集 function_call 签名表
    let mut call_sigs: BTreeMap<String, String> = BTreeMap::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("thinking") {
            let thinking_text = block
                .get("thinking")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(raw_sig) = block.get("signature").and_then(Value::as_str) {
                if let Some(payload) = sig::unwrap_with_thinking_and_legacy(
                    sig_key,
                    legacy_sig_key,
                    thinking_text,
                    raw_sig,
                ) {
                    for (cid, csig) in payload.call_sigs {
                        call_sigs.insert(cid, csig);
                    }
                }
            }
        }
    }

    let mut has_sig = false;
    let mut out_buf: Vec<ContentPart> = Vec::new();
    let flush_out = |buf: &mut Vec<ContentPart>, steps: &mut Vec<InputStep>| {
        if !buf.is_empty() {
            push_model_output(steps, std::mem::take(buf));
        }
    };

    for block in blocks {
        let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "thinking" => {
                let thinking_text = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let raw_sig = block.get("signature").and_then(Value::as_str);
                let unwrapped = raw_sig.and_then(|s| {
                    sig::unwrap_with_thinking_and_legacy(sig_key, legacy_sig_key, thinking_text, s)
                });
                let thought_sig = unwrapped
                    .as_ref()
                    .map(|p| p.sig.as_str())
                    .filter(|s| !s.is_empty());

                if thought_sig.is_none() && thinking_text.is_empty() {
                    continue;
                }
                if let Some(s) = thought_sig {
                    flush_out(&mut out_buf, steps);
                    has_sig = true;
                    let summary = if thinking_text.is_empty() {
                        None
                    } else {
                        Some(vec![TextPart {
                            kind: "text",
                            text: thinking_text.to_string(),
                        }])
                    };
                    steps.push(InputStep::Thought {
                        kind: "thought",
                        signature: s.to_string(),
                        summary,
                    });
                }
            }
            "text" => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.is_empty() {
                    out_buf.push(ContentPart::text(text));
                }
            }
            "tool_use" => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                // M6.1: 空 tool_use.id 永远无法与任何 tool_result 匹配，直接跳过避免发出孤儿调用导致上游 400
                if id.is_empty() {
                    continue;
                }
                flush_out(&mut out_buf, steps);
                let orig_name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                let norm_name = tool_name_forward
                    .get(orig_name)
                    .cloned()
                    .unwrap_or_else(|| sanitize_tool_name(orig_name));
                let args = match block.get("input") {
                    Some(v @ Value::Object(_)) => v.clone(),
                    _ => json!({}),
                };

                // S5 + M8: 按完整隔离域（含 subject_scope / client_scope / conv_scope / tool_name）从服务端短 TTL 缓存还原真实签名
                let cached = match (call_sig_scope, call_sig_cache) {
                    (Some(scope), Some(cache)) => cache.get_scoped(scope, &norm_name, id),
                    _ => None,
                };
                if !has_sig {
                    if let Some(ts) = cached
                        .as_ref()
                        .and_then(|c| c.thought_sig.as_deref())
                        .filter(|s| !s.is_empty())
                    {
                        steps.push(InputStep::Thought {
                            kind: "thought",
                            signature: ts.to_string(),
                            summary: None,
                        });
                        has_sig = true;
                    }
                }

                let fc_sig = if let Some(csig) = call_sigs.get(id).filter(|s| !s.is_empty()) {
                    has_sig = true;
                    Some(csig.clone())
                } else if let Some(csig) = cached
                    .as_ref()
                    .and_then(|c| c.call_sig.as_deref())
                    .filter(|s| !s.is_empty())
                {
                    has_sig = true;
                    Some(csig.to_string())
                } else if !has_sig {
                    Some(SKIP_THOUGHT_SIG.to_string())
                } else {
                    None
                };

                steps.push(InputStep::FunctionCall {
                    kind: "function_call",
                    id: id.to_string(),
                    name: norm_name.clone(),
                    arguments: args,
                    signature: fc_sig,
                });
                call_id_to_name.insert(id.to_string(), norm_name.clone());
                pending_calls.push((id.to_string(), norm_name));
            }
            _ => {}
        }
    }

    flush_out(&mut out_buf, steps);
}

fn strip_data_url_prefix(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix("data:") {
        if let Some((_, b64)) = rest.split_once(',') {
            return b64.trim();
        }
    }
    trimmed
}

const MAX_TOOL_NAME_LEN: usize = 64;

fn short_tool_hash(orig: &str) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(orig.as_bytes());
    format!("{:02x}{:02x}{:02x}{:02x}", d[0], d[1], d[2], d[3])
}

/// 清洗工具名：只保留 `[a-zA-Z0-9_-]`，其余替换为 `_`；首字符保证为 ASCII 字母或 `_`；
/// 长度上限 64 字符（超长时截断前缀并附加确定性 8 位 SHA-256 哈希后缀）。
pub fn sanitize_tool_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 1);
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        return "_".to_string();
    }
    let first = out.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        out.insert(0, '_');
    }
    if out.len() > MAX_TOOL_NAME_LEN {
        let hash = short_tool_hash(name);
        let prefix_len = MAX_TOOL_NAME_LEN - 1 - hash.len();
        out.truncate(prefix_len);
        out.push('_');
        out.push_str(&hash);
    }
    out
}

fn register_tool_name(
    orig_name: &str,
    forward: &mut HashMap<String, String>,
    reverse: &mut HashMap<String, String>,
) -> String {
    if let Some(existing) = forward.get(orig_name) {
        return existing.clone();
    }
    let base = sanitize_tool_name(orig_name);
    let mut candidate = base.clone();
    if reverse.contains_key(&candidate) {
        let hash = short_tool_hash(orig_name);
        let prefix_len = base.len().min(MAX_TOOL_NAME_LEN - 1 - hash.len());
        candidate = format!("{}_{}", &base[..prefix_len], hash);
        let mut counter = 2u32;
        while reverse.contains_key(&candidate) {
            let suffix = format!("_{hash}_{counter}");
            let plen = base.len().min(MAX_TOOL_NAME_LEN.saturating_sub(suffix.len()));
            candidate = format!("{}{}", &base[..plen], suffix);
            counter += 1;
        }
    }
    forward.insert(orig_name.to_string(), candidate.clone());
    reverse.insert(candidate.clone(), orig_name.to_string());
    candidate
}

const SCHEMA_LITERAL_KEYS: &[&str] = &[
    "const",
    "default",
    "enum",
    "examples",
    "dependentRequired",
];

const SCHEMA_ALLOWED_TYPES: &[&str] = &[
    "string", "number", "integer", "boolean", "array", "object", "null",
];
const SCHEMA_STRING_KEYS: &[&str] = &["title", "description", "format", "pattern", "$ref"];
const SCHEMA_UINT_KEYS: &[&str] = &[
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "minProperties",
    "maxProperties",
];
const SCHEMA_BOOL_KEYS: &[&str] = &[
    "uniqueItems",
    "nullable",
    "readOnly",
    "writeOnly",
    "deprecated",
];
const SCHEMA_MAP_SUBSCHEMA_KEYS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];
const SCHEMA_SINGLE_SUBSCHEMA_KEYS: &[&str] = &[
    "propertyNames",
    "not",
    "if",
    "then",
    "else",
    "contains",
];
const SCHEMA_ARRAY_SUBSCHEMA_KEYS: &[&str] = &["anyOf", "oneOf", "allOf"];

/// 对齐 OpenCode v2.5.1 的 Gemini JSON Schema 纯白名单重建器（严禁黑名单删键透传）：
/// - 从空 `Map` 出发，仅按标准 JSON Schema 关键词白名单与类型校验显式重建；
/// - 未知键与 Anthropic 扩展字段（如 `$schema` / `$id` / `cache_control` / `strict` / `defer_loading` / `x-*`）天然剥离；
/// - 完整保留 root object 规范化、Draft-04 数值/tuple 翻译、`required` 对齐与自循环打断。
pub fn sanitize_gemini_schema(schema: &Value) -> Value {
    let Value::Object(src) = schema else {
        return json!({ "type": "object", "properties": {} });
    };
    let is_none_type = src.get("type").and_then(Value::as_str).is_none();
    let is_none_or_obj = matches!(
        src.get("type").and_then(Value::as_str),
        None | Some("object")
    );
    let drop_bare_not_null = is_none_or_obj
        && src.get("not").is_some_and(|v| {
            let cleaned = rebuild_schema_node(v);
            cleaned.as_object().is_some_and(|o| {
                o.len() == 1 && o.get("type").and_then(Value::as_str) == Some("null")
            })
        });
    let drop_bare_any_of_obj = is_none_type
        && src
            .get("anyOf")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|v| {
                    let cleaned = rebuild_schema_node(v);
                    cleaned.as_object().is_some_and(|o| {
                        o.len() == 1 && o.get("type").and_then(Value::as_str) == Some("object")
                    })
                })
            });

    let mut root = rebuild_schema_object(src, drop_bare_not_null, drop_bare_any_of_obj);
    root.insert("type".into(), json!("object"));
    break_self_cycles(Value::Object(root), None, false)
}

fn rebuild_schema_node(val: &Value) -> Value {
    match val {
        Value::Object(src) => Value::Object(rebuild_schema_object(src, false, false)),
        _ => json!({}),
    }
}

fn rebuild_schema_object(
    src: &Map<String, Value>,
    skip_not: bool,
    skip_any_of: bool,
) -> Map<String, Value> {
    let mut out = Map::new();

    // 1. type（严格白名单类型枚举）
    if let Some(ty) = src.get("type") {
        match ty {
            Value::String(s) if SCHEMA_ALLOWED_TYPES.contains(&s.as_str()) => {
                out.insert("type".into(), Value::String(s.clone()));
            }
            Value::Array(arr) => {
                let valid: Vec<Value> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| SCHEMA_ALLOWED_TYPES.contains(s))
                    .map(|s| Value::String(s.to_string()))
                    .collect();
                if !valid.is_empty() {
                    out.insert("type".into(), Value::Array(valid));
                }
            }
            _ => {}
        }
    }

    // 2. 字符串标量关键词白名单
    for &k in SCHEMA_STRING_KEYS {
        if let Some(Value::String(s)) = src.get(k) {
            out.insert(k.into(), Value::String(s.clone()));
        }
    }

    // 3. 数值边界关键词白名单 + Draft-04 boolean exclusiveMinimum/exclusiveMaximum 语义翻译
    let draft4_excl_min = src.get("exclusiveMinimum").and_then(Value::as_bool);
    if draft4_excl_min == Some(true) {
        if let Some(Value::Number(min_n)) = src.get("minimum") {
            out.insert("exclusiveMinimum".into(), Value::Number(min_n.clone()));
        }
    } else {
        if let Some(Value::Number(min_n)) = src.get("minimum") {
            out.insert("minimum".into(), Value::Number(min_n.clone()));
        }
        if let Some(Value::Number(ex_n)) = src.get("exclusiveMinimum") {
            out.insert("exclusiveMinimum".into(), Value::Number(ex_n.clone()));
        }
    }

    let draft4_excl_max = src.get("exclusiveMaximum").and_then(Value::as_bool);
    if draft4_excl_max == Some(true) {
        if let Some(Value::Number(max_n)) = src.get("maximum") {
            out.insert("exclusiveMaximum".into(), Value::Number(max_n.clone()));
        }
    } else {
        if let Some(Value::Number(max_n)) = src.get("maximum") {
            out.insert("maximum".into(), Value::Number(max_n.clone()));
        }
        if let Some(Value::Number(ex_n)) = src.get("exclusiveMaximum") {
            out.insert("exclusiveMaximum".into(), Value::Number(ex_n.clone()));
        }
    }

    if let Some(Value::Number(n)) = src.get("multipleOf") {
        out.insert("multipleOf".into(), Value::Number(n.clone()));
    }

    // 4. 非负整数关键词白名单
    for &k in SCHEMA_UINT_KEYS {
        if let Some(v) = src.get(k).and_then(Value::as_u64) {
            out.insert(k.into(), json!(v));
        }
    }

    // 5. 布尔关键词白名单
    for &k in SCHEMA_BOOL_KEYS {
        if let Some(Value::Bool(b)) = src.get(k) {
            out.insert(k.into(), Value::Bool(*b));
        }
    }

    // 6. 字面量关键词白名单（不做子 schema 递归改写）
    if let Some(v) = src.get("const") {
        out.insert("const".into(), v.clone());
    }
    if let Some(v) = src.get("default") {
        out.insert("default".into(), v.clone());
    }
    if let Some(Value::Array(arr)) = src.get("enum") {
        out.insert("enum".into(), Value::Array(arr.clone()));
    }
    if let Some(Value::Array(arr)) = src.get("examples") {
        out.insert("examples".into(), Value::Array(arr.clone()));
    }
    if let Some(Value::Object(dep_req)) = src.get("dependentRequired") {
        let mut rebuilt = Map::with_capacity(dep_req.len());
        for (dk, dv) in dep_req {
            if let Some(arr) = dv.as_array() {
                let cols: Vec<Value> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| Value::String(s.to_string()))
                    .collect();
                rebuilt.insert(dk.clone(), Value::Array(cols));
            }
        }
        if !rebuilt.is_empty() {
            out.insert("dependentRequired".into(), Value::Object(rebuilt));
        }
    }

    // 7. items / prefixItems / additionalItems（Draft-04 tuple 语义翻译 + 白名单重建）
    match src.get("items") {
        Some(Value::Array(tuple_items)) => {
            let rebuilt_tuple: Vec<Value> = tuple_items.iter().map(rebuild_schema_node).collect();
            out.insert("prefixItems".into(), Value::Array(rebuilt_tuple));
            match src.get("additionalItems") {
                Some(Value::Bool(b)) => {
                    out.insert("items".into(), Value::Bool(*b));
                }
                Some(v @ Value::Object(_)) => {
                    out.insert("items".into(), rebuild_schema_node(v));
                }
                _ => {}
            }
        }
        Some(Value::Bool(b)) => {
            out.insert("items".into(), Value::Bool(*b));
            if let Some(Value::Array(p_items)) = src.get("prefixItems") {
                out.insert(
                    "prefixItems".into(),
                    Value::Array(p_items.iter().map(rebuild_schema_node).collect()),
                );
            }
        }
        Some(v @ Value::Object(_)) => {
            out.insert("items".into(), rebuild_schema_node(v));
            if let Some(Value::Array(p_items)) = src.get("prefixItems") {
                out.insert(
                    "prefixItems".into(),
                    Value::Array(p_items.iter().map(rebuild_schema_node).collect()),
                );
            }
        }
        _ => {
            if let Some(Value::Array(p_items)) = src.get("prefixItems") {
                out.insert(
                    "prefixItems".into(),
                    Value::Array(p_items.iter().map(rebuild_schema_node).collect()),
                );
            }
        }
    }

    // 8. additionalProperties（支持 bool 或子 schema 白名单重建）
    match src.get("additionalProperties") {
        Some(Value::Bool(b)) => {
            out.insert("additionalProperties".into(), Value::Bool(*b));
        }
        Some(v @ Value::Object(_)) => {
            out.insert("additionalProperties".into(), rebuild_schema_node(v));
        }
        _ => {}
    }

    // 9. 单子 schema 关键词白名单
    for &k in SCHEMA_SINGLE_SUBSCHEMA_KEYS {
        if skip_not && k == "not" {
            continue;
        }
        if let Some(v @ Value::Object(_)) = src.get(k) {
            out.insert(k.into(), rebuild_schema_node(v));
        }
    }

    // 10. 数组子 schema 关键词白名单
    for &k in SCHEMA_ARRAY_SUBSCHEMA_KEYS {
        if skip_any_of && k == "anyOf" {
            continue;
        }
        if let Some(Value::Array(arr)) = src.get(k) {
            let branches: Vec<Value> = arr
                .iter()
                .filter(|x| x.is_object())
                .map(rebuild_schema_node)
                .collect();
            if !branches.is_empty() {
                out.insert(k.into(), Value::Array(branches));
            }
        }
    }

    // 11. 映射型子 schema 关键词白名单（properties / patternProperties / $defs / definitions / dependentSchemas）
    for &k in SCHEMA_MAP_SUBSCHEMA_KEYS {
        if let Some(Value::Object(sub)) = src.get(k) {
            let mut cleaned = Map::with_capacity(sub.len());
            for (sk, sv) in sub {
                cleaned.insert(sk.clone(), rebuild_schema_node(sv));
            }
            out.insert(k.into(), Value::Object(cleaned));
        }
    }

    // 12. dependencies（Draft-04/07：支持字符串数组或子 schema）
    if let Some(Value::Object(deps)) = src.get("dependencies") {
        let mut rebuilt = Map::with_capacity(deps.len());
        for (dk, dv) in deps {
            match dv {
                Value::Array(arr) => {
                    let cols: Vec<Value> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|s| Value::String(s.to_string()))
                        .collect();
                    rebuilt.insert(dk.clone(), Value::Array(cols));
                }
                Value::Object(_) => {
                    rebuilt.insert(dk.clone(), rebuild_schema_node(dv));
                }
                _ => {}
            }
        }
        if !rebuilt.is_empty() {
            out.insert("dependencies".into(), Value::Object(rebuilt));
        }
    }

    // 13. required（仅在存在 properties 时保留且严格过滤为已声明属性名，空数组省略）
    if let Some(Value::Object(props)) = out.get("properties") {
        let prop_keys: HashSet<&str> = props.keys().map(String::as_str).collect();
        if let Some(Value::Array(req)) = src.get("required") {
            let valid_req: Vec<Value> = req
                .iter()
                .filter_map(Value::as_str)
                .filter(|k| prop_keys.contains(k))
                .map(|k| Value::String(k.to_string()))
                .collect();
            if !valid_req.is_empty() {
                out.insert("required".into(), Value::Array(valid_req));
            }
        }
    }

    out
}

fn is_self_ref_str(ref_str: &str, current_def: Option<&str>) -> bool {
    match current_def {
        None => ref_str == "#",
        Some(def_path) => ref_str == def_path,
    }
}

fn is_direct_self_ref(val: &Value, current_def: Option<&str>) -> bool {
    val.as_object()
        .and_then(|m| m.get("$ref"))
        .and_then(Value::as_str)
        .is_some_and(|r| is_self_ref_str(r, current_def))
}

fn contains_mandatory_self_ref(val: &Value, current_def: Option<&str>) -> bool {
    match val {
        Value::Array(arr) => arr
            .iter()
            .any(|v| contains_mandatory_self_ref(v, current_def)),
        Value::Object(map) => {
            if let Some(r) = map.get("$ref").and_then(Value::as_str) {
                if is_self_ref_str(r, current_def) {
                    return true;
                }
            }
            let required_set: HashSet<&str> = map
                .get("required")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let min_items = map.get("minItems").and_then(Value::as_u64).unwrap_or(0);
            for (k, v) in map {
                if SCHEMA_LITERAL_KEYS.contains(&k.as_str()) {
                    continue;
                }
                match k.as_str() {
                    "$defs" | "definitions" => continue,
                    "properties" => {
                        if let Some(props) = v.as_object() {
                            for (pk, pv) in props {
                                if required_set.contains(pk.as_str())
                                    && contains_mandatory_self_ref(pv, current_def)
                                {
                                    return true;
                                }
                            }
                        }
                    }
                    "items" => {
                        if min_items > 0 && contains_mandatory_self_ref(v, current_def) {
                            return true;
                        }
                    }
                    "prefixItems" => {
                        if let Some(arr) = v.as_array() {
                            for (idx, elem) in arr.iter().enumerate() {
                                if (idx as u64) < min_items
                                    && contains_mandatory_self_ref(elem, current_def)
                                {
                                    return true;
                                }
                            }
                        }
                    }
                    "anyOf" | "oneOf" => {
                        if let Some(arr) = v.as_array() {
                            if !arr.is_empty()
                                && arr
                                    .iter()
                                    .all(|b| contains_mandatory_self_ref(b, current_def))
                            {
                                return true;
                            }
                        }
                    }
                    _ => {
                        if contains_mandatory_self_ref(v, current_def) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        _ => false,
    }
}

fn break_self_cycles(val: Value, current_def: Option<&str>, passed_optional: bool) -> Value {
    match val {
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .map(|v| break_self_cycles(v, current_def, passed_optional))
                .collect(),
        ),
        Value::Object(map) => {
            if let Some(ref_str) = map.get("$ref").and_then(Value::as_str) {
                if is_self_ref_str(ref_str, current_def) && !passed_optional {
                    return json!({});
                }
            }

            let required_set: HashSet<String> = map
                .get("required")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let min_items = map.get("minItems").and_then(Value::as_u64).unwrap_or(0);
            let array_non_empty = min_items > 0;

            let mut rebuilt = Map::with_capacity(map.len());
            for (k, v) in map {
                if SCHEMA_LITERAL_KEYS.contains(&k.as_str()) {
                    rebuilt.insert(k, v);
                    continue;
                }
                let new_v = match k.as_str() {
                    "properties" => {
                        if let Value::Object(props) = v {
                            let mut np = Map::with_capacity(props.len());
                            for (pk, pv) in props {
                                let opt = passed_optional || !required_set.contains(&pk);
                                np.insert(pk, break_self_cycles(pv, current_def, opt));
                            }
                            Value::Object(np)
                        } else {
                            v
                        }
                    }
                    "items" => {
                        let opt = passed_optional || !array_non_empty;
                        break_self_cycles(v, current_def, opt)
                    }
                    "prefixItems" => {
                        if let Value::Array(items) = v {
                            Value::Array(
                                items
                                    .into_iter()
                                    .enumerate()
                                    .map(|(idx, elem)| {
                                        let opt = passed_optional || (idx as u64) >= min_items;
                                        break_self_cycles(elem, current_def, opt)
                                    })
                                    .collect(),
                            )
                        } else {
                            v
                        }
                    }
                    "anyOf" | "oneOf" => {
                        if let Value::Array(branches) = v {
                            let has_non_cyclic = branches
                                .iter()
                                .any(|b| !contains_mandatory_self_ref(b, current_def));
                            let opt = passed_optional || has_non_cyclic;
                            Value::Array(
                                branches
                                    .into_iter()
                                    .map(|b| {
                                        if is_direct_self_ref(&b, current_def) && !passed_optional {
                                            json!({})
                                        } else {
                                            break_self_cycles(b, current_def, opt)
                                        }
                                    })
                                    .collect(),
                            )
                        } else {
                            v
                        }
                    }
                    "$defs" | "definitions" => {
                        if let Value::Object(defs) = v {
                            let mut nd = Map::with_capacity(defs.len());
                            for (dk, dv) in defs {
                                let def_ref = format!("#/{k}/{dk}");
                                nd.insert(dk, break_self_cycles(dv, Some(&def_ref), false));
                            }
                            Value::Object(nd)
                        } else {
                            v
                        }
                    }
                    _ => break_self_cycles(v, current_def, passed_optional),
                };
                rebuilt.insert(k, new_v);
            }
            Value::Object(rebuilt)
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::resolve_model;

    #[test]
    fn converts_anthropic_request_with_ordered_json_and_thinking_bound_signature() {
        let key = sig::key_for_account_model("acc-demo", "gemini-4-hydrogen");
        let wrapped = sig::wrap_with_thinking(
            &key,
            "Checking file",
            &sig::Payload {
                sig: "sig-thought-1".into(),
                call_sigs: BTreeMap::new(),
            },
        );
        let req = json!({
            "model": "gemini-4-hydrogen",
            "max_tokens": 8192,
            "temperature": 0.7,
            "top_p": 0.9,
            "system": [{"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1; cch=abcde;\nYou are helpful."}],
            "tools": [{
                "name": "mcp.read_file",
                "description": "Read a file",
                "input_schema": {
                    "properties": {
                        "path": {"type": "string"},
                        "depth": {"type": "integer", "minimum": 0, "exclusiveMinimum": true}
                    },
                    "required": ["path", "ghost_field"]
                }
            }],
            "tool_choice": {"type": "tool", "name": "mcp.read_file"},
            "messages": [
                {"role": "user", "content": "Read foo.rs"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Checking file", "signature": wrapped},
                    {"type": "tool_use", "id": "call_1", "name": "mcp.read_file", "input": {"path": "foo.rs"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "fn main() {}"}
                ]}
            ]
        });

        let resolved = resolve_model(&req).unwrap();
        let tr = anthropic_to_interactions(&req, &resolved, &key).unwrap();
        let b = &tr.body;

        assert_eq!(b["model"], "gemini-4-hydrogen");
        assert_eq!(b["store"], false);
        assert_eq!(b["stream"], true);
        // S2: rolling billing header stripped from system_instruction
        assert_eq!(b["system_instruction"], "You are helpful.");
        assert!(!tr.has_stop_sequences);
        assert!(!tr.low_max_tokens);

        // S4: body_json 严格对齐真实 OpenCode 2.5.1（GoogleInteractions.fromRequest）字段插入序
        let p_model = tr.body_json.find("\"model\"").unwrap();
        let p_input = tr.body_json.find("\"input\"").unwrap();
        let p_stream = tr.body_json.find("\"stream\"").unwrap();
        let p_store = tr.body_json.find("\"store\"").unwrap();
        let p_sys = tr.body_json.find("\"system_instruction\"").unwrap();
        let p_tools = tr.body_json.find("\"tools\"").unwrap();
        let p_gcfg = tr.body_json.find("\"generation_config\"").unwrap();
        assert!(
            p_model < p_input
                && p_input < p_stream
                && p_stream < p_store
                && p_store < p_sys
                && p_sys < p_tools
                && p_tools < p_gcfg,
            "top-level JSON order must match OpenCode 2.5.1 (model, input, stream, store, system_instruction, tools, generation_config): {}",
            tr.body_json
        );
        // generation_config 字段序同样严格对齐 OpenCode 2.5.1
        let gcfg_slice = &tr.body_json[p_gcfg..];
        let p_max = gcfg_slice.find("\"max_output_tokens\"").unwrap();
        let p_tl = gcfg_slice.find("\"thinking_level\"").unwrap();
        let p_ts = gcfg_slice.find("\"thinking_summaries\"").unwrap();
        assert!(
            p_max < p_tl && p_tl < p_ts,
            "generation_config order must match OpenCode 2.5.1: {gcfg_slice}"
        );
        // Inside step object, "type" appears FIRST (not last as in BTreeMap)
        assert!(
            tr.body_json.contains(r#"{"type":"user_input","content":[{"type":"text","text":"Read foo.rs"}]}"#),
            "step objects must emit type first: {}",
            tr.body_json
        );

        let steps = b["input"].as_array().unwrap();
        assert_eq!(steps[0]["type"], "user_input");
        assert_eq!(steps[1]["type"], "thought");
        assert_eq!(steps[1]["signature"], "sig-thought-1");
        assert_eq!(steps[2]["type"], "function_call");
        assert_eq!(steps[2]["name"], "mcp_read_file");
        assert!(steps[2].get("signature").is_none());
        assert_eq!(steps[3]["type"], "function_result");
        assert_eq!(steps[3]["name"], "mcp_read_file");
    }

    #[test]
    fn tampered_thinking_text_fails_signature_verification_and_is_dropped() {
        let key = sig::key_for_account_model("acc-demo", "gemini-4-hydrogen");
        let wrapped = sig::wrap_with_thinking(
            &key,
            "Original thinking",
            &sig::Payload {
                sig: "sig-thought-1".into(),
                call_sigs: BTreeMap::new(),
            },
        );
        let req = json!({
            "model": "gemini-4-hydrogen",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Tampered thinking!", "signature": wrapped},
                    {"type": "text", "text": "hello"}
                ]},
                {"role": "user", "content": "next"}
            ]
        });
        let tr = anthropic_to_interactions(&req, &resolve_model(&req).unwrap(), &key).unwrap();
        let steps = tr.body["input"].as_array().unwrap();
        assert!(
            steps.iter().all(|s| s["type"] != "thought"),
            "tampered thinking must fail AEAD AAD check and be dropped"
        );
    }

    #[test]
    fn mime_allowlist_blocks_arbitrary_media_type_and_stop_sequences_capped_at_5() {
        let key = sig::key_for_account_model("acc-1", "gemini-4-carbon");

        // C1: Malicious media_type attempting HTTP 400 echo injection MUST be rejected before upstream!
        for bad_mime in [
            "unsupported client",
            "image/png; pilot ended",
            "application/x-evil",
            "dpop required",
        ] {
            let req_img = json!({
                "model": "gemini-4-carbon",
                "messages": [{
                    "role": "user",
                    "content": [{
                        "type": "image",
                        "source": {"type": "base64", "media_type": bad_mime, "data": "aGVsbG8="}
                    }]
                }]
            });
            let err = anthropic_to_interactions(&req_img, &resolve_model(&req_img).unwrap(), &key)
                .expect_err("invalid image media_type must be rejected");
            assert_eq!(err.kind, gw_core::error::UpstreamErrorKind::BadRequest);

            let req_doc = json!({
                "model": "gemini-4-carbon",
                "messages": [{
                    "role": "user",
                    "content": [{
                        "type": "document",
                        "source": {"type": "base64", "media_type": bad_mime, "data": "aGVsbG8="}
                    }]
                }]
            });
            let err2 = anthropic_to_interactions(&req_doc, &resolve_model(&req_doc).unwrap(), &key)
                .expect_err("invalid document media_type must be rejected");
            assert_eq!(err2.kind, gw_core::error::UpstreamErrorKind::BadRequest);
        }

        // Valid MIME + >5 stop_sequences + low max_tokens
        let req_ok = json!({
            "model": "gemini-4-carbon",
            "max_tokens": 8,
            "stop_sequences": ["s1", "s2", "s3", "s4", "s5", "s6", "s7"],
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "IMAGE/JPG", "data": "aGVsbG8="}},
                    {"type": "document", "source": {"type": "base64", "media_type": "text/plain; charset=utf-8", "data": "aGVsbG8="}}
                ]
            }]
        });
        let tr = anthropic_to_interactions(&req_ok, &resolve_model(&req_ok).unwrap(), &key).unwrap();
        assert!(tr.has_stop_sequences);
        assert!(tr.low_max_tokens);
        assert_eq!(
            tr.body["generation_config"]["stop_sequences"],
            json!(["s1", "s2", "s3", "s4", "s5"]),
            "stop_sequences must be capped at 5"
        );
        let parts = tr.body["input"][0]["content"].as_array().unwrap();
        assert_eq!(parts[0]["mime_type"], "image/jpeg");
        assert_eq!(parts[1]["mime_type"], "text/plain");
    }

    #[test]
    fn developer_role_empty_tool_id_cache_control_strip_neutral_placeholders_and_call_sig_cache() {
        let key = sig::key_for_account_model("acc-1", "gemini-4-neon");
        let cache = CallSigCache::default();
        let scope = CallSigScope {
            account_id: "acc-1".into(),
            upstream_model: "gemini-4-neon".into(),
            ..Default::default()
        };
        cache.put_scoped(
            &scope,
            "ls",
            "call_cached",
            sig::CachedCallSig {
                thought_sig: Some("real-thought-sig-from-cache".into()),
                call_sig: Some("real-call-sig-from-cache".into()),
            },
        );

        let req = json!({
            "model": "gemini-4-neon",
            "thinking": {"type": "disabled"},
            "messages": [
                {"role": "developer", "content": "Be concise."},
                {"role": "user", "content": "(空)"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "   ", "name": "bad_empty", "input": {}},
                    {"type": "tool_use", "id": "call_cached", "name": "ls", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_cached", "content": {"data": "ok", "cache_control": {"type": "ephemeral"}}}
                ]}
            ]
        });
        let resolved = resolve_model(&req).unwrap();
        let tr = anthropic_to_interactions_with_sigs(
            &req,
            &resolved,
            &key,
            Some("acc-1"),
            Some(&cache),
        )
        .unwrap();

        // Leading developer role merged into system_instruction
        assert_eq!(tr.body["system_instruction"], "Be concise.");
        // Never emit Chinese "(空)"
        assert!(!tr.body_json.contains("(空)"));
        assert!(!tr.body_json.contains("Tool result missing"));
        assert!(!tr.body_json.contains("(no tool output)"));
        assert!(!tr.body_json.contains("[Tool Result"));
        // Nested cache_control stripped from tool_result object
        assert!(!tr.body_json.contains("cache_control"));

        let steps = tr.body["input"].as_array().unwrap();
        // Empty tool_use.id skipped; real signatures restored from CallSigCache (NO skip_thought_signature_validator!)
        assert!(!tr.body_json.contains(SKIP_THOUGHT_SIG));
        assert!(steps.iter().any(|s| s["type"] == "thought" && s["signature"] == "real-thought-sig-from-cache"));
        let fc = steps.iter().find(|s| s["type"] == "function_call").unwrap();
        assert_eq!(fc["id"], "call_cached");
        assert_eq!(fc["signature"], "real-call-sig-from-cache");
    }

    #[test]
    fn injects_skip_thought_signature_validator_for_unsigned_tool_calls() {
        let key = sig::key_for_refresh_token("rt-demo");
        let req = json!({
            "model": "gemini-4-neon",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_x", "name": "ls", "input": {}}
                ]},
                {"role": "user", "content": "next"}
            ]
        });
        let resolved = resolve_model(&req).unwrap();
        let tr = anthropic_to_interactions(&req, &resolved, &key).unwrap();
        let steps = tr.body["input"].as_array().unwrap();
        assert_eq!(steps[1]["type"], "function_call");
        assert_eq!(steps[1]["signature"], SKIP_THOUGHT_SIG);
        assert_eq!(steps[2]["type"], "function_result");
        assert_eq!(steps[2]["result"], "cancelled");
        assert_eq!(steps[2]["is_error"], true);
    }

    #[test]
    fn user_message_text_before_tool_result_does_not_duplicate_function_result() {
        let key = sig::key_for_refresh_token("rt-demo");
        let req = json!({
            "model": "gemini-4-carbon",
            "messages": [
                {"role": "user", "content": "run"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "c1", "name": "ls", "input": {}},
                    {"type": "tool_use", "id": "c2", "name": "pwd", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "text", "text": "Here is output"},
                    {"type": "tool_result", "tool_use_id": "c1", "content": "file.rs"}
                ]}
            ]
        });
        let resolved = resolve_model(&req).unwrap();
        let tr = anthropic_to_interactions(&req, &resolved, &key).unwrap();
        let steps = tr.body["input"].as_array().unwrap();
        let frs: Vec<&Value> = steps.iter().filter(|s| s["type"] == "function_result").collect();
        assert_eq!(frs.len(), 2);
        assert_eq!(frs[0]["call_id"], "c1");
        assert_eq!(frs[0]["result"], "file.rs");
        assert!(frs[0].get("is_error").is_none());
        assert_eq!(frs[1]["call_id"], "c2");
        assert_eq!(frs[1]["is_error"], true);
        assert_eq!(steps.last().unwrap()["type"], "user_input");
    }

    #[test]
    fn tool_name_sanitization_leading_char_length_and_collision_bijection() {
        let key = sig::key_for_refresh_token("rt-demo");
        let long_a = format!("1{}", "a".repeat(80));
        let long_b = format!("1{}b", "a".repeat(79));
        let req = json!({
            "model": "gemini-4-carbon",
            "tools": [
                {"name": "mcp.foo", "input_schema": {"type": "object"}},
                {"name": "mcp_foo", "input_schema": {"type": "object"}},
                {"name": "-dash", "input_schema": {"type": "object"}},
                {"name": long_a, "input_schema": {"type": "object"}},
                {"name": long_b, "input_schema": {"type": "object"}}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        });
        let resolved = resolve_model(&req).unwrap();
        let tr = anthropic_to_interactions(&req, &resolved, &key).unwrap();
        let tools = tr.body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 5);
        assert_eq!(tr.tool_name_reverse.len(), 5);

        let mut seen = HashSet::new();
        for t in tools {
            let n = t["name"].as_str().unwrap();
            assert!(n.len() <= 64);
            let first = n.as_bytes()[0];
            assert!(first.is_ascii_alphabetic() || first == b'_');
            assert!(seen.insert(n.to_string()));
            assert!(tr.tool_name_reverse.contains_key(n));
        }
    }

    #[test]
    fn tool_choice_gated_on_tools_and_thinking_summaries_none_and_non_empty_input() {
        let key = sig::key_for_refresh_token("rt-demo");
        let req = json!({
            "model": "gemini-4-carbon",
            "thinking": {"type": "disabled"},
            "tools": [{"name": "web_search", "type": "web_search_20250305"}],
            "tool_choice": {"type": "auto"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let resolved = resolve_model(&req).unwrap();
        let tr = anthropic_to_interactions(&req, &resolved, &key).unwrap();
        assert!(tr.body.get("tools").is_none());
        assert!(tr.body["generation_config"].get("tool_choice").is_none());
        assert_eq!(tr.body["generation_config"]["thinking_summaries"], "none");

        let req2 = json!({
            "model": "gemini-4-carbon",
            "tools": [{"name": "real_tool", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "tool", "name": "ghost_tool"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let tr2 = anthropic_to_interactions(&req2, &resolve_model(&req2).unwrap(), &key).unwrap();
        assert!(tr2.body["generation_config"].get("tool_choice").is_none());

        let req_empty = json!({
            "model": "gemini-4-carbon",
            "messages": [{"role": "user", "content": [{"type": "text", "text": ""}]}]
        });
        let err = anthropic_to_interactions(&req_empty, &resolve_model(&req_empty).unwrap(), &key)
            .expect_err("empty input must return BadRequest");
        assert_eq!(err.kind, gw_core::error::UpstreamErrorKind::BadRequest);
    }

    #[test]
    fn schema_sanitizer_root_type_empty_required_literals_prefix_items_and_union_branches() {
        let schema = json!({
            "type": ["object", "null"],
            "properties": {
                "a": {"type": "string"}
            },
            "required": ["nonexistent"],
            "default": {"$ref": "#"},
            "examples": [{"$ref": "#"}],
            "const": {"$ref": "#"},
            "$defs": {
                "TupleNode": {
                    "type": "array",
                    "minItems": 1,
                    "items": [{"type": "string"}, {"$ref": "#/$defs/TupleNode"}]
                },
                "Tree": {
                    "oneOf": [
                        {"type": "string"},
                        {
                            "type": "object",
                            "properties": {"next": {"$ref": "#/$defs/Tree"}},
                            "required": ["next"]
                        }
                    ]
                },
                "InfiniteLoop": {
                    "anyOf": [
                        {
                            "type": "object",
                            "properties": {"a": {"$ref": "#/$defs/InfiniteLoop"}},
                            "required": ["a"]
                        },
                        {
                            "type": "object",
                            "properties": {"b": {"$ref": "#/$defs/InfiniteLoop"}},
                            "required": ["b"]
                        }
                    ]
                }
            }
        });
        let out = sanitize_gemini_schema(&schema);
        assert_eq!(out["type"], "object");
        assert!(out.get("required").is_none());
        assert_eq!(out["default"], json!({"$ref": "#"}));
        assert_eq!(out["examples"], json!([{"$ref": "#"}]));
        assert_eq!(out["const"], json!({"$ref": "#"}));
        assert_eq!(
            out["$defs"]["TupleNode"]["prefixItems"][1],
            json!({"$ref": "#/$defs/TupleNode"})
        );
        assert_eq!(out["$defs"]["Tree"]["oneOf"][0], json!({"type": "string"}));
        assert_eq!(
            out["$defs"]["Tree"]["oneOf"][1]["properties"]["next"],
            json!({"$ref": "#/$defs/Tree"})
        );
        assert_eq!(
            out["$defs"]["InfiniteLoop"]["anyOf"][0]["properties"]["a"],
            json!({})
        );
        assert_eq!(
            out["$defs"]["InfiniteLoop"]["anyOf"][1]["properties"]["b"],
            json!({})
        );
    }

    #[test]
    fn orphan_duplicate_empty_and_split_tool_results_handled_safely() {
        let key = sig::key_for_refresh_token("rt-demo");

        let req_split = json!({
            "model": "gemini-4-carbon",
            "messages": [
                {"role": "user", "content": "run two"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "c1", "name": "ls", "input": {}},
                    {"type": "tool_use", "id": "c2", "name": "pwd", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "c1", "content": "a.rs"}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "c2", "content": "/work"}
                ]}
            ]
        });
        let tr_split =
            anthropic_to_interactions(&req_split, &resolve_model(&req_split).unwrap(), &key)
                .unwrap();
        let steps_split = tr_split.body["input"].as_array().unwrap();
        let frs: Vec<&Value> = steps_split
            .iter()
            .filter(|s| s["type"] == "function_result")
            .collect();
        assert_eq!(frs.len(), 2);
        assert_eq!(frs[0]["call_id"], "c1");
        assert_eq!(frs[0]["result"], "a.rs");
        assert_eq!(frs[1]["call_id"], "c2");
        assert_eq!(frs[1]["result"], "/work");

        let req_bad = json!({
            "model": "gemini-4-carbon",
            "messages": [
                {"role": "user", "content": "start"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "c1", "name": "ls", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "c1", "content": null},
                    {"type": "tool_result", "tool_use_id": "c1", "content": "dup payload"},
                    {"type": "tool_result", "tool_use_id": "orphan_9", "is_error": true, "content": "boom"},
                    {"type": "tool_result", "tool_use_id": "", "content": "no id output"}
                ]}
            ]
        });
        let tr_bad =
            anthropic_to_interactions(&req_bad, &resolve_model(&req_bad).unwrap(), &key).unwrap();
        let steps_bad = tr_bad.body["input"].as_array().unwrap();
        let frs_bad: Vec<&Value> = steps_bad
            .iter()
            .filter(|s| s["type"] == "function_result")
            .collect();
        assert_eq!(frs_bad.len(), 1);
        assert_eq!(frs_bad[0]["call_id"], "c1");
        assert_eq!(frs_bad[0]["result"], "ok");

        let last = steps_bad.last().unwrap();
        assert_eq!(last["type"], "user_input");
        let texts: Vec<&str> = last["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect();
        assert_eq!(texts.len(), 3);
        assert!(texts[0].contains("dup payload"));
        assert!(texts[1].contains("error") && texts[1].contains("boom"));
        assert!(texts[2].contains("no id output"));
    }

    #[test]
    fn schema_strips_dollar_schema_dollar_id_and_dangling_required() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/root.schema.json",
            "type": "object",
            "required": ["missing_prop"],
            "$defs": {
                "Sub": {
                    "$schema": "http://json-schema.org/draft-07/schema#",
                    "$id": "sub",
                    "type": "object",
                    "required": ["also_dangling"]
                }
            }
        });
        let out = sanitize_gemini_schema(&schema);
        assert!(out.get("$schema").is_none());
        assert!(out.get("$id").is_none());
        assert!(out.get("required").is_none());
        assert!(out["$defs"]["Sub"].get("$schema").is_none());
        assert!(out["$defs"]["Sub"].get("$id").is_none());
        assert!(out["$defs"]["Sub"].get("required").is_none());

        let prop_named_id = json!({
            "$id": "meta-id",
            "type": "object",
            "properties": {
                "$id": {"type": "string", "$schema": "strip-me"}
            },
            "required": ["$id"]
        });
        let out2 = sanitize_gemini_schema(&prop_named_id);
        assert!(out2.get("$id").is_none());
        assert!(out2["properties"].get("$id").is_some());
        assert!(out2["properties"]["$id"].get("$schema").is_none());
        assert_eq!(out2["required"], json!(["$id"]));
    }

    #[test]
    fn filters_empty_base64_media_and_deduplicates_tools() {
        let key = sig::key_for_refresh_token("rt-demo");
        let req = json!({
            "model": "gemini-4-carbon",
            "tools": [
                {"name": "dup_tool", "description": "first", "input_schema": {"type": "object"}},
                {"name": "other_tool", "description": "other", "input_schema": {"type": "object"}},
                {"name": "dup_tool", "description": "second", "input_schema": {"type": "object"}}
            ],
            "messages": [
                {"role": "user", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "   "}},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "data:image/png;base64, "}},
                    {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": ""}},
                    {"type": "text", "text": "hello"}
                ]}
            ]
        });
        let tr = anthropic_to_interactions(&req, &resolve_model(&req).unwrap(), &key).unwrap();
        let tools = tr.body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "dup_tool");
        assert_eq!(tools[0]["description"], "second");
        assert_eq!(tools[1]["name"], "other_tool");

        let parts = tr.body["input"][0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "hello");
    }

    #[test]
    fn cross_model_switch_rejects_prior_model_signature_and_falls_back_to_skip_sentinel() {
        let neon_key = sig::key_for_account_model("acc-same", "gemini-4-neon");
        let mut neon_call_sigs = BTreeMap::new();
        neon_call_sigs.insert("call_1".into(), "neon-call-sig".into());
        let neon_wrapped = sig::wrap_with_thinking(
            &neon_key,
            "neon reasoning",
            &sig::Payload {
                sig: "neon-thought-sig".into(),
                call_sigs: neon_call_sigs,
            },
        );

        let build_req = |model: &str| {
            json!({
                "model": model,
                "messages": [
                    {"role": "user", "content": "check file"},
                    {"role": "assistant", "content": [
                        {"type": "thinking", "thinking": "neon reasoning", "signature": neon_wrapped},
                        {"type": "tool_use", "id": "call_1", "name": "ls", "input": {}}
                    ]},
                    {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "call_1", "content": "main.rs"}
                    ]}
                ]
            })
        };

        let req_same_family = build_req("gemini-4-neon-low");
        let resolved_same = resolve_model(&req_same_family).unwrap();
        let key_same = sig::key_for_account_model("acc-same", resolved_same.upstream_model);
        let tr_same = anthropic_to_interactions(&req_same_family, &resolved_same, &key_same).unwrap();
        let steps_same = tr_same.body["input"].as_array().unwrap();
        assert_eq!(steps_same[1]["type"], "thought");
        assert_eq!(steps_same[1]["signature"], "neon-thought-sig");
        assert_eq!(steps_same[2]["type"], "function_call");
        assert_eq!(steps_same[2]["signature"], "neon-call-sig");

        for target_model in ["gemini-4-hydrogen", "gemini-4-carbon"] {
            let req_other = build_req(target_model);
            let resolved_other = resolve_model(&req_other).unwrap();
            let key_other = sig::key_for_account_model("acc-same", resolved_other.upstream_model);
            let tr_other =
                anthropic_to_interactions(&req_other, &resolved_other, &key_other).unwrap();
            let steps_other = tr_other.body["input"].as_array().unwrap();
            assert!(steps_other.iter().all(|s| s["type"] != "thought"));
            let fc = steps_other
                .iter()
                .find(|s| s["type"] == "function_call")
                .expect("function_call step");
            assert_eq!(fc["signature"], SKIP_THOUGHT_SIG);
        }
    }

    #[test]
    fn mid_turn_developer_message_does_not_cancel_pending_tool_calls() {
        let key = sig::key_for_account_model("acc-m11", "gemini-4-hydrogen");
        let req = json!({
            "model": "gemini-4-hydrogen",
            "messages": [
                {"role": "user", "content": "read file"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_read_1", "name": "read_file", "input": {"path": "a.rs"}}
                ]},
                {"role": "developer", "content": "Reminder: cite line numbers."},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_read_1", "content": "fn main() {}"}
                ]}
            ]
        });
        let resolved = resolve_model(&req).unwrap();
        let tr = anthropic_to_interactions(&req, &resolved, &key).unwrap();
        let steps = tr.body["input"].as_array().unwrap();

        // Expect: user_input -> function_call -> real function_result (NOT cancelled!) -> deferred developer user_input
        assert_eq!(steps[0]["type"], "user_input");
        assert_eq!(steps[1]["type"], "function_call");
        assert_eq!(steps[1]["id"], "call_read_1");
        assert_eq!(steps[2]["type"], "function_result");
        assert_eq!(steps[2]["call_id"], "call_read_1");
        assert_eq!(steps[2]["result"], "fn main() {}");
        assert!(steps[2].get("is_error").is_none());
        assert_eq!(steps[3]["type"], "user_input");
        assert_eq!(steps[3]["content"][0]["text"], "Reminder: cite line numbers.");
        assert!(
            !tr.body_json.contains("cancelled"),
            "valid pending tool call must NOT be prematurely cancelled: {}",
            tr.body_json
        );
    }

    #[test]
    fn legacy_gplan1_and_eg1_mixed_resumed_session_preserves_thoughts_without_skip_sentinel() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        use ring::hmac;

        let make_gplan1 = |rt: &str, model: &str, p: &sig::Payload| -> String {
            let lk = sig::legacy_gplan1_key(rt, model).unwrap();
            let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(p).unwrap());
            let mac = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &lk), body.as_bytes());
            format!(
                "{}{body}.{}",
                sig::LEGACY_PREFIX,
                URL_SAFE_NO_PAD.encode(&mac.as_ref()[..16])
            )
        };

        let rt = "rt-resumed-1";
        let model = "gemini-4-neon";
        let aead_key = sig::key_for_account_model("acc-resumed", model);
        let legacy_key = sig::legacy_gplan1_key(rt, model).unwrap();

        let mut legacy_call_sigs = BTreeMap::new();
        legacy_call_sigs.insert("call_old".into(), "google-fc-sig-old".into());
        let old_sig = make_gplan1(
            rt,
            model,
            &sig::Payload {
                sig: "google-thought-sig-old".into(),
                call_sigs: legacy_call_sigs,
            },
        );
        let new_sig = sig::wrap_with_thinking(
            &aead_key,
            "new turn thought",
            &sig::Payload {
                sig: "google-thought-sig-new".into(),
                call_sigs: BTreeMap::new(),
            },
        );
        let wrong_model_old_sig = make_gplan1(
            rt,
            "gemini-4-hydrogen",
            &sig::Payload {
                sig: "wrong-model-sig".into(),
                call_sigs: BTreeMap::new(),
            },
        );

        let req = json!({
            "model": model,
            "max_tokens": 8192,
            "temperature": 0.5,
            "top_p": 0.9,
            "stop_sequences": ["END"],
            "tools": [{"name": "ls", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "auto"},
            "messages": [
                {"role": "user", "content": "turn 1"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "old turn thought", "signature": old_sig},
                    {"type": "tool_use", "id": "call_old", "name": "ls", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_old", "content": "a.rs"}
                ]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "new turn thought", "signature": new_sig},
                    {"type": "tool_use", "id": "call_new", "name": "ls", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_new", "content": "b.rs"}
                ]}
            ]
        });
        let resolved = resolve_model(&req).unwrap();
        let tr = anthropic_to_interactions_with_scope_and_legacy(
            &req,
            &resolved,
            &aead_key,
            Some(&legacy_key),
            None,
            None,
        )
        .unwrap();

        // Zero skip_thought_signature_validator on valid mixed gplan1. + Eg_1 session!
        assert!(
            !tr.body_json.contains(SKIP_THOUGHT_SIG),
            "valid gplan1. + Eg_1 session must not emit skip sentinel: {}",
            tr.body_json
        );
        let steps = tr.body["input"].as_array().unwrap();
        assert_eq!(steps[1]["type"], "thought");
        assert_eq!(steps[1]["signature"], "google-thought-sig-old");
        assert_eq!(steps[2]["type"], "function_call");
        assert_eq!(steps[2]["signature"], "google-fc-sig-old");
        assert_eq!(steps[4]["type"], "thought");
        assert_eq!(steps[4]["signature"], "google-thought-sig-new");
        assert_eq!(steps[5]["type"], "function_call");
        assert!(steps[5].get("signature").is_none());

        // Verify OpenCode 2.5.1 generation_config key order (Gemini 4 strips temperature/top_p)
        let gcfg_pos = tr.body_json.find("\"generation_config\"").unwrap();
        let gs = &tr.body_json[gcfg_pos..];
        assert!(!gs.contains("\"temperature\"") && !gs.contains("\"top_p\""));
        let keys_g4 = [
            "\"max_output_tokens\"",
            "\"stop_sequences\"",
            "\"thinking_level\"",
            "\"thinking_summaries\"",
            "\"tool_choice\"",
        ];
        let pos_g4: Vec<usize> = keys_g4.iter().map(|k| gs.find(k).unwrap()).collect();
        for win in pos_g4.windows(2) {
            assert!(win[0] < win[1], "generation_config order mismatch: {gs}");
        }

        // Also verify full 7-key OpenCode 2.5.1 generation_config order when sampling params are allowed
        let mut resolved_sampling = resolved.clone();
        resolved_sampling.allows_sampling_params = true;
        let tr_sampling = anthropic_to_interactions_with_scope_and_legacy(
            &req,
            &resolved_sampling,
            &aead_key,
            Some(&legacy_key),
            None,
            None,
        )
        .unwrap();
        let gs_all = &tr_sampling.body_json[tr_sampling.body_json.find("\"generation_config\"").unwrap()..];
        let keys_all = [
            "\"max_output_tokens\"",
            "\"temperature\"",
            "\"top_p\"",
            "\"stop_sequences\"",
            "\"thinking_level\"",
            "\"thinking_summaries\"",
            "\"tool_choice\"",
        ];
        let pos_all: Vec<usize> = keys_all.iter().map(|k| gs_all.find(k).unwrap()).collect();
        for win in pos_all.windows(2) {
            assert!(win[0] < win[1], "full generation_config order mismatch: {gs_all}");
        }

        // Dirty input: wrong-model gplan1. must still be rejected and fall back to skip sentinel
        let req_dirty = json!({
            "model": model,
            "messages": [
                {"role": "user", "content": "turn 1"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "cross model", "signature": wrong_model_old_sig},
                    {"type": "tool_use", "id": "call_bad", "name": "ls", "input": {}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_bad", "content": "x"}
                ]}
            ]
        });
        let tr_dirty = anthropic_to_interactions_with_scope_and_legacy(
            &req_dirty,
            &resolved,
            &aead_key,
            Some(&legacy_key),
            None,
            None,
        )
        .unwrap();
        let dirty_steps = tr_dirty.body["input"].as_array().unwrap();
        assert!(dirty_steps.iter().all(|s| s["type"] != "thought"));
        assert_eq!(dirty_steps[1]["signature"], SKIP_THOUGHT_SIG);
    }

    #[test]
    fn consecutive_user_and_assistant_messages_emit_separate_steps_like_opencode() {
        let key = sig::key_for_account_model("acc-sep", "gemini-4-neon");
        let req = json!({
            "model": "gemini-4-neon",
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "part 1a"},
                    {"type": "text", "text": "part 1b"}
                ]},
                {"role": "user", "content": "turn 2 separate user"},
                {"role": "assistant", "content": "reply 1"},
                {"role": "assistant", "content": "reply 2"},
                {"role": "developer", "content": "mid system note"},
                {"role": "user", "content": "final ask"}
            ]
        });
        let tr = anthropic_to_interactions(&req, &resolve_model(&req).unwrap(), &key).unwrap();
        let steps = tr.body["input"].as_array().unwrap();
        assert_eq!(steps.len(), 6, "separate messages must not merge across turns: {steps:?}");
        // Single user message with 2 blocks stays merged inside its own user_input step
        assert_eq!(steps[0]["type"], "user_input");
        assert_eq!(steps[0]["content"].as_array().unwrap().len(), 2);
        // Second user message is a separate user_input step
        assert_eq!(steps[1]["type"], "user_input");
        assert_eq!(steps[1]["content"][0]["text"], "turn 2 separate user");
        // Consecutive assistant messages stay separate model_output steps
        assert_eq!(steps[2]["type"], "model_output");
        assert_eq!(steps[2]["content"][0]["text"], "reply 1");
        assert_eq!(steps[3]["type"], "model_output");
        assert_eq!(steps[3]["content"][0]["text"], "reply 2");
        // Mid-conversation developer message and subsequent user message stay separate user_input steps
        assert_eq!(steps[4]["type"], "user_input");
        assert_eq!(steps[4]["content"][0]["text"], "mid system note");
        assert_eq!(steps[5]["type"], "user_input");
        assert_eq!(steps[5]["content"][0]["text"], "final ask");
    }

    #[test]
    fn dirty_codex_and_anthropic_inputs_strictly_whitelisted_and_semantically_translated() {
        let key = sig::key_for_account_model("acc-codex", "gemini-4-neon");

        // 1) Codex Anthropic adapter: max_tokens=8192 + budget_tokens=4096 + dirty top-level/tool/schema/block keys
        let req_codex = json!({
            "model": "gemini-4-neon",
            "max_tokens": 8192,
            "thinking": {"type": "enabled", "budget_tokens": 4096, "x_extra": true},
            "temperature": 0.8,
            "top_p": 0.95,
            "top_k": 40,
            "seed": 42,
            "betas": ["interleaved-thinking-2025-05-14"],
            "service_tier": "auto",
            "cache_control": {"type": "ephemeral"},
            "metadata": {"user_id": "secret-user"},
            "x_unknown_top": {"nested": "leak"},
            "system": [{"type": "text", "text": "You are a coding assistant.", "cache_control": {"type": "ephemeral"}, "x_sys": 1}],
            "tools": [{
                "name": "exec_command",
                "description": "Run shell command",
                "strict": true,
                "defer_loading": true,
                "cache_control": {"type": "ephemeral"},
                "input_examples": [{"cmd": "ls"}],
                "input_schema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "$id": "urn:codex:exec",
                    "$comment": "internal comment",
                    "cache_control": {"type": "ephemeral"},
                    "strict": true,
                    "defer_loading": true,
                    "x-codex-ext": "should_not_leak",
                    "not": {"type": "null", "cache_control": {"type": "ephemeral"}},
                    "anyOf": [{"type": "object", "strict": true}],
                    "properties": {
                        "cmd": {
                            "type": "string",
                            "minLength": 1,
                            "cache_control": {"type": "ephemeral"},
                            "x-prop-ext": "drop_me"
                        },
                        "bad_type": {
                            "type": "bogus_vendor_type",
                            "description": "kept"
                        }
                    },
                    "required": ["cmd", "ghost_missing"]
                }
            }],
            "tool_choice": {"type": "auto", "disable_parallel_tool_use": true},
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "fix build", "cache_control": {"type": "ephemeral"}, "x_block": 1}
                ]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_1", "name": "exec_command", "input": {"cmd": "cargo test"}}
                ]},
                {"role": "user", "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "call_1",
                        "cache_control": {"type": "ephemeral"},
                        "content": {"data": "all passed", "cache_control": {"type": "ephemeral"}, "x_vendor_flag": "leak", "strict": true}
                    }
                ]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_2", "name": "exec_command", "input": {"cmd": "echo hi"}}
                ]},
                {"role": "user", "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "call_2",
                        "content": {"type": "text", "text": "single block text", "cache_control": {"type": "ephemeral"}, "x_extra": 9}
                    }
                ]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_3", "name": "exec_command", "input": {"cmd": "screenshot"}}
                ]},
                {"role": "user", "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "call_3",
                        "content": {
                            "type": "image",
                            "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="},
                            "cache_control": {"type": "ephemeral"},
                            "x_img_ext": "leak"
                        }
                    }
                ]}
            ]
        });

        let resolved = resolve_model(&req_codex).unwrap();
        let tr = anthropic_to_interactions(&req_codex, &resolved, &key).unwrap();

        // Semantic translation: Codex max_tokens=8192 + thinking enabled -> Gemini 4 model limit 65536 (never 8192!)
        assert_eq!(tr.body["generation_config"]["max_output_tokens"], 65536);
        assert_eq!(tr.body["generation_config"]["thinking_level"], "medium");
        assert_eq!(tr.body["generation_config"]["thinking_summaries"], "auto");
        assert!(!tr.low_max_tokens);

        // Zero dirty/unknown/Anthropic-only keys anywhere in serialized outbound JSON
        for forbidden in [
            "$schema",
            "$id",
            "$comment",
            "cache_control",
            "\"strict\"",
            "defer_loading",
            "input_examples",
            "x-codex-ext",
            "x-prop-ext",
            "x_unknown_top",
            "x_vendor_flag",
            "x_extra",
            "x_img_ext",
            "x_sys",
            "x_block",
            "bogus_vendor_type",
            "secret-user",
            "interleaved-thinking",
            "service_tier",
            "disable_parallel_tool_use",
            "top_k",
            "\"seed\"",
            "ghost_missing",
        ] {
            assert!(
                !tr.body_json.contains(forbidden),
                "dirty key {forbidden} leaked into outbound Interactions JSON: {}",
                tr.body_json
            );
        }

        // Valid JSON Schema fields preserved; dirty not/anyOf normalized cleanly
        let params = &tr.body["tools"][0]["parameters"];
        assert_eq!(params["type"], "object");
        assert!(params.get("not").is_none());
        assert!(params.get("anyOf").is_none());
        assert_eq!(params["properties"]["cmd"]["type"], "string");
        assert_eq!(params["properties"]["cmd"]["minLength"], 1);
        assert!(params["properties"]["bad_type"].get("type").is_none());
        assert_eq!(params["properties"]["bad_type"]["description"], "kept");
        assert_eq!(params["required"], json!(["cmd"]));

        // Whitelisted tool_result outputs
        let steps = tr.body["input"].as_array().unwrap();
        let frs: Vec<&Value> = steps.iter().filter(|s| s["type"] == "function_result").collect();
        assert_eq!(frs.len(), 3);
        assert_eq!(frs[0]["result"], "all passed");
        assert_eq!(frs[1]["result"], "single block text");
        assert_eq!(
            frs[2]["result"],
            json!([{"type": "image", "data": "aGVsbG8=", "mime_type": "image/png"}])
        );

        // 2) Dynamic client headroom (63722), 32000 adaptive, 0, omitted -> all translate to 65536 when thinking enabled
        for max_val in [json!(63722), json!(32000), json!(0), Value::Null] {
            let mut req = json!({
                "model": "gemini-4-neon",
                "messages": [{"role": "user", "content": "hi"}]
            });
            if !max_val.is_null() {
                req["max_tokens"] = max_val;
            }
            let r = resolve_model(&req).unwrap();
            let t = anthropic_to_interactions(&req, &r, &key).unwrap();
            assert_eq!(t.body["generation_config"]["max_output_tokens"], 65536);
            assert!(!t.low_max_tokens);
        }

        // 3) Explicit tiny max_tokens (1..=16) preserved for low_max_tokens guard; disabled thinking honors client cap
        let req_tiny = json!({
            "model": "gemini-4-neon",
            "max_tokens": 12,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let tr_tiny = anthropic_to_interactions(&req_tiny, &resolve_model(&req_tiny).unwrap(), &key).unwrap();
        assert_eq!(tr_tiny.body["generation_config"]["max_output_tokens"], 12);
        assert!(tr_tiny.low_max_tokens);

        let req_disabled = json!({
            "model": "gemini-4-neon",
            "max_tokens": 1024,
            "thinking": {"type": "disabled"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        let tr_disabled = anthropic_to_interactions(&req_disabled, &resolve_model(&req_disabled).unwrap(), &key).unwrap();
        assert_eq!(tr_disabled.body["generation_config"]["max_output_tokens"], 1024);
        assert_eq!(tr_disabled.body["generation_config"]["thinking_summaries"], "none");
        assert!(!tr_disabled.low_max_tokens);

        // 4) Illegal MIME inside object tool_result.content must fail-closed
        let req_bad_tr_mime = json!({
            "model": "gemini-4-neon",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "c1", "name": "img", "input": {}}]},
                {"role": "user", "content": [{
                    "type": "tool_result",
                    "tool_use_id": "c1",
                    "content": {"type": "image", "source": {"type": "base64", "media_type": "application/x-evil", "data": "aGVsbG8="}}
                }]}
            ]
        });
        let err = anthropic_to_interactions(&req_bad_tr_mime, &resolve_model(&req_bad_tr_mime).unwrap(), &key)
            .expect_err("illegal image MIME inside object tool_result must fail");
        assert_eq!(err.kind, gw_core::error::UpstreamErrorKind::BadRequest);

        // 5) Sampling params clamped when allows_sampling_params == true
        let mut r_samp = resolve_model(&req_disabled).unwrap();
        r_samp.allows_sampling_params = true;
        let req_samp = json!({
            "model": "gemini-4-neon",
            "thinking": {"type": "disabled"},
            "temperature": 9.9,
            "top_p": -0.5,
            "messages": [{"role": "user", "content": "hi"}]
        });
        let tr_samp = anthropic_to_interactions(&req_samp, &r_samp, &key).unwrap();
        assert_eq!(tr_samp.body["generation_config"]["temperature"], 2.0);
        assert_eq!(tr_samp.body["generation_config"]["top_p"], 0.0);
    }
}
