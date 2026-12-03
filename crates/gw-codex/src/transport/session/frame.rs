//! 发往上游的报文渲染:WS 帧、预热帧、HTTP 请求体。
//!
//! 字段顺序照抄真 Codex 0.170 的结构体声明顺序(serde 按声明顺序序列化,
//! `codex-rs/codex-api/src/common.rs` 的 `ResponseCreateWsRequest` / `ResponsesApiRequest`);
//! WS 帧的 `type` 来自外层 `#[serde(tag = "type")]`,所以排第一。嵌套值一律保留客户端原文,
//! `client_metadata` 在真 Codex 里是 `HashMap<String, String>`,键序每个请求都随机,这里也随机。
//!
//! 以前这里用 `serde_json::Value` 拼帧再 `to_string()`,顶层和所有嵌套对象都被排成了字母序
//! (`client_metadata` 打头、`type` 落在最后),与真 Codex 一眼可辨。

use serde_json::value::RawValue;
use serde_json::Value;

use super::request_is_lite;
use crate::raw_json::{raw_array, RawObject};
use crate::transport::TransportError;

/// `ResponseCreateWsRequest` 的字段顺序(`client_metadata` / `access_programs` 见 [`TRAILING`])。
const WS_FRAME_ORDER: &[&str] = &[
    "type",
    "model",
    "stream",
    "service_tier",
    "previous_response_id",
    "input",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "store",
    "stream_options",
    "include",
    "prompt_cache_key",
    "prompt_cache_options",
    "text",
    "generate",
];

/// `ResponsesApiRequest`(HTTP)的字段顺序。
const HTTP_BODY_ORDER: &[&str] = &[
    "model",
    "stream",
    "service_tier",
    "input",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "store",
    "stream_options",
    "include",
    "prompt_cache_key",
    "prompt_cache_options",
    "text",
];

/// 两种结构体都以这两个字段收尾。真 Codex 不认识的客户端字段夹在已知字段和它们之间。
const TRAILING: &[&str] = &["client_metadata", "access_programs"];

/// 真 Codex 从不发、上游推理模型一律拒收的采样参数,发出前删掉。
/// 2026-11-20 线上:DOG 渠道把 chat/completions 转成 Responses 时带上了 `temperature`,
/// 上游回 400 "Unsupported parameter: temperature";聊天客户端大多默认带它。
/// 2026-11-21 线上:yapi 用户直连 /v1/responses 带了 OpenAI 的终端用户标识 `user`,
/// 上游回 400 "Unsupported parameter: user"(真 Codex 的 `ResponsesApiRequest` 没有这个字段)。
const UNSUPPORTED_TOP_LEVEL_KEYS: &[&str] = &["temperature", "top_p", "user"];

/// 上游接受的 `max_output_tokens` 下限。2026-11-21 线上:yapi 有用户走 chat/completions 发 `max_tokens: 8`
/// (连通性测试类小请求),上游回 400 "Invalid 'max_output_tokens': … Expected a value >= 16, but got 8"。
/// 低于下限的按下限发,多出的几个 token 不影响这类请求。
const MIN_MAX_OUTPUT_TOKENS: u64 = 16;

/// 预热帧删掉的 turn-metadata 字段(真 Codex 预热时这些还没有)。
const PREWARM_DROPPED_TURN_KEYS: &[&str] = &[
    "root_turn_id",
    "turn_trigger",
    "workspaces",
    "turn_started_at_unix_ms",
];

/// 预热帧:`generate:false`,lite 模型 input 为空,其余模型只带第一条。
pub(super) fn build_prewarm(raw_body: &str, body: &Value) -> Result<String, TransportError> {
    let mut frame = RawObject::parse(raw_body)?;
    frame.set("type", "response.create")?;
    frame.set("generate", &false)?;
    frame.remove("previous_response_id");
    let is_lite = request_is_lite(body);
    let input: Vec<Box<RawValue>> = if is_lite {
        Vec::new()
    } else {
        input_items(&frame).into_iter().take(1).collect()
    };
    frame.set("input", &input)?;
    if is_lite {
        normalize_lite_frame(&mut frame)?;
    }
    update_turn_metadata(&mut frame, true)?;
    stamp_ws_metadata(&mut frame, is_lite, None)?;
    Ok(finish(frame, WS_FRAME_ORDER))
}

/// 正式 WS 帧。`incremental` 是 [`super::incremental_input`] 算出的本轮新增条目(当前 input 的后缀)。
pub(super) fn build_ws_request(
    raw_body: &str,
    body: &Value,
    previous_response_id: Option<String>,
    incremental: Option<Vec<Value>>,
    after_prewarm: bool,
    turn_state: Option<&str>,
) -> Result<String, TransportError> {
    let mut frame = RawObject::parse(raw_body)?;
    frame.set("type", "response.create")?;
    frame.remove("generate");
    match previous_response_id {
        Some(id) => frame.set("previous_response_id", &id)?,
        None => {
            frame.remove("previous_response_id");
        }
    }
    let is_lite = request_is_lite(body);
    if is_lite {
        normalize_lite_frame(&mut frame)?;
    }
    if let Some(incremental) = incremental {
        let items = incremental_items(&frame, &incremental)?;
        frame.set("input", &items)?;
    } else if after_prewarm && !is_lite {
        let items: Vec<Box<RawValue>> = input_items(&frame).into_iter().skip(1).collect();
        frame.set("input", &items)?;
    }
    stamp_ws_metadata(&mut frame, is_lite, turn_state)?;
    Ok(finish(frame, WS_FRAME_ORDER))
}

/// HTTP 请求体:只按 `ResponsesApiRequest` 重排顶层、打乱 `client_metadata`,内容不动。
pub(super) fn render_http_body(raw_body: &str) -> Result<String, TransportError> {
    let mut frame = RawObject::parse(raw_body)?;
    if frame_is_lite(&frame) {
        normalize_lite_frame(&mut frame)?;
    }
    Ok(finish(frame, HTTP_BODY_ORDER))
}

/// 与 [`super::request_is_lite`] 同一判据(input 里有 `additional_tools` 条目),只解析每条的 `type`。
fn frame_is_lite(frame: &RawObject) -> bool {
    #[derive(serde::Deserialize)]
    struct TypeOnly<'a> {
        #[serde(borrow, rename = "type")]
        kind: Option<&'a str>,
    }
    input_items(frame).iter().any(|item| {
        serde_json::from_str::<TypeOnly>(item.get()).is_ok_and(|parsed| parsed.kind == Some("additional_tools"))
    })
}

/// Responses Lite 的两条硬要求,客户端没照做时补齐(真 Codex 0.170 走 lite 时恒如此)。
///
/// - `parallel_tool_calls` 必须是 false:真 Codex 发 `prompt.parallel_tool_calls && !use_responses_lite`
///   (`core/src/client.rs`)。2026-11-21 线上:DOG 的 lite 请求带了 true,上游回 400
///   "X-OpenAI-Internal-Codex-Responses-Lite requires `parallel_tool_calls` to be false"。
/// - `reasoning.context = "all_turns"`(`ModelClient::build_reasoning`),已带的值不动。
///   2026-11-20 线上:Codex 客户端的上下文压缩请求(request_kind=compaction)带了 additional_tools
///   却没带 context,上游回 400 "Responses-Lite requires `reasoning.context` to be `all_turns`"。
fn normalize_lite_frame(frame: &mut RawObject) -> Result<(), TransportError> {
    frame.set("parallel_tool_calls", &false)?;
    let mut reasoning = match frame.get("reasoning") {
        Some(raw) => match RawObject::parse(raw.get()) {
            Ok(object) => object,
            // reasoning 不是对象(null 等):按缺失处理
            Err(_) => RawObject::parse("{}")?,
        },
        None => RawObject::parse("{}")?,
    };
    if reasoning.get("context").is_some() {
        return Ok(());
    }
    reasoning.set("context", "all_turns")?;
    frame.set_raw("reasoning", serde_json::value::to_raw_value(&reasoning)?);
    Ok(())
}

/// 上游按条目类型校验 id 前缀的几类;这些 id 都由上游自己签发,真 Codex 原样回传。
/// 输出类条目(`*_output`)和 `agent_message` 的 id 是客户端自己生成的,上游照收,不在此列。
const UPSTREAM_ITEM_ID_PREFIXES: &[(&str, &str)] = &[
    ("message", "msg_"),
    ("reasoning", "rs_"),
    ("function_call", "fc_"),
    ("custom_tool_call", "ctc_"),
];

/// 把 input 条目改成上游(真 Codex 口径)收得下的样子;只改发出的报文,增量判定仍按客户端原文算。
///
/// - **别家上游留下的历史**(2026-11-21 线上:DOG 把同一段 Codex 对话中途转去 Devin 渠道又转回来,
///   历史里混进 `call_…` / `item_…` id 和 `devin…` 推理密文;一旦整段重发,上游回 400
///   "Invalid 'input[162].id' … Expected an ID that begins with 'ctc'"):推理条目 id 不是 `rs_` →
///   密文是别家的,整条丢掉;其余几类 id 前缀不对 → 只删 `id`(id 可选,真 Codex 没有时也不发)。
/// - **没带密文的推理条目**(2026-11-21 线上:yapi 用户的客户端回传 166 条推理条目全无 encrypted_content,
///   增量时不会发出,一旦整段重发上游回 404 "Item with id 'rs_…' not found",对话彻底卡死):
///   store=false 下这类条目上游无从还原,整条丢掉(上游报错原文也建议移除)。
/// - **推理条目带明文推理 `content`**(2026-11-22 线上:某客户端把 `reasoning_text` 回传进推理条目,
///   上游回 400 "Invalid 'input[84].content': array too long. Expected an array with maximum length 0",
///   同一会话 3 分钟连败 12 次):上游只收摘要 + 密文,去掉 `content`(真 Codex 也不回传明文)。
/// - **`system` 角色消息**(2026-11-21 线上:yapi 用户直连 /v1/responses 发 role=system,上游回 400
///   "System messages are not allowed"):改成 `developer`,真 Codex 的指令一律用这个角色。
fn normalize_input_items(frame: &mut RawObject) -> Result<(), TransportError> {
    #[derive(serde::Deserialize)]
    struct Head<'a> {
        #[serde(borrow, rename = "type")]
        kind: Option<&'a str>,
        #[serde(borrow)]
        id: Option<&'a str>,
        #[serde(borrow)]
        role: Option<&'a str>,
        #[serde(borrow)]
        encrypted_content: Option<&'a RawValue>,
        #[serde(borrow)]
        content: Option<&'a RawValue>,
    }
    let items = input_items(frame);
    let mut kept = Vec::with_capacity(items.len());
    let (mut dropped, mut stripped, mut demoted, mut cleared) = (0usize, 0usize, 0usize, 0usize);
    for item in items {
        let Ok(head) = serde_json::from_str::<Head>(item.get()) else {
            kept.push(item);
            continue;
        };
        // 不带 type 的简写消息(`{"role": …, "content": …}`)也是 message
        let kind = head.kind.or(head.role.map(|_| "message")).unwrap_or_default();
        let foreign_id = head.id.is_some_and(|id| {
            UPSTREAM_ITEM_ID_PREFIXES.iter().any(|(k, prefix)| *k == kind && !id.starts_with(prefix))
        });
        // 推理条目只有带着密文才能在 store=false 下被上游还原;别家的密文、或根本没带密文
        // (null / 缺失 / 空串)的都只会让上游按 id 去找已不存在的条目,回 404 "Item with id 'rs_…' not found"。
        let has_ciphertext = head.encrypted_content.is_some_and(|raw| raw.get() != "\"\"");
        if kind == "reasoning" && (foreign_id || !has_ciphertext) {
            dropped += 1;
            continue;
        }
        let system_role = kind == "message" && head.role == Some("system");
        let reasoning_text = kind == "reasoning"
            && head.content.is_some_and(|raw| !matches!(raw.get().trim(), "[]" | "null"));
        if !foreign_id && !system_role && !reasoning_text {
            kept.push(item);
            continue;
        }
        let mut object = RawObject::parse(item.get())?;
        if foreign_id {
            object.remove("id");
            stripped += 1;
        }
        if reasoning_text {
            object.remove("content");
            cleared += 1;
        }
        if system_role {
            object.set("role", "developer")?;
            demoted += 1;
        }
        kept.push(serde_json::value::to_raw_value(&object)?);
    }
    if dropped + stripped > 0 {
        tracing::warn!(dropped, stripped, "codex input 里有上游还原不了的推理条目或别家 id:推理已丢弃,不合规 id 已删除");
    }
    if cleared > 0 {
        tracing::debug!(cleared, "codex 推理条目带的明文推理(content)已去掉,只留摘要与密文");
    }
    if dropped + stripped + demoted + cleared > 0 {
        tracing::debug!(demoted, "codex system 角色消息已改为 developer");
        frame.set("input", &kept)?;
    }
    Ok(())
}

/// 函数工具没写 `strict` 时补 `"strict": false`;客户端显式写了的(含 true)不动,其余字段保留原文。
///
/// 真 Codex 的每个函数工具都显式带 `strict`,MCP 工具恒为 false(`tools/src/responses_api.rs`
/// `mcp_tool_to_responses_api_tool`)。Responses 接口在缺省时按严格模式编译 schema:
/// 2026-11-21 线上 yapi 用户的 Codex 带了电脑操控插件 `mcp__cua_repl__js`,参数 schema 顶层是
/// 两个互斥的 `oneOf` 分支(各自 `additionalProperties: false`),工具定义没写 strict,上游按严格模式
/// 把顶层属性全当必填,回 400 "Invalid schema for 'tools[14].parameters': Unsatisfiable schema:
/// required property 'code' is unsatisfiable",预热就被拒,整段对话发不出去。
/// 命名空间工具(`type: namespace`)里的函数同样处理。
fn normalize_tools(frame: &mut RawObject) -> Result<(), TransportError> {
    let Some(tools) = frame.get("tools").and_then(|raw| raw_array(raw).ok()) else {
        return Ok(());
    };
    let mut patched = 0usize;
    let Some(tools) = patch_tool_list(tools, &mut patched)? else {
        return Ok(());
    };
    tracing::debug!(patched, "codex 函数工具缺 strict,已补 false");
    frame.set("tools", &tools)?;
    Ok(())
}

/// 逐个补 strict;一个都没改时返回 `None`(调用方保持原文不动)。
fn patch_tool_list(
    tools: Vec<Box<RawValue>>,
    patched: &mut usize,
) -> Result<Option<Vec<Box<RawValue>>>, TransportError> {
    let before = *patched;
    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        match patch_tool(&tool, patched)? {
            Some(changed) => out.push(changed),
            None => out.push(tool),
        }
    }
    Ok((*patched > before).then_some(out))
}

fn patch_tool(tool: &RawValue, patched: &mut usize) -> Result<Option<Box<RawValue>>, TransportError> {
    #[derive(serde::Deserialize)]
    struct Head<'a> {
        #[serde(borrow, rename = "type")]
        kind: Option<&'a str>,
        #[serde(borrow)]
        strict: Option<&'a RawValue>,
        #[serde(borrow)]
        tools: Option<&'a RawValue>,
    }
    let Ok(head) = serde_json::from_str::<Head>(tool.get()) else {
        return Ok(None);
    };
    match head.kind {
        // strict 为 null 也按没写处理
        Some("function") if head.strict.is_none_or(|raw| raw.get() == "null") => {
            let mut object = RawObject::parse(tool.get())?;
            object.set("strict", &false)?;
            *patched += 1;
            Ok(Some(serde_json::value::to_raw_value(&object)?))
        }
        Some("namespace") => {
            let Some(inner) = head.tools.and_then(|raw| raw_array(raw).ok()) else {
                return Ok(None);
            };
            let Some(inner) = patch_tool_list(inner, patched)? else {
                return Ok(None);
            };
            let mut object = RawObject::parse(tool.get())?;
            object.set("tools", &inner)?;
            Ok(Some(serde_json::value::to_raw_value(&object)?))
        }
        _ => Ok(None),
    }
}

/// `text.format.type = "json_object"` 时上游要求 **input 里的消息**出现 "json" 字样,`instructions` 不算。
///
/// 2026-11-21 线上:DOG 用户走 /v1/chat/completions 开 JSON 模式,系统消息里写了 JSON(Chat 接口里系统消息
/// 也算对话消息,请求本身合规),但 DOG 转 Responses 时把系统消息挪进了 `instructions`,上游回 400
/// "Response input messages must contain the word 'json' in some form to use 'text.format' of type
/// 'json_object'",而 DOG 不重试 400、也不记错误日志,用户的请求就这样直接失败(一小时数百次)。
/// 补法:input 的**消息文字**里找不到 "json"(不分大小写)时,在 input 开头补一条开发者消息——
/// 客户端本来就要 JSON,补这句不改变意图。提示用小写 json:上游是否区分大小写没实测过,小写两种口径都满足。
///
/// 2026-11-21 19:17 线上:一个带 12 张图的 /v1/responses 请求文字里没有 json,但旧版按整条 item 原文找,
/// 在图片 base64 里碰巧匹配到 "JsOn" 之类的四个字符,于是没补,上游照旧 400。只能看文字,不能看原文。
const JSON_HINT_TEXT: &str = "Respond in json format.";

/// 消息 item 的文字里有没有 json 字样(不分大小写)。只看 `type` 为 message(或没写 type 但有 role)的
/// item,content 是字符串时看字符串,是数组时只看各 part 的 `text`;图片、文件、工具调用一律不看。
fn message_mentions_json(item: &serde_json::value::RawValue) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(item.get()) else {
        return false;
    };
    let is_message = match v.get("type").and_then(|t| t.as_str()) {
        Some(t) => t == "message",
        None => v.get("role").is_some(),
    };
    if !is_message {
        return false;
    }
    let has = |text: &str| text.to_ascii_lowercase().contains("json");
    match v.get("content") {
        Some(serde_json::Value::String(text)) => has(text),
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(|t| t.as_str()))
            .any(has),
        _ => false,
    }
}

fn ensure_json_hint(frame: &mut RawObject) -> Result<(), TransportError> {
    #[derive(serde::Deserialize)]
    struct Text<'a> {
        #[serde(borrow)]
        format: Option<Format<'a>>,
    }
    #[derive(serde::Deserialize)]
    struct Format<'a> {
        #[serde(borrow, rename = "type")]
        kind: Option<&'a str>,
    }
    let json_mode = frame
        .get("text")
        .and_then(|raw| serde_json::from_str::<Text>(raw.get()).ok())
        .and_then(|text| text.format)
        .is_some_and(|format| format.kind == Some("json_object"));
    if !json_mode {
        return Ok(());
    }
    let items = input_items(frame);
    if items.iter().any(|item| message_mentions_json(item)) {
        return Ok(());
    }
    let hint = serde_json::value::to_raw_value(&serde_json::json!({
        "type": "message",
        "role": "developer",
        "content": [{"type": "input_text", "text": JSON_HINT_TEXT}],
    }))?;
    let mut patched = Vec::with_capacity(items.len() + 1);
    patched.push(hint);
    patched.extend(items);
    frame.set("input", &patched)?;
    tracing::debug!("codex JSON 模式但 input 里没有 json 字样,已在开头补开发者提示");
    Ok(())
}

fn finish(mut frame: RawObject, order: &[&str]) -> String {
    // 上游只收流式(真 Codex 恒发 `"stream": true`);客户端要非流式时由 worker 收齐流再拼成整包。
    // 2026-11-20 线上:DOG 渠道测试发了 `stream: false`,原样转发后上游回 400 "Stream must be set to true"。
    if frame.set("stream", &true).is_err() {
        tracing::warn!("codex 报文写入 stream=true 失败,按原文发送");
    }
    for key in UNSUPPORTED_TOP_LEVEL_KEYS {
        frame.remove(key);
    }
    let below_min = frame
        .get("max_output_tokens")
        .and_then(|raw| raw.get().parse::<u64>().ok())
        .is_some_and(|value| value < MIN_MAX_OUTPUT_TOKENS);
    if below_min && frame.set("max_output_tokens", &MIN_MAX_OUTPUT_TOKENS).is_err() {
        tracing::warn!("codex 报文写入 max_output_tokens 下限失败,按原文发送");
    }
    if let Err(error) = normalize_input_items(&mut frame) {
        tracing::warn!(%error, "codex 规整 input 条目失败,按原文发送");
    }
    if let Err(error) = normalize_tools(&mut frame) {
        tracing::warn!(%error, "codex 规整工具定义失败,按原文发送");
    }
    if let Err(error) = ensure_json_hint(&mut frame) {
        tracing::warn!(%error, "codex 补 JSON 提示失败,按原文发送");
    }
    if let Some(mut metadata) = frame.get("client_metadata").and_then(|raw| RawObject::parse(raw.get()).ok()) {
        metadata.shuffle();
        if let Ok(raw) = serde_json::value::to_raw_value(&metadata) {
            frame.set_raw("client_metadata", raw);
        }
    }
    frame.reorder(order, TRAILING);
    frame.to_json()
}

/// 当前 input 的条目原文;缺失或不是数组时为空(与旧实现一致)。
fn input_items(frame: &RawObject) -> Vec<Box<RawValue>> {
    frame
        .get("input")
        .and_then(|raw| raw_array(raw).ok())
        .unwrap_or_default()
}

/// 增量条目 = 当前 input 的后缀,取原文;万一与算出的条目对不上(不应发生),退回序列化算出的值。
fn incremental_items(
    frame: &RawObject,
    incremental: &[Value],
) -> Result<Vec<Box<RawValue>>, TransportError> {
    let items = input_items(frame);
    if let Some(start) = items.len().checked_sub(incremental.len()) {
        let tail = &items[start..];
        let same = tail.iter().zip(incremental).all(|(raw, value)| {
            serde_json::from_str::<Value>(raw.get()).is_ok_and(|parsed| &parsed == value)
        });
        if same {
            return Ok(tail.to_vec());
        }
    }
    tracing::warn!("codex 增量条目与本轮 input 后缀对不上,按解析值重新序列化");
    incremental
        .iter()
        .map(|value| serde_json::value::to_raw_value(value).map_err(TransportError::from))
        .collect()
}

fn client_metadata(frame: &RawObject) -> Option<RawObject> {
    frame
        .get("client_metadata")
        .and_then(|raw| RawObject::parse(raw.get()).ok())
}

fn stamp_ws_metadata(
    frame: &mut RawObject,
    is_lite: bool,
    turn_state: Option<&str>,
) -> Result<(), TransportError> {
    let Some(mut metadata) = client_metadata(frame) else {
        return Ok(());
    };
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string();
    metadata.set("x-codex-ws-stream-request-start-ms", &millis)?;
    if is_lite {
        metadata.set("ws_request_header_x_openai_internal_codex_responses_lite", "true")?;
    }
    if let Some(turn_state) = turn_state {
        metadata.set("x-codex-turn-state", turn_state)?;
    }
    frame.set("client_metadata", &metadata)?;
    Ok(())
}

/// 预热帧改写 turn 级元数据;turn-metadata 是一段 JSON 字符串,里面的键序是真 Codex
/// `TurnMetadata` 的声明顺序,原位改值、不重排。
fn update_turn_metadata(frame: &mut RawObject, prewarm: bool) -> Result<(), TransportError> {
    let Some(mut metadata) = client_metadata(frame) else {
        return Ok(());
    };
    if prewarm {
        metadata.set("turn_id", "")?;
        metadata.remove("root_turn_id");
    }
    if let Some(raw_turn) = metadata.get_str("x-codex-turn-metadata") {
        match RawObject::parse(&raw_turn) {
            Ok(mut turn) => {
                if prewarm {
                    turn.set("turn_id", "")?;
                    turn.set("request_kind", "prewarm")?;
                    for key in PREWARM_DROPPED_TURN_KEYS {
                        turn.remove(key);
                    }
                }
                metadata.set("x-codex-turn-metadata", &turn.to_json())?;
            }
            Err(error) if prewarm => {
                return Err(TransportError::Protocol(format!("turn-metadata 不是 object: {error}")));
            }
            // 正式帧不改 turn-metadata,解析不了就原样带出。
            Err(_) => {}
        }
    }
    frame.set("client_metadata", &metadata)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const TURN: &str = r#"{"installation_id":"id","session_id":"s","thread_id":"t","turn_id":"turn","request_kind":"turn","root_turn_id":"r","workspaces":{},"model":"m"}"#;

    fn keys(text: &str) -> Vec<String> {
        RawObject::parse(text).unwrap().keys().map(str::to_owned).collect()
    }

    /// 客户端字段顺序故意打乱(像 OpenCode),验证渲染结果按真 Codex 结构体顺序。
    fn scrambled_body(input: Value) -> String {
        json!({
            "client_metadata": {"x-codex-turn-metadata": TURN, "x-codex-window-id": "w", "session_id": "s"},
            "text": {"verbosity": "low"},
            "include": ["reasoning.encrypted_content"],
            "store": false,
            "prompt_cache_key": "k",
            "reasoning": {"effort": "high", "context": "all_turns"},
            "parallel_tool_calls": false,
            "tool_choice": "auto",
            "input": input,
            "stream": true,
            "model": "gpt-6.2-sol"
        })
        .to_string()
    }

    #[test]
    fn ws_frame_top_level_follows_codex_struct_order() {
        let raw = scrambled_body(json!([{"type": "message", "role": "user", "content": []}]));
        let body: Value = serde_json::from_str(&raw).unwrap();
        let frame = build_ws_request(&raw, &body, Some("resp_1".to_owned()), None, false, Some("ts")).unwrap();
        assert_eq!(
            keys(&frame),
            vec![
                "type", "model", "stream", "previous_response_id", "input", "tool_choice",
                "parallel_tool_calls", "reasoning", "store", "include", "prompt_cache_key", "text",
                "client_metadata"
            ]
        );
        let parsed: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(parsed["type"], "response.create");
        assert_eq!(parsed["client_metadata"]["x-codex-turn-state"], "ts");
    }

    #[test]
    fn upstream_always_streams_even_when_client_asks_non_stream() {
        let raw = scrambled_body(json!([{"type": "message", "role": "user", "content": []}]))
            .replace("\"stream\":true", "\"stream\":false");
        assert!(raw.contains("\"stream\":false"));
        let body: Value = serde_json::from_str(&raw).unwrap();
        let frame: Value =
            serde_json::from_str(&build_ws_request(&raw, &body, None, None, false, None).unwrap()).unwrap();
        assert_eq!(frame["stream"], true, "WS 正式帧");
        let prewarm: Value = serde_json::from_str(&build_prewarm(&raw, &body).unwrap()).unwrap();
        assert_eq!(prewarm["stream"], true, "预热帧");
        let http: Value = serde_json::from_str(&render_http_body(&raw).unwrap()).unwrap();
        assert_eq!(http["stream"], true, "HTTP 请求体");
    }

    #[test]
    fn lite_request_without_reasoning_context_gets_all_turns() {
        let raw = json!({
            "model": "gpt-6.1-sol",
            "input": [
                {"type": "additional_tools", "role": "developer", "tools": []},
                {"type": "message", "role": "user", "content": []}
            ],
            "reasoning": {"effort": "high", "summary": "detailed"},
            "stream": true,
            "client_metadata": {"x-codex-turn-metadata": TURN}
        })
        .to_string();
        let body: Value = serde_json::from_str(&raw).unwrap();
        for (name, rendered) in [
            ("WS 正式帧", build_ws_request(&raw, &body, None, None, false, None).unwrap()),
            ("预热帧", build_prewarm(&raw, &body).unwrap()),
            ("HTTP 请求体", render_http_body(&raw).unwrap()),
        ] {
            let parsed: Value = serde_json::from_str(&rendered).unwrap();
            assert_eq!(parsed["reasoning"]["context"], "all_turns", "{name}");
            assert_eq!(parsed["reasoning"]["effort"], "high", "{name} 原有字段保留");
        }
        // reasoning 整个缺失也补
        let bare = raw.replace(r#""reasoning":{"effort":"high","summary":"detailed"},"#, "");
        assert!(!bare.contains("reasoning"));
        let http: Value = serde_json::from_str(&render_http_body(&bare).unwrap()).unwrap();
        assert_eq!(http["reasoning"], json!({"context": "all_turns"}));
    }

    #[test]
    fn lite_request_never_asks_for_parallel_tool_calls() {
        let lite = json!({
            "model": "gpt-6.2-sol",
            "input": [{"type": "additional_tools", "tools": []}, {"type": "message", "role": "user", "content": []}],
            "parallel_tool_calls": true,
            "reasoning": {"context": "all_turns"},
            "client_metadata": {"x-codex-turn-metadata": TURN}
        })
        .to_string();
        let body: Value = serde_json::from_str(&lite).unwrap();
        for (name, rendered) in [
            ("WS 正式帧", build_ws_request(&lite, &body, None, None, false, None).unwrap()),
            ("预热帧", build_prewarm(&lite, &body).unwrap()),
            ("HTTP 请求体", render_http_body(&lite).unwrap()),
        ] {
            let parsed: Value = serde_json::from_str(&rendered).unwrap();
            assert_eq!(parsed["parallel_tool_calls"], false, "{name}");
        }
        // 客户端没带也补(真 Codex 恒带此字段,上游缺省值不保证是 false)
        let missing = lite.replace(r#""parallel_tool_calls":true,"#, "");
        assert!(!missing.contains("parallel_tool_calls"));
        let http: Value = serde_json::from_str(&render_http_body(&missing).unwrap()).unwrap();
        assert_eq!(http["parallel_tool_calls"], false);
        // 非 lite 请求照客户端原值
        let full = scrambled_body(json!([{"type": "message", "role": "user", "content": []}]))
            .replace(r#""parallel_tool_calls":false"#, r#""parallel_tool_calls":true"#);
        let http: Value = serde_json::from_str(&render_http_body(&full).unwrap()).unwrap();
        assert_eq!(http["parallel_tool_calls"], true);
    }

    #[test]
    fn reasoning_context_untouched_when_not_lite_or_already_set() {
        let raw = json!({
            "model": "gpt-6.1-sol",
            "input": [{"type": "message", "role": "user", "content": []}],
            "reasoning": {"effort": "high"},
            "client_metadata": {"x-codex-turn-metadata": TURN}
        })
        .to_string();
        let body: Value = serde_json::from_str(&raw).unwrap();
        let ws: Value = serde_json::from_str(&build_ws_request(&raw, &body, None, None, false, None).unwrap()).unwrap();
        assert!(ws["reasoning"].get("context").is_none(), "非 lite 请求不补 context(真 Codex 也不带)");
        let lite = json!({
            "model": "m",
            "input": [{"type": "additional_tools", "tools": []}],
            "reasoning": {"effort": "low", "context": "current_turn"}
        })
        .to_string();
        let http: Value = serde_json::from_str(&render_http_body(&lite).unwrap()).unwrap();
        assert_eq!(http["reasoning"]["context"], "current_turn", "客户端已带的值不改");
        assert_eq!(render_http_body(&lite).unwrap().matches("context").count(), 1);
    }

    #[test]
    fn top_level_params_upstream_rejects_are_dropped() {
        let raw = scrambled_body(json!([{"type": "message", "role": "user", "content": []}]))
            .replace("\"stream\":true", "\"stream\":true,\"temperature\":0.7,\"top_p\":0.9,\"user\":\"u-1\"");
        assert!(raw.contains("\"temperature\":0.7"));
        let body: Value = serde_json::from_str(&raw).unwrap();
        for (name, rendered) in [
            ("WS 正式帧", build_ws_request(&raw, &body, None, None, false, None).unwrap()),
            ("预热帧", build_prewarm(&raw, &body).unwrap()),
            ("HTTP 请求体", render_http_body(&raw).unwrap()),
        ] {
            let parsed: Value = serde_json::from_str(&rendered).unwrap();
            assert!(parsed.get("temperature").is_none(), "{name} 还带着 temperature");
            assert!(parsed.get("top_p").is_none(), "{name} 还带着 top_p");
            assert!(parsed.get("user").is_none(), "{name} 还带着 user");
            assert_eq!(parsed["model"], "gpt-6.2-sol", "{name} 其余字段不受影响");
        }
    }

    #[test]
    fn json_mode_without_json_in_input_gets_developer_hint() {
        let with_format = |input: Value| {
            let mut body: Value = serde_json::from_str(&scrambled_body(input)).unwrap();
            body["text"] = json!({"format": {"type": "json_object"}});
            body["instructions"] = json!("Always answer in JSON.");
            body.to_string()
        };
        let raw = with_format(json!([{"role": "user", "content": "classify this"}]));
        let body: Value = serde_json::from_str(&raw).unwrap();
        for (name, rendered) in [
            ("WS 正式帧", build_ws_request(&raw, &body, None, None, false, None).unwrap()),
            ("HTTP 请求体", render_http_body(&raw).unwrap()),
        ] {
            let input = serde_json::from_str::<Value>(&rendered).unwrap()["input"].clone();
            assert_eq!(input.as_array().unwrap().len(), 2, "{name}");
            assert_eq!(input[0]["role"], "developer", "{name}");
            assert_eq!(input[0]["content"][0]["text"], JSON_HINT_TEXT, "{name}");
            assert_eq!(input[1]["content"], "classify this", "{name}: 原消息不动");
        }
        let has_word = with_format(json!([{"role": "user", "content": "return JSON please"}]));
        let input_text = |text: &str| RawObject::parse(text).unwrap().get("input").unwrap().get().to_owned();
        assert_eq!(input_text(&render_http_body(&has_word).unwrap()), input_text(&has_word), "已有 json 字样不补");
        let plain = scrambled_body(json!([{"role": "user", "content": "hi"}]));
        assert_eq!(input_text(&render_http_body(&plain).unwrap()), input_text(&plain), "非 JSON 模式不补");

        // 图片 base64、工具输出里碰巧有 json 字样不算(19:17 线上:base64 里碰到 "JsOn",漏补后上游 400)
        let image_only = with_format(json!([
            {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "图 1"},
                {"type": "input_image", "image_url": "data:image/png;base64,AAAAJsOnBBBBjsonCCCC"}
            ]},
            {"type": "function_call_output", "call_id": "c1", "output": "{\"json\":1}"}
        ]));
        let input = serde_json::from_str::<Value>(&render_http_body(&image_only).unwrap()).unwrap()["input"].clone();
        assert_eq!(input[0]["role"], "developer", "只有图片/工具输出里有 json 时要补提示");
        assert_eq!(input.as_array().unwrap().len(), 3);
        // content 数组里的文字 part 提到 JSON 就不补
        let part_word = with_format(json!([{"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": "Return JSON."}]}]));
        assert_eq!(input_text(&render_http_body(&part_word).unwrap()), input_text(&part_word), "文字 part 有 JSON 不补");
        assert!(JSON_HINT_TEXT.contains("json"), "提示里要有小写 json");
    }

    #[test]
    fn max_output_tokens_below_upstream_minimum_is_raised() {
        for (given, expected) in [(8, json!(16)), (16, json!(16)), (4096, json!(4096))] {
            let raw = scrambled_body(json!([{"type": "message", "role": "user", "content": []}]))
                .replace("\"stream\":true", &format!("\"stream\":true,\"max_output_tokens\":{given}"));
            let body: Value = serde_json::from_str(&raw).unwrap();
            for (name, rendered) in [
                ("WS 正式帧", build_ws_request(&raw, &body, None, None, false, None).unwrap()),
                ("HTTP 请求体", render_http_body(&raw).unwrap()),
            ] {
                let parsed: Value = serde_json::from_str(&rendered).unwrap();
                assert_eq!(parsed["max_output_tokens"], expected, "{name}: 给 {given}");
            }
        }
        let raw = scrambled_body(json!([{"type": "message", "role": "user", "content": []}]));
        assert!(!render_http_body(&raw).unwrap().contains("max_output_tokens"), "没带就不补");
    }

    #[test]
    fn reasoning_plaintext_content_is_removed() {
        // 线上 2026-11-22:推理条目带 reasoning_text → 400 "input[84].content: array too long"
        let raw = scrambled_body(json!([
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
            {"type": "reasoning", "id": "rs_a", "summary": [{"type": "summary_text", "text": "s"}],
             "content": [{"type": "reasoning_text", "text": "明文推理"}], "encrypted_content": "gAAAA1"},
            {"type": "reasoning", "id": "rs_b", "summary": [], "content": [], "encrypted_content": "gAAAA2"},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]}
        ]));
        let body: Value = serde_json::from_str(&raw).unwrap();
        for (name, rendered) in [
            ("WS 正式帧", build_ws_request(&raw, &body, None, None, false, None).unwrap()),
            ("HTTP 请求体", render_http_body(&raw).unwrap()),
        ] {
            let input = serde_json::from_str::<Value>(&rendered).unwrap()["input"].as_array().unwrap().clone();
            assert_eq!(input.len(), 4, "{name}: 条目一条不少");
            assert!(input[1].get("content").is_none(), "{name}: 明文推理去掉");
            assert_eq!(input[1]["encrypted_content"], "gAAAA1", "{name}: 密文保留");
            assert_eq!(input[1]["summary"][0]["text"], "s", "{name}: 摘要保留");
            assert_eq!(input[2]["content"], json!([]), "{name}: 空 content 原样不动");
            assert_eq!(input[0]["content"][0]["text"], "hi", "{name}: 消息不受影响");
        }
    }

    #[test]
    fn foreign_history_items_are_dropped_or_stripped() {
        let raw = scrambled_body(json!([
            {"type": "message", "role": "developer", "content": []},
            {"type": "reasoning", "id": "rs_ok", "summary": [], "encrypted_content": "gAAAA1"},
            {"type": "custom_tool_call", "id": "ctc_ok", "call_id": "call_a", "name": "exec", "input": "x"},
            {"type": "custom_tool_call_output", "id": "ctco_a", "call_id": "call_a", "output": "1"},
            {"type": "reasoning", "id": "item_devin", "summary": [], "encrypted_content": "devin1"},
            {"z": 1, "type": "custom_tool_call", "id": "call_b", "call_id": "call_b", "name": "exec", "input": "y"},
            {"type": "custom_tool_call_output", "id": "ctco_b", "call_id": "call_b", "output": "2"},
            {"type": "function_call", "id": "call_c", "call_id": "call_c", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "id": "fco_c", "call_id": "call_c", "output": "3"},
            {"type": "message", "id": "item_m", "role": "assistant", "content": []},
            {"type": "message", "id": "msg_input_u", "role": "user", "content": []}
        ]));
        let body: Value = serde_json::from_str(&raw).unwrap();
        for (name, rendered) in [
            ("WS 正式帧", build_ws_request(&raw, &body, None, None, false, None).unwrap()),
            ("HTTP 请求体", render_http_body(&raw).unwrap()),
        ] {
            let input = serde_json::from_str::<Value>(&rendered).unwrap()["input"].as_array().unwrap().clone();
            let ids: Vec<Value> = input.iter().map(|item| item["id"].clone()).collect();
            assert_eq!(
                ids,
                vec![
                    Value::Null, json!("rs_ok"), json!("ctc_ok"), json!("ctco_a"),
                    Value::Null, json!("ctco_b"), Value::Null, json!("fco_c"), Value::Null, json!("msg_input_u")
                ],
                "{name}: 外来推理整条丢掉、外来 id 删掉,其余原样"
            );
            assert!(!rendered.contains("devin1"), "{name}");
            assert!(
                rendered.contains(r#"{"call_id":"call_b","input":"y","name":"exec","type":"custom_tool_call","z":1}"#),
                "{name} 删 id 不动其余字节: {rendered}"
            );
        }
    }

    #[test]
    fn clean_history_is_sent_byte_for_byte() {
        let raw = scrambled_body(json!([
            {"type": "message", "role": "user", "content": []},
            {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "gAAAA1"},
            {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_1", "output": "ok"}
        ]));
        let input_text = |text: &str| RawObject::parse(text).unwrap().get("input").unwrap().get().to_owned();
        assert_eq!(input_text(&render_http_body(&raw).unwrap()), input_text(&raw));
    }

    #[test]
    fn reasoning_without_ciphertext_is_dropped() {
        let raw = scrambled_body(json!([
            {"type": "message", "role": "user", "content": []},
            {"type": "reasoning", "id": "rs_missing", "summary": []},
            {"type": "reasoning", "id": "rs_null", "summary": [], "encrypted_content": null},
            {"type": "reasoning", "id": "rs_empty", "summary": [], "encrypted_content": ""},
            {"type": "reasoning", "id": "rs_ok", "summary": [], "encrypted_content": "gAAAA1"},
            {"type": "message", "role": "assistant", "content": []}
        ]));
        let http: Value = serde_json::from_str(&render_http_body(&raw).unwrap()).unwrap();
        let ids: Vec<Value> = http["input"].as_array().unwrap().iter().map(|i| i["id"].clone()).collect();
        assert_eq!(ids, vec![Value::Null, json!("rs_ok"), Value::Null]);
    }

    fn body_with_tools(tools: Value) -> String {
        let mut body: Value = serde_json::from_str(&scrambled_body(json!([
            {"type": "message", "role": "user", "content": []}
        ])))
        .unwrap();
        body["tools"] = tools;
        body.to_string()
    }

    #[test]
    fn function_tools_without_strict_get_strict_false() {
        let one_of = json!({
            "additionalProperties": false,
            "oneOf": [
                {"additionalProperties": false, "properties": {"code": {"type": "string"}}, "required": ["code"], "type": "object"},
                {"additionalProperties": false, "properties": {"done": {"type": "string"}}, "required": ["done"], "type": "object"}
            ],
            "properties": {"code": {"type": "string"}, "done": {"type": "string"}},
            "type": "object"
        });
        let raw = body_with_tools(json!([
            {"type": "function", "name": "js", "description": "d", "parameters": one_of},
            {"type": "function", "name": "nul", "description": "d", "strict": null, "parameters": {}},
            {"type": "function", "name": "on", "description": "d", "strict": true, "parameters": {}},
            {"type": "function", "name": "off", "description": "d", "strict": false, "parameters": {}},
            {"type": "custom", "name": "exec", "description": "d", "format": {"type": "grammar"}},
            {"type": "namespace", "name": "collab", "description": "d", "tools": [
                {"type": "function", "name": "spawn", "description": "d", "parameters": {}},
                {"type": "function", "name": "wait", "description": "d", "strict": true, "parameters": {}}
            ]},
            {"type": "web_search"}
        ]));
        let body: Value = serde_json::from_str(&raw).unwrap();
        for (name, rendered) in [
            ("预热帧", build_prewarm(&raw, &body).unwrap()),
            ("WS 正式帧", build_ws_request(&raw, &body, None, None, false, None).unwrap()),
            ("HTTP 请求体", render_http_body(&raw).unwrap()),
        ] {
            let tools = serde_json::from_str::<Value>(&rendered).unwrap()["tools"].clone();
            let strict: Vec<Value> = tools.as_array().unwrap().iter().map(|t| t["strict"].clone()).collect();
            assert_eq!(
                strict,
                vec![json!(false), json!(false), json!(true), json!(false), Value::Null, Value::Null, Value::Null],
                "{name}: 只给没写 strict 的函数工具补 false"
            );
            assert_eq!(tools[0]["parameters"], one_of, "{name}: schema 原样");
            assert!(tools[4].get("strict").is_none() && tools[6].get("strict").is_none(), "{name}");
            let inner: Vec<Value> = tools[5]["tools"].as_array().unwrap().iter().map(|t| t["strict"].clone()).collect();
            assert_eq!(inner, vec![json!(false), json!(true)], "{name}: 命名空间里的函数同样补");
        }
    }

    #[test]
    fn tools_with_explicit_strict_are_sent_byte_for_byte() {
        let raw = body_with_tools(json!([
            {"type": "function", "name": "a", "description": "d", "strict": false, "parameters": {"type": "object"}},
            {"type": "custom", "name": "exec", "description": "d"},
            {"type": "namespace", "name": "n", "tools": [{"type": "function", "name": "b", "strict": false, "parameters": {}}]}
        ]));
        let tools_text = |text: &str| RawObject::parse(text).unwrap().get("tools").unwrap().get().to_owned();
        assert_eq!(tools_text(&render_http_body(&raw).unwrap()), tools_text(&raw));
    }

    #[test]
    fn system_role_messages_become_developer() {
        let raw = scrambled_body(json!([
            {"type": "message", "role": "system", "content": [{"type": "input_text", "text": "s"}]},
            {"role": "system", "content": "short form"},
            {"type": "message", "role": "user", "content": []},
            {"type": "message", "role": "developer", "content": []}
        ]));
        let body: Value = serde_json::from_str(&raw).unwrap();
        for (name, rendered) in [
            ("WS 正式帧", build_ws_request(&raw, &body, None, None, false, None).unwrap()),
            ("预热帧", build_prewarm(&raw, &body).unwrap()),
            ("HTTP 请求体", render_http_body(&raw).unwrap()),
        ] {
            let parsed: Value = serde_json::from_str(&rendered).unwrap();
            let roles: Vec<&str> = parsed["input"].as_array().unwrap().iter().map(|i| i["role"].as_str().unwrap()).collect();
            assert!(!roles.contains(&"system"), "{name}: {roles:?}");
            assert_eq!(roles[0], "developer", "{name}");
        }
        let http: Value = serde_json::from_str(&render_http_body(&raw).unwrap()).unwrap();
        let roles: Vec<&str> = http["input"].as_array().unwrap().iter().map(|i| i["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["developer", "developer", "user", "developer"]);
        assert_eq!(http["input"][1]["content"], "short form", "内容不动");
    }

    #[test]
    fn prewarm_frame_order_and_turn_metadata_keep_codex_order() {
        let raw = scrambled_body(json!([{"type": "message", "role": "developer"}, {"type": "message", "role": "user"}]));
        let body: Value = serde_json::from_str(&raw).unwrap();
        let prewarm = build_prewarm(&raw, &body).unwrap();
        assert_eq!(
            keys(&prewarm),
            vec![
                "type", "model", "stream", "input", "tool_choice", "parallel_tool_calls", "reasoning",
                "store", "include", "prompt_cache_key", "text", "generate", "client_metadata"
            ]
        );
        let parsed: Value = serde_json::from_str(&prewarm).unwrap();
        assert_eq!(parsed["generate"], false);
        assert_eq!(parsed["input"].as_array().unwrap().len(), 1);
        let turn_text = parsed["client_metadata"]["x-codex-turn-metadata"].as_str().unwrap();
        // 原位改值、删键,不重排:installation_id 仍在最前,model 仍在最后。
        assert_eq!(
            keys(turn_text),
            vec!["installation_id", "session_id", "thread_id", "turn_id", "request_kind", "model"]
        );
        let turn: Value = serde_json::from_str(turn_text).unwrap();
        assert_eq!(turn["turn_id"], "");
        assert_eq!(turn["request_kind"], "prewarm");
    }

    #[test]
    fn nested_values_keep_client_bytes() {
        // reasoning 的真 Codex 顺序是 effort 在前;Value 重新序列化会排成 context 在前。
        let raw = r#"{"model":"m","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],"reasoning":{"effort":"high","context":"all_turns"},"client_metadata":{}}"#;
        let body: Value = serde_json::from_str(raw).unwrap();
        let frame = build_ws_request(raw, &body, None, None, false, None).unwrap();
        assert!(frame.contains(r#""reasoning":{"effort":"high","context":"all_turns"}"#), "{frame}");
        assert!(frame.contains(r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}"#));
    }

    #[test]
    fn lite_prewarm_is_empty_and_formal_after_prewarm_keeps_full_input() {
        let raw = r#"{"model":"gpt-lite","input":[{"type":"additional_tools"},{"type":"message","role":"user"}],"client_metadata":{}}"#;
        let body: Value = serde_json::from_str(raw).unwrap();
        let prewarm: Value = serde_json::from_str(&build_prewarm(raw, &body).unwrap()).unwrap();
        assert_eq!(prewarm["input"], json!([]));
        assert_eq!(
            prewarm["client_metadata"]["ws_request_header_x_openai_internal_codex_responses_lite"],
            "true"
        );
        let formal: Value =
            serde_json::from_str(&build_ws_request(raw, &body, Some("w".to_owned()), None, true, None).unwrap()).unwrap();
        assert_eq!(formal["input"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn full_model_formal_after_prewarm_skips_first_item() {
        let raw = r#"{"input":[{"type":"message","role":"developer"},{"type":"message","role":"user"}]}"#;
        let body: Value = serde_json::from_str(raw).unwrap();
        let formal: Value =
            serde_json::from_str(&build_ws_request(raw, &body, Some("warm-id".to_owned()), None, true, None).unwrap())
                .unwrap();
        assert_eq!(formal["previous_response_id"], "warm-id");
        assert_eq!(formal["input"], json!([{"type": "message", "role": "user"}]));
        assert!(formal.get("generate").is_none());
    }

    #[test]
    fn incremental_frame_sends_raw_suffix() {
        let raw = r#"{"input":[{"type":"message","role":"user"},{"z":1,"call_id":"c","type":"function_call_output"}]}"#;
        let body: Value = serde_json::from_str(raw).unwrap();
        let incremental = vec![body["input"][1].clone()];
        let frame = build_ws_request(raw, &body, Some("r".to_owned()), Some(incremental), false, None).unwrap();
        assert!(frame.contains(r#""input":[{"z":1,"call_id":"c","type":"function_call_output"}]"#), "{frame}");
    }

    #[test]
    fn incremental_mismatch_falls_back_to_values() {
        let raw = r#"{"input":[{"type":"message"}]}"#;
        let body: Value = serde_json::from_str(raw).unwrap();
        let other = vec![json!({"type": "other"}), json!({"type": "more"})];
        let frame: Value =
            serde_json::from_str(&build_ws_request(raw, &body, None, Some(other.clone()), false, None).unwrap()).unwrap();
        assert_eq!(frame["input"], Value::Array(other));
    }

    #[test]
    fn http_body_follows_responses_api_request_order() {
        let raw = scrambled_body(json!([]));
        let rendered = render_http_body(&raw).unwrap();
        assert_eq!(
            keys(&rendered),
            vec![
                "model", "stream", "input", "tool_choice", "parallel_tool_calls", "reasoning", "store",
                "include", "prompt_cache_key", "text", "client_metadata"
            ]
        );
        // 只重排,内容不变。
        assert_eq!(serde_json::from_str::<Value>(&rendered).unwrap(), serde_json::from_str::<Value>(&raw).unwrap());
    }

    #[test]
    fn unknown_client_keys_sit_before_client_metadata() {
        let raw = r#"{"instructions":"x","client_metadata":{},"max_output_tokens":5,"model":"m","input":[]}"#;
        assert_eq!(
            keys(&render_http_body(raw).unwrap()),
            // 客户端没带 stream 时补上 true(真 Codex 恒带),按结构体顺序排在 model 之后。
            vec!["model", "stream", "input", "instructions", "max_output_tokens", "client_metadata"]
        );
    }

    #[test]
    fn real_codex_http_body_is_unchanged_apart_from_metadata_order() {
        // 真 Codex 0.170 HTTP 体(s2_http_fallback 抓包的形态),顶层已是结构体顺序。
        let raw = r#"{"model":"gpt-6.2-sol","stream":true,"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],"tool_choice":"auto","parallel_tool_calls":false,"reasoning":{"effort":"low","context":"all_turns"},"store":false,"include":["reasoning.encrypted_content"],"prompt_cache_key":"k","text":{"verbosity":"low"},"client_metadata":{"a":"1"}}"#;
        assert_eq!(render_http_body(raw).unwrap(), raw);
    }
}
