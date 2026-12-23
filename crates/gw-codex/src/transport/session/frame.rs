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

use super::request_has_deferred_tools;
#[cfg(test)]
use super::request_is_lite;
use crate::raw_json::{raw_array, RawObject};
use crate::transport::TransportError;
use crate::vendor::responses_metadata::{
    ALLOWED_CLIENT_METADATA_KEYS, ALLOWED_TURN_METADATA_KEYS, GUARDIAN_CREDITS_REQUESTED_KEY,
    HTTP_ALLOWED_CLIENT_METADATA_KEYS, PREWARM_ALLOWED_CLIENT_METADATA_KEYS,
    PREWARM_ALLOWED_TURN_METADATA_KEYS, WS_LITE_HEADER_KEY, WS_STREAM_START_MS_KEY,
};

#[derive(Clone, Copy, Eq, PartialEq)]
enum FrameMode {
    WsPrewarm,
    WsFormal,
    Http,
}

/// WS 预热帧（非 lite）顶层严格键白名单及字段顺序（`ResponseCreateWsRequest`，对齐 `0.178.0`）。
const WS_PREWARM_TOP_LEVEL_KEYS: &[&str] = &[
    "type",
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
    "generate",
    "client_metadata",
    "request_country",
];

/// WS 预热帧（lite）顶层严格键白名单（不含顶层 `tools` 与 `previous_response_id`）。
const WS_PREWARM_LITE_TOP_LEVEL_KEYS: &[&str] = &[
    "type",
    "model",
    "stream",
    "service_tier",
    "input",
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
    "client_metadata",
    "request_country",
];

/// WS 正式帧顶层严格键白名单及字段顺序（不含 `generate`）。
const WS_FORMAL_TOP_LEVEL_KEYS: &[&str] = &[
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
    "client_metadata",
    "access_programs",
    "request_country",
];

/// HTTP `ResponsesApiRequest` 顶层严格键白名单及字段顺序（不含 `type` / `generate` / `previous_response_id`）。
const HTTP_BODY_TOP_LEVEL_KEYS: &[&str] = &[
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
    "client_metadata",
    "access_programs",
    "request_country",
];

/// 预热帧:`generate:false`，对齐官方 `0.178.0` CLI / Desktop 实包：
/// - lite 模型 `input` 恒为空数组 `[]`（不含顶层 `tools`，所有 `additional_tools` 与消息留在正式首轮）；
/// - 非 lite 模型仅当存在 2+ 条目且首条为 `developer`/`system` 消息时带首条；
/// 绝不把 `user` 消息塞进 prewarm，也绝不吞掉唯一条目导致正式轮发空 `input: []`。
#[cfg(test)]
pub(super) fn build_prewarm(raw_body: &str, body: &Value) -> Result<String, TransportError> {
    build_prewarm_with_guardian(raw_body, body, request_is_lite(body), false)
}

pub(super) fn build_prewarm_with_guardian(
    raw_body: &str,
    body: &Value,
    is_lite: bool,
    guardian_hint: bool,
) -> Result<String, TransportError> {
    let src = RawObject::parse(raw_body)?;
    let is_guardian = guardian_hint || is_guardian_frame(&src);
    let has_deferred_tools = request_has_deferred_tools(body);
    let allowed = if is_lite {
        WS_PREWARM_LITE_TOP_LEVEL_KEYS
    } else {
        WS_PREWARM_TOP_LEVEL_KEYS
    };
    let mut frame = RawObject::new();
    for &key in allowed {
        if is_guardian && key == "service_tier" {
            continue;
        }
        if has_deferred_tools && key == "tools" {
            continue;
        }
        if let Some(raw_val) = src.get(key) {
            frame.set_raw(key, raw_val.to_owned());
        }
    }
    frame.set("type", "response.create")?;
    frame.set("generate", &false)?;
    let take_first = !has_deferred_tools && prewarm_takes_first_item(&src, is_lite);
    let input: Vec<Box<RawValue>> = if take_first {
        input_items(&src).into_iter().take(1).collect()
    } else {
        Vec::new()
    };
    frame.set("input", &input)?;
    if is_lite {
        normalize_lite_frame(&mut frame)?;
    }
    update_turn_metadata(&mut frame, true)?;
    stamp_ws_metadata(&mut frame, is_lite, true, None, is_guardian)?;
    Ok(finish(
        frame,
        allowed,
        FrameMode::WsPrewarm,
        false,
        Some(body),
        is_lite,
    ))
}

/// 正式 WS 帧。`incremental` 是 [`super::incremental_input`] 算出的本轮新增条目(当前 input 的后缀)。
#[cfg(test)]
pub(super) fn build_ws_request(
    raw_body: &str,
    body: &Value,
    previous_response_id: Option<String>,
    incremental: Option<Vec<Value>>,
    after_prewarm: bool,
    turn_state: Option<&str>,
) -> Result<String, TransportError> {
    build_ws_request_with_guardian(
        raw_body,
        body,
        previous_response_id,
        incremental,
        after_prewarm,
        turn_state,
        request_is_lite(body),
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_ws_request_with_guardian(
    raw_body: &str,
    body: &Value,
    previous_response_id: Option<String>,
    incremental: Option<Vec<Value>>,
    after_prewarm: bool,
    turn_state: Option<&str>,
    is_lite: bool,
    guardian_hint: bool,
) -> Result<String, TransportError> {
    let src = RawObject::parse(raw_body)?;
    let is_guardian = guardian_hint || is_guardian_frame(&src);
    let mut frame = RawObject::new();
    for &key in WS_FORMAL_TOP_LEVEL_KEYS {
        if key == "previous_response_id" {
            continue;
        }
        if is_guardian && key == "service_tier" {
            continue;
        }
        if let Some(raw_val) = src.get(key) {
            frame.set_raw(key, raw_val.to_owned());
        }
    }
    frame.set("type", "response.create")?;
    if let Some(id) = previous_response_id {
        frame.set("previous_response_id", &id)?;
    }
    let is_incremental = incremental.is_some();
    if is_lite {
        normalize_lite_frame(&mut frame)?;
    }
    if let Some(incremental) = incremental {
        let items = incremental_items(&src, &incremental)?;
        frame.set("input", &items)?;
    } else if after_prewarm && prewarm_takes_first_item(&src, is_lite) {
        let items: Vec<Box<RawValue>> = input_items(&src).into_iter().skip(1).collect();
        frame.set("input", &items)?;
    }
    stamp_ws_metadata(&mut frame, is_lite, false, turn_state, is_guardian)?;
    Ok(finish(
        frame,
        WS_FORMAL_TOP_LEVEL_KEYS,
        FrameMode::WsFormal,
        is_incremental,
        Some(body),
        is_lite,
    ))
}

/// 在 WS 101 握手完成后、真正发送帧之前刷新 `client_metadata["x-codex-ws-stream-request-start-ms"]`，
/// 确保时间戳严格晚于握手完成时刻（对齐官方 `0.178.0` 实包时序）。
pub(super) fn refresh_ws_stream_start_ms(raw_frame: &str) -> Result<String, TransportError> {
    let mut frame = RawObject::parse(raw_frame)?;
    if let Some(mut metadata) = client_metadata(&frame) {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .to_string();
        metadata.set(WS_STREAM_START_MS_KEY, &millis)?;
        frame.set("client_metadata", &metadata)?;
    }
    Ok(frame.to_json())
}

fn is_guardian_frame(frame: &RawObject) -> bool {
    if frame
        .get_str("prompt_cache_key")
        .is_some_and(|k| k.starts_with("guardian:") || k.starts_with("guardian-v2:"))
    {
        return true;
    }
    client_metadata(frame).is_some_and(|m| {
        m.get_str("x-openai-subagent")
            .is_some_and(|s| crate::translator::is_guardian_subagent_value(&s))
            || m.get_str("parent_response_id")
                .is_some_and(|s| !s.trim().is_empty())
            || m.get_str("x-codex-turn-metadata")
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| v.as_object().cloned())
                .is_some_and(|tm| {
                    tm.get("guardian_classifier_source_thread_id")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                        || tm
                            .get("thread_source")
                            .and_then(Value::as_str)
                            .is_some_and(|s| matches!(s, "guardian_review" | "guardian_classifier"))
                        || tm
                            .get("turn_trigger")
                            .and_then(Value::as_str)
                            .is_some_and(|s| matches!(s, "guardian_review" | "guardian_classifier"))
                })
    })
}

/// HTTP 请求体:严格按 `HTTP_BODY_TOP_LEVEL_KEYS` 与 `HTTP_ALLOWED_CLIENT_METADATA_KEYS` 白名单全新重建
/// （绝不夹带 WS 专属的 `ws_request_header_*` 或 `x-codex-ws-stream-request-start-ms`）、
/// 补齐官方 `client.rs:1645-1656` 的 `guardian_credits_requested: "true"`（Guardian Reviewer/Classifier 除外）、打乱 `client_metadata`。
#[cfg(test)]
pub(super) fn render_http_body(raw_body: &str) -> Result<String, TransportError> {
    render_http_body_with_guardian(raw_body, false, false)
}

pub(super) fn render_http_body_with_guardian(
    raw_body: &str,
    is_lite_hint: bool,
    guardian_hint: bool,
) -> Result<String, TransportError> {
    let src = RawObject::parse(raw_body)?;
    let is_guardian = guardian_hint || is_guardian_frame(&src);
    let mut frame = RawObject::new();
    for &key in HTTP_BODY_TOP_LEVEL_KEYS {
        if is_guardian && key == "service_tier" {
            continue;
        }
        if let Some(raw_val) = src.get(key) {
            frame.set_raw(key, raw_val.to_owned());
        }
    }
    let is_lite = is_lite_hint || frame_is_lite(&frame);
    if is_lite {
        normalize_lite_frame(&mut frame)?;
    }
    if let Some(src_metadata) = client_metadata(&frame) {
        let mut clean_metadata = RawObject::new();
        for (k, v) in src_metadata.iter() {
            if !HTTP_ALLOWED_CLIENT_METADATA_KEYS.contains(&k)
                || k == GUARDIAN_CREDITS_REQUESTED_KEY
            {
                continue;
            }
            clean_metadata.set_raw(k, v.to_owned());
        }
        if !is_guardian {
            clean_metadata.set(GUARDIAN_CREDITS_REQUESTED_KEY, "true")?;
        }
        frame.set("client_metadata", &clean_metadata)?;
    }
    Ok(finish(
        frame,
        HTTP_BODY_TOP_LEVEL_KEYS,
        FrameMode::Http,
        false,
        None,
        is_lite,
    ))
}

/// 判断预热帧是否应携带 `input[0]`（对齐官方 `0.178.0` 实包）：
/// - lite 模型恒返回 `false`（预热帧 `input: []`，`additional_tools` 与所有消息留在正式首轮）；
/// - 非 lite 模型仅当至少有 2 条条目且首条为 `developer`/`system` 基础指令消息时返回 `true`。
fn prewarm_takes_first_item(frame: &RawObject, is_lite: bool) -> bool {
    if is_lite {
        return false;
    }
    #[derive(serde::Deserialize)]
    struct ItemHead<'a> {
        #[serde(borrow, rename = "type")]
        kind: Option<&'a str>,
        #[serde(borrow)]
        role: Option<&'a str>,
    }
    let items = input_items(frame);
    if items.len() < 2 {
        return false;
    }
    serde_json::from_str::<ItemHead>(items[0].get())
        .ok()
        .is_some_and(|head| {
            let kind_ok = head.kind.is_none() || head.kind == Some("message");
            kind_ok
                && head
                    .role
                    .is_some_and(|role| matches!(role, "developer" | "system"))
        })
}

/// 与 [`super::request_is_lite`] 同一判据：显式 WS Lite 头 / `models.json` 声明 Lite / 未知模型携带 `additional_tools`
/// （已知非 Lite 模型如 `gpt-5.4` 携带 guardian `additional_tools` 不得误判为 Lite）。
fn frame_is_lite(frame: &RawObject) -> bool {
    let model = frame.get_str("model");
    if model
        .as_deref()
        .is_some_and(crate::translator::model_uses_responses_lite)
    {
        return true;
    }
    if model
        .as_deref()
        .is_some_and(crate::translator::model_is_known_non_lite)
    {
        return false;
    }
    if client_metadata(frame).is_some_and(|m| {
        m.get_str(WS_LITE_HEADER_KEY)
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    }) {
        return true;
    }
    if crate::translator::is_guardian_classifier_raw(frame) {
        return true;
    }
    #[derive(serde::Deserialize)]
    struct TypeOnly<'a> {
        #[serde(borrow, rename = "type")]
        kind: Option<&'a str>,
    }
    input_items(frame).iter().any(|item| {
        serde_json::from_str::<TypeOnly>(item.get())
            .is_ok_and(|parsed| parsed.kind == Some("additional_tools"))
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
    if reasoning.get_str("context").as_deref() == Some("all_turns") {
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
    let (mut dropped, mut stripped, mut demoted, mut cleared, mut typed) = (0usize, 0usize, 0usize, 0usize, 0usize);
    for item in items {
        let Ok(head) = serde_json::from_str::<Head>(item.get()) else {
            // fail-closed：非对象或解析失败的脏条目一律丢弃，绝不原样放行。
            dropped += 1;
            continue;
        };
        // 不带 type 的简写消息(`{"role": …, "content": …}`)补齐 `"type": "message"`（与真 Codex 0.177.3 一致）
        let missing_message_type = head.kind.is_none() && head.role.is_some();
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
        if !foreign_id && !system_role && !reasoning_text && !missing_message_type {
            kept.push(item);
            continue;
        }
        let src_obj = RawObject::parse(item.get())?;
        let mut rebuilt = RawObject::new();
        if missing_message_type {
            rebuilt.set("type", "message")?;
            typed += 1;
        }
        for (k, v) in src_obj.iter() {
            if k == "id" && foreign_id {
                stripped += 1;
                continue;
            }
            if k == "content" && reasoning_text {
                cleared += 1;
                continue;
            }
            if k == "role" && system_role {
                rebuilt.set("role", "developer")?;
                demoted += 1;
                continue;
            }
            if k == "type" && missing_message_type {
                continue;
            }
            rebuilt.set_raw(k, v.to_owned());
        }
        kept.push(serde_json::value::to_raw_value(&rebuilt)?);
    }
    if dropped + stripped > 0 {
        tracing::warn!(dropped, stripped, "codex input 里有上游还原不了的推理条目或别家 id:推理已丢弃,不合规 id 已删除");
    }
    if cleared > 0 {
        tracing::debug!(cleared, "codex 推理条目带的明文推理(content)已去掉,只留摘要与密文");
    }
    if dropped + stripped + demoted + cleared + typed > 0 {
        if demoted > 0 {
            tracing::debug!(demoted, "codex system 角色消息已改为 developer");
        }
        if typed > 0 {
            tracing::debug!(typed, "codex 简写消息已补齐 type=message");
        }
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
        // strict 为 null 也按没写处理；按精确字段白名单重建，绝不透传未知键。
        Some("function") if head.strict.is_none_or(|raw| raw.get() == "null") => {
            let src = RawObject::parse(tool.get())?;
            let mut object = src.rebuild_whitelisted(&[
                "type",
                "name",
                "description",
                "strict",
                "defer_loading",
                "parameters",
            ]);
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
            let src = RawObject::parse(tool.get())?;
            let mut object = src.rebuild_whitelisted(&["type", "name", "description", "tools"]);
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

fn message_value_mentions_json(v: &serde_json::Value) -> bool {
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

fn derive_lite_hint_create_time(frame: &RawObject, items: &[Box<RawValue>]) -> f64 {
    for item in items {
        if let Ok(v) = serde_json::from_str::<Value>(item.get()) {
            if let Some(ct) = v
                .pointer("/internal_chat_message_metadata_passthrough/create_time")
                .and_then(Value::as_f64)
            {
                return ct;
            }
        }
    }
    if let Some(cm) = client_metadata(frame) {
        if let Some(raw_turn) = cm.get_str("x-codex-turn-metadata") {
            if let Ok(v) = serde_json::from_str::<Value>(&raw_turn) {
                if let Some(ms) = v.get("turn_started_at_unix_ms").and_then(Value::as_u64) {
                    return (ms as f64) / 1000.0;
                }
            }
        }
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    (now_ms as f64) / 1000.0
}

fn ensure_json_hint(
    frame: &mut RawObject,
    is_prewarm: bool,
    is_incremental: bool,
    logical_body: Option<&Value>,
    is_lite: bool,
) -> Result<(), TransportError> {
    // 预热帧与多轮增量帧不再重复注入 JSON 提示：首轮完整历史已满足，避免多轮堆积重复 developer 提示。
    if is_prewarm || is_incremental {
        return Ok(());
    }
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
    #[derive(serde::Deserialize)]
    struct TypeOnly<'a> {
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
    if let Some(logical) = logical_body {
        if logical
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(message_value_mentions_json))
        {
            return Ok(());
        }
    }
    let items = input_items(frame);
    if items.iter().any(|item| message_mentions_json(item)) {
        return Ok(());
    }
    // P2-2：绝不挤占 input[0] 的前导 additional_tools；Lite 帧同步合成 msg_<uuid> 与 passthrough。
    let leading_additional = items
        .iter()
        .take_while(|item| {
            serde_json::from_str::<TypeOnly>(item.get())
                .is_ok_and(|parsed| parsed.kind == Some("additional_tools"))
        })
        .count();
    let hint_msg = if is_lite {
        let cm = client_metadata(frame);
        let thread_id = frame
            .get_str("prompt_cache_key")
            .or_else(|| cm.as_ref().and_then(|m| m.get_str("thread_id")))
            .or_else(|| cm.as_ref().and_then(|m| m.get_str("session_id")))
            .unwrap_or_else(|| "json-hint".to_owned());
        let create_time = derive_lite_hint_create_time(frame, &items);
        crate::translator::build_lite_json_hint_message(&thread_id, create_time, JSON_HINT_TEXT)?
    } else {
        let mut hint_part = RawObject::new();
        hint_part.set("type", "input_text")?;
        hint_part.set("text", JSON_HINT_TEXT)?;
        let mut msg = RawObject::new();
        msg.set("type", "message")?;
        msg.set("role", "developer")?;
        msg.set("content", &[hint_part])?;
        msg
    };
    let hint = serde_json::value::to_raw_value(&hint_msg)?;
    let mut patched = Vec::with_capacity(items.len() + 1);
    patched.extend_from_slice(&items[..leading_additional]);
    patched.push(hint);
    patched.extend_from_slice(&items[leading_additional..]);
    frame.set("input", &patched)?;
    tracing::debug!(
        leading_additional,
        is_lite,
        "codex JSON 模式但 input 里没有 json 字样,已在前导 additional_tools 后补开发者提示"
    );
    Ok(())
}

fn finish(
    mut frame: RawObject,
    allowed_keys: &[&str],
    mode: FrameMode,
    is_incremental: bool,
    logical_body: Option<&Value>,
    is_lite: bool,
) -> String {
    let is_prewarm = mode == FrameMode::WsPrewarm;
    // 上游只收流式(真 Codex 恒发 `"stream": true`);客户端要非流式时由 worker 收齐流再拼成整包。
    // 2026-11-20 线上:DOG 渠道测试发了 `stream: false`,原样转发后上游回 400 "Stream must be set to true"。
    if frame.set("stream", &true).is_err() {
        tracing::warn!("codex 报文写入 stream=true 失败,按原文发送");
    }
    if let Err(error) = normalize_input_items(&mut frame) {
        tracing::warn!(%error, "codex 规整 input 条目失败,按原文发送");
    }
    if let Err(error) = normalize_tools(&mut frame) {
        tracing::warn!(%error, "codex 规整工具定义失败,按原文发送");
    }
    if let Err(error) = ensure_json_hint(&mut frame, is_prewarm, is_incremental, logical_body, is_lite) {
        tracing::warn!(%error, "codex 补 JSON 提示失败,按原文发送");
    }
    if let Some(src_metadata) = frame
        .get("client_metadata")
        .and_then(|raw| RawObject::parse(raw.get()).ok())
    {
        let cm_allowed = match mode {
            FrameMode::WsPrewarm => PREWARM_ALLOWED_CLIENT_METADATA_KEYS,
            FrameMode::WsFormal => ALLOWED_CLIENT_METADATA_KEYS,
            FrameMode::Http => HTTP_ALLOWED_CLIENT_METADATA_KEYS,
        };
        let mut clean_metadata = src_metadata.rebuild_whitelisted(cm_allowed);
        clean_metadata.shuffle();
        if let Ok(raw) = serde_json::value::to_raw_value(&clean_metadata) {
            frame.set_raw("client_metadata", raw);
        }
    }
    // 最终出站帧严格从全新 RawObject 按白名单键序重建，杜绝任何未授权顶层键夹带透传。
    frame.rebuild_whitelisted(allowed_keys).to_json()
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
    is_prewarm: bool,
    turn_state: Option<&str>,
    is_guardian_reviewer: bool,
) -> Result<(), TransportError> {
    let Some(src_metadata) = client_metadata(frame) else {
        return Ok(());
    };
    let allowed = if is_prewarm {
        PREWARM_ALLOWED_CLIENT_METADATA_KEYS
    } else {
        ALLOWED_CLIENT_METADATA_KEYS
    };
    // 严格从全新 RawObject::new() 按白名单重建 client_metadata，显式写入受控字段（零黑名单删除）。
    let mut metadata = RawObject::new();
    for (k, v) in src_metadata.iter() {
        if !allowed.contains(&k) {
            continue;
        }
        if matches!(
            k,
            "x-codex-ws-stream-request-start-ms"
                | GUARDIAN_CREDITS_REQUESTED_KEY
                | WS_LITE_HEADER_KEY
                | "x-codex-turn-state"
        ) {
            continue;
        }
        metadata.set_raw(k, v.to_owned());
    }
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .to_string();
    metadata.set("x-codex-ws-stream-request-start-ms", &millis)?;
    if !is_guardian_reviewer {
        metadata.set(GUARDIAN_CREDITS_REQUESTED_KEY, "true")?;
    }
    if is_lite {
        metadata.set(WS_LITE_HEADER_KEY, "true")?;
    }
    if let Some(turn_state) = turn_state {
        metadata.set("x-codex-turn-state", turn_state)?;
    }
    frame.set("client_metadata", &metadata)?;
    Ok(())
}

/// 预热帧严格按正向白名单重建 `client_metadata` 与 `x-codex-turn-metadata`（零黑名单删除）。
fn update_turn_metadata(frame: &mut RawObject, prewarm: bool) -> Result<(), TransportError> {
    let Some(src_metadata) = client_metadata(frame) else {
        return Ok(());
    };
    let cm_allowed = if prewarm {
        PREWARM_ALLOWED_CLIENT_METADATA_KEYS
    } else {
        ALLOWED_CLIENT_METADATA_KEYS
    };
    let mut metadata = src_metadata.rebuild_whitelisted(cm_allowed);
    if prewarm {
        metadata.set("turn_id", "")?;
    }
    if let Some(raw_turn) = metadata.get_str("x-codex-turn-metadata") {
        match RawObject::parse(&raw_turn) {
            Ok(src_turn) => {
                let turn_allowed = if prewarm {
                    PREWARM_ALLOWED_TURN_METADATA_KEYS
                } else {
                    ALLOWED_TURN_METADATA_KEYS
                };
                let mut turn = RawObject::new();
                for &k in turn_allowed {
                    if prewarm && k == "turn_id" {
                        turn.set("turn_id", "")?;
                        continue;
                    }
                    if prewarm && k == "request_kind" {
                        turn.set("request_kind", "prewarm")?;
                        continue;
                    }
                    if let Some(v) = src_turn.get(k) {
                        turn.set_raw(k, v.to_owned());
                    }
                }
                metadata.set("x-codex-turn-metadata", &turn.to_json())?;
            }
            Err(error) if prewarm => {
                return Err(TransportError::Protocol(format!("turn-metadata 不是 object: {error}")));
            }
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
            "model": "gpt-5.5"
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
            "model": "gpt-5.5",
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
        // 对齐官方 0.178.0 `core/src/client.rs:1311-1313`：Responses Lite 恒强制 context="all_turns"
        assert_eq!(http["reasoning"]["context"], "all_turns", "Lite 请求必须强制 all_turns");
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
            assert_eq!(parsed["model"], "gpt-5.5", "{name} 其余字段不受影响");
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
            assert!(
                rendered.contains(r#"{"type":"message","role":"developer","content":[{"type":"input_text","text":"Respond in json format."}]}"#),
                "{name}: 注入的 JSON 提示必须保持 type->role->content 与 type->text 顺序: {rendered}"
            );
            let input = serde_json::from_str::<Value>(&rendered).unwrap()["input"].clone();
            assert_eq!(input.as_array().unwrap().len(), 2, "{name}");
            assert_eq!(input[0]["role"], "developer", "{name}");
            assert_eq!(input[0]["content"][0]["text"], JSON_HINT_TEXT, "{name}");
            assert_eq!(input[1]["content"], "classify this", "{name}: 原消息不动");
        }
        let has_word = with_format(json!([{"type": "message", "role": "user", "content": "return JSON please"}]));
        let input_text = |text: &str| RawObject::parse(text).unwrap().get("input").unwrap().get().to_owned();
        assert_eq!(input_text(&render_http_body(&has_word).unwrap()), input_text(&has_word), "已有 json 字样不补");
        let plain = scrambled_body(json!([{"type": "message", "role": "user", "content": "hi"}]));
        assert_eq!(input_text(&render_http_body(&plain).unwrap()), input_text(&plain), "非 JSON 模式不补");
        // 缺少 type 的简写消息会被补齐 "type": "message"
        let shorthand = scrambled_body(json!([{"role": "user", "content": "hi"}]));
        let shorthand_rendered: Value = serde_json::from_str(&render_http_body(&shorthand).unwrap()).unwrap();
        assert_eq!(shorthand_rendered["input"][0]["type"], "message");
        assert_eq!(shorthand_rendered["input"][0]["content"], "hi");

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
    fn legacy_top_level_max_output_tokens_truncation_and_instructions_are_stripped() {
        let raw = scrambled_body(json!([{"type": "message", "role": "user", "content": []}]))
            .replace(
                "\"stream\":true",
                "\"stream\":true,\"instructions\":\"legacy\",\"truncation\":\"auto\",\"max_output_tokens\":8,\"previous_response_id\":\"resp_old\"",
            );
        let body: Value = serde_json::from_str(&raw).unwrap();
        let ws_rendered = build_ws_request(&raw, &body, None, None, false, None).unwrap();
        let ws_parsed: Value = serde_json::from_str(&ws_rendered).unwrap();
        assert!(ws_parsed.get("max_output_tokens").is_none());
        assert!(ws_parsed.get("truncation").is_none());
        assert!(ws_parsed.get("instructions").is_none());

        let http_rendered = render_http_body(&raw).unwrap();
        let http_parsed: Value = serde_json::from_str(&http_rendered).unwrap();
        assert!(http_parsed.get("max_output_tokens").is_none());
        assert!(http_parsed.get("truncation").is_none());
        assert!(http_parsed.get("instructions").is_none());
        assert!(
            http_parsed.get("previous_response_id").is_none(),
            "HTTP 请求体严禁携带 previous_response_id"
        );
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
        assert_eq!(http["input"][1]["type"], "message", "简写消息补齐 type=message");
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
    fn lite_prewarm_sends_empty_input_and_formal_sends_full_input() {
        let raw = r#"{"model":"gpt-lite","input":[{"type":"additional_tools","role":"developer","tools":[]},{"type":"message","role":"developer","content":[{"type":"input_text","text":"base"}]},{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],"client_metadata":{}}"#;
        let body: Value = serde_json::from_str(raw).unwrap();
        let prewarm: Value = serde_json::from_str(&build_prewarm(raw, &body).unwrap()).unwrap();
        assert_eq!(
            prewarm["input"],
            json!([]),
            "官方 0.178.0 CLI/Desktop 实包证明 lite prewarm 的 input 恒为空数组 []"
        );
        assert_eq!(
            prewarm["client_metadata"]["ws_request_header_x_openai_internal_codex_responses_lite"],
            "true"
        );
        let formal: Value =
            serde_json::from_str(&build_ws_request(raw, &body, Some("w".to_owned()), None, true, None).unwrap()).unwrap();
        assert_eq!(formal["input"].as_array().unwrap().len(), 3);
        assert_eq!(formal["input"][0]["type"], "additional_tools");
        assert_eq!(formal["input"][1]["role"], "developer");
        assert_eq!(formal["input"][2]["role"], "user");

        // 只有 1 条 user 消息时，lite prewarm 同样保持空数组，正式轮保留完整 user 消息。
        let user_only = r#"{"model":"gpt-6.3-astra","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],"client_metadata":{}}"#;
        let user_body: Value = serde_json::from_str(user_only).unwrap();
        let pw_empty: Value = serde_json::from_str(&build_prewarm(user_only, &user_body).unwrap()).unwrap();
        assert_eq!(pw_empty["input"], json!([]));
        let fm_user: Value = serde_json::from_str(
            &build_ws_request(user_only, &user_body, Some("w".to_owned()), None, true, None).unwrap(),
        )
        .unwrap();
        assert_eq!(fm_user["input"].as_array().unwrap().len(), 1);
        assert_eq!(fm_user["input"][0]["role"], "user");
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
        // 重排顶层键顺序并按官方 0.178.0 `set_guardian_metadata` 注入 `guardian_credits_requested: "true"`。
        let mut expected = serde_json::from_str::<Value>(&raw).unwrap();
        expected["client_metadata"]["guardian_credits_requested"] = json!("true");
        assert_eq!(serde_json::from_str::<Value>(&rendered).unwrap(), expected);
    }

    #[test]
    fn unknown_client_keys_are_stripped_and_known_keys_follow_whitelist_order() {
        let raw = r#"{"instructions":"x","evil_unknown":123,"client_metadata":{"session_id":"s","x-codex-turn-state":"drop-ts","evil_cm":"drop"},"max_output_tokens":5,"previous_response_id":"resp_drop","model":"m","input":[]}"#;
        let rendered = render_http_body(raw).unwrap();
        assert_eq!(
            keys(&rendered),
            // 仅 0.178.0 HTTP 白名单顶层键按结构体声明顺序保留，已删除的 instructions/max_output_tokens/previous_response_id 及未知键一律剥离。
            vec!["model", "stream", "input", "client_metadata"]
        );
        let parsed: Value = serde_json::from_str(&rendered).unwrap();
        assert!(parsed.get("evil_unknown").is_none());
        assert!(parsed.get("instructions").is_none());
        assert!(parsed.get("max_output_tokens").is_none());
        assert!(parsed.get("previous_response_id").is_none());
        assert_eq!(
            parsed["client_metadata"],
            json!({"session_id": "s", "guardian_credits_requested": "true"})
        );
    }

    #[test]
    fn real_codex_http_body_is_unchanged_apart_from_metadata_order() {
        // 真 Codex 0.178.0 HTTP 体，顶层已是结构体顺序且 client_metadata 含 guardian_credits_requested
        //（client_metadata 内部键序按 HashMap 语义有意打乱，故校验顶层键序 + 语义等价）。
        let raw = r#"{"model":"gpt-6.2-sol","stream":true,"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}],"tool_choice":"auto","parallel_tool_calls":false,"reasoning":{"effort":"low","context":"all_turns"},"store":false,"include":["reasoning.encrypted_content"],"prompt_cache_key":"k","text":{"verbosity":"low"},"client_metadata":{"session_id":"1","guardian_credits_requested":"true"}}"#;
        let rendered = render_http_body(raw).unwrap();
        assert_eq!(keys(&rendered), keys(raw));
        assert_eq!(
            serde_json::from_str::<Value>(&rendered).unwrap(),
            serde_json::from_str::<Value>(raw).unwrap()
        );
    }

    #[test]
    fn single_user_item_is_never_swallowed_into_prewarm_or_empty_formal() {
        // 非 lite 模型只有 1 条 user 消息：prewarm 必须为空数组，正式轮保留完整 user 消息，绝不发 input: []。
        let raw = json!({
            "model": "gpt-5.5",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}],
            "client_metadata": {"x-codex-turn-metadata": TURN}
        })
        .to_string();
        let body: Value = serde_json::from_str(&raw).unwrap();
        let prewarm: Value = serde_json::from_str(&build_prewarm(&raw, &body).unwrap()).unwrap();
        assert_eq!(prewarm["input"], json!([]), "单条 user 消息不得放入 prewarm");
        let formal: Value =
            serde_json::from_str(&build_ws_request(&raw, &body, Some("w".to_owned()), None, true, None).unwrap())
                .unwrap();
        assert_eq!(formal["input"].as_array().unwrap().len(), 1);
        assert_eq!(formal["input"][0]["role"], "user");

        // 即使有多条消息，若首条是 user（非 developer/system），同样不得放入 prewarm。
        let multi_user = json!({
            "model": "gpt-5.5",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q1"}]},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "a1"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q2"}]}
            ],
            "client_metadata": {"x-codex-turn-metadata": TURN}
        })
        .to_string();
        let body2: Value = serde_json::from_str(&multi_user).unwrap();
        let prewarm2: Value = serde_json::from_str(&build_prewarm(&multi_user, &body2).unwrap()).unwrap();
        assert_eq!(prewarm2["input"], json!([]), "首条为 user 时不得放入 prewarm");
        let formal2: Value = serde_json::from_str(
            &build_ws_request(&multi_user, &body2, Some("w".to_owned()), None, true, None).unwrap(),
        )
        .unwrap();
        assert_eq!(formal2["input"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn lite_model_by_catalog_prewarms_empty_input_without_top_level_tools() {
        let raw = json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "sys"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ],
            "tools": [
                {"type": "function", "name": "read_file", "description": "read", "parameters": {"type": "object"}, "strict": false}
            ],
            "client_metadata": {"x-codex-turn-metadata": TURN}
        })
        .to_string();
        let body: Value = serde_json::from_str(&raw).unwrap();
        let prewarm: Value = serde_json::from_str(&build_prewarm(&raw, &body).unwrap()).unwrap();
        assert_eq!(
            prewarm["input"],
            json!([]),
            "lite prewarm 帧 input 必须为空数组 []"
        );
        assert!(
            prewarm.get("tools").is_none(),
            "lite prewarm 帧不得包含顶层 tools: {prewarm}"
        );
        assert_eq!(prewarm["generate"], false);
        assert_eq!(prewarm["parallel_tool_calls"], false);
        assert_eq!(prewarm["reasoning"]["context"], "all_turns");
        assert_eq!(
            prewarm["client_metadata"]["guardian_credits_requested"],
            "true"
        );
        let formal: Value =
            serde_json::from_str(&build_ws_request(&raw, &body, Some("w".to_owned()), None, true, None).unwrap())
                .unwrap();
        assert_eq!(
            formal["input"],
            json!([
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "sys"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}
            ])
        );
        assert_eq!(
            formal["client_metadata"]["guardian_credits_requested"],
            "true"
        );
    }

    #[test]
    fn json_hint_is_not_duplicated_in_prewarm_or_incremental_turns() {
        let raw = json!({
            "model": "gpt-5.5",
            "text": {"format": {"type": "json_object"}},
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "Return JSON."}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "classify"}]}
            ],
            "client_metadata": {"x-codex-turn-metadata": TURN}
        })
        .to_string();
        let body: Value = serde_json::from_str(&raw).unwrap();
        // prewarm 不注入 JSON 提示
        let prewarm: Value = serde_json::from_str(&build_prewarm(&raw, &body).unwrap()).unwrap();
        assert_eq!(prewarm["input"].as_array().unwrap().len(), 1);
        // after_prewarm 跳过 input[0] 后，完整逻辑历史已含 JSON，不得重复补提示
        let formal: Value =
            serde_json::from_str(&build_ws_request(&raw, &body, Some("w".to_owned()), None, true, None).unwrap())
                .unwrap();
        assert_eq!(formal["input"].as_array().unwrap().len(), 1);
        assert_eq!(formal["input"][0]["role"], "user");
        // 多轮增量帧不重复补提示
        let delta = vec![json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next"}]})];
        let inc: Value = serde_json::from_str(
            &build_ws_request(&raw, &body, Some("r1".to_owned()), Some(delta), false, None).unwrap(),
        )
        .unwrap();
        assert_eq!(inc["input"].as_array().unwrap().len(), 1);
        assert_eq!(inc["input"][0]["role"], "user");
    }

    #[test]
    fn stamp_ws_metadata_strips_client_turn_state_when_server_state_is_none() {
        let raw = json!({
            "model": "gpt-6.3-astra",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "client_metadata": {
                "x-codex-turn-metadata": TURN,
                "x-codex-turn-state": "stale-client-state"
            }
        })
        .to_string();
        let body: Value = serde_json::from_str(&raw).unwrap();
        let cleared: Value =
            serde_json::from_str(&build_ws_request(&raw, &body, None, None, false, None).unwrap()).unwrap();
        assert!(cleared["client_metadata"].get("x-codex-turn-state").is_none());
        let stamped: Value = serde_json::from_str(
            &build_ws_request(&raw, &body, None, None, false, Some("server-state-2")).unwrap(),
        )
        .unwrap();
        assert_eq!(stamped["client_metadata"]["x-codex-turn-state"], "server-state-2");
    }

    #[test]
    fn r5_p2_2_json_hint_preserves_leading_additional_tools_and_synthesizes_lite_metadata() {
        let uuid = "11111111-1111-4111-8111-111111111111";
        let turn = json!({
            "installation_id": uuid,
            "session_id": uuid,
            "thread_id": uuid,
            "turn_id": "22222222-2222-4222-8222-222222222222",
            "window_id": format!("{uuid}:0"),
            "request_kind": "turn",
            "analytics_enabled": false,
            "model": "gpt-6.3-astra"
        })
        .to_string();
        let raw = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "prompt_cache_key": uuid,
            "text": {"verbosity": "low", "format": {"type": "json_object"}},
            "input": [
                {
                    "type": "additional_tools",
                    "id": "at_11111111-1111-4111-8111-111111111111",
                    "role": "developer",
                    "tools": [{
                        "type": "namespace",
                        "name": "functions",
                        "description": "",
                        "tools": [{"type": "function", "name": "bash", "description": "run", "strict": false, "parameters": {"type": "object"}}]
                    }]
                },
                {
                    "type": "message",
                    "id": "msg_user_1",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "classify this item"}],
                    "internal_chat_message_metadata_passthrough": {
                        "turn_id": "22222222-2222-4222-8222-222222222222",
                        "create_time": 1797074044.125,
                        "content_item_kinds": ["user.text"],
                        "content_item_metadata": [{"provenance": {"type": "user"}}]
                    }
                }
            ],
            "client_metadata": {
                "x-codex-installation-id": uuid,
                "session_id": uuid,
                "thread_id": uuid,
                "x-codex-window-id": format!("{uuid}:0"),
                "guardian_credits_requested": "true",
                "x-codex-turn-metadata": turn
            }
        })
        .to_string();
        let body: Value = serde_json::from_str(&raw).unwrap();

        for (label, rendered) in [
            ("WS 正式帧", build_ws_request(&raw, &body, None, None, false, None).unwrap()),
            ("HTTP 请求体", render_http_body(&raw).unwrap()),
        ] {
            assert!(
                crate::translator::validate_outbound_frame(&rendered, false, true, false).is_ok(),
                "{label} 必须通过 outbound schema guard: {rendered}"
            );
            let parsed: Value = serde_json::from_str(&rendered).unwrap();
            let inp = parsed["input"].as_array().unwrap();
            assert_eq!(inp.len(), 3, "{label}");
            assert_eq!(inp[0]["type"], "additional_tools", "{label}: input[0] 必须保持 additional_tools");
            assert_eq!(inp[1]["type"], "message", "{label}");
            assert_eq!(inp[1]["role"], "developer", "{label}");
            assert_eq!(inp[1]["content"][0]["text"], JSON_HINT_TEXT, "{label}");
            assert!(
                inp[1]["id"].as_str().is_some_and(|s| s.starts_with("msg_")),
                "{label}: Lite JSON hint 必须带确定性 msg_<uuid>"
            );
            assert_eq!(
                inp[1]["internal_chat_message_metadata_passthrough"]["create_time"],
                json!(1797074044.125),
                "{label}: create_time 必须与会话已有条目一致"
            );
            assert_eq!(
                inp[1]["internal_chat_message_metadata_passthrough"]["content_item_kinds"],
                json!(["model.base_instructions"]),
                "{label}"
            );
            assert_eq!(inp[2]["role"], "user", "{label}");

            // 验证注入消息的原始键序符合 0.177.3（type -> id -> role -> content -> passthrough）
            let root_raw = RawObject::parse(&rendered).unwrap();
            let raw_items = raw_array(root_raw.get("input").unwrap()).unwrap();
            assert_eq!(
                keys(raw_items[1].get()),
                vec!["type", "id", "role", "content", "internal_chat_message_metadata_passthrough"],
                "{label}: Lite JSON hint 键序必须严格保序"
            );
        }
    }

    #[test]
    fn http_body_strips_ws_only_client_metadata_and_refresh_updates_prewarm_start_ms() {
        let raw = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "input": [],
            "client_metadata": {
                "x-codex-installation-id": "574490c0-4bd8-47c7-a690-d8b4d7a3df44",
                "session_id": "01a280a8-cdc9-7733-b523-a5d1fdd99b6e",
                "thread_id": "01a280a8-cdc9-7733-b523-a5d1fdd99b6e",
                "x-codex-window-id": "01a280a8-cdc9-7733-b523-a5d1fdd99b6e:0",
                "guardian_credits_requested": "true",
                "ws_request_header_x_openai_internal_codex_responses_lite": "true",
                "x-codex-ws-stream-request-start-ms": "1000"
            },
            "access_programs": {"cyber": "standard"}
        })
        .to_string();

        // HTTP 模式必须严格按 HTTP_ALLOWED_CLIENT_METADATA_KEYS 剔除 WS 专属键
        let http_rendered = render_http_body(&raw).unwrap();
        let http_val: Value = serde_json::from_str(&http_rendered).unwrap();
        let http_cm = http_val["client_metadata"].as_object().unwrap();
        assert!(
            !http_cm.contains_key("ws_request_header_x_openai_internal_codex_responses_lite"),
            "HTTP body 不得泄漏 ws_request_header_*: {http_rendered}"
        );
        assert!(
            !http_cm.contains_key("x-codex-ws-stream-request-start-ms"),
            "HTTP body 不得泄漏 x-codex-ws-stream-request-start-ms: {http_rendered}"
        );
        assert_eq!(http_val["access_programs"], json!({"cyber": "standard"}));

        // WS 预热帧刷新时间戳必须严格更新到当前时刻
        let refreshed = refresh_ws_stream_start_ms(&raw).unwrap();
        let refreshed_val: Value = serde_json::from_str(&refreshed).unwrap();
        let updated_ms: u128 = refreshed_val["client_metadata"]["x-codex-ws-stream-request-start-ms"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(updated_ms > 1_700_000_000_000, "时间戳应刷新为当前 Unix 毫秒: {updated_ms}");
    }

    #[test]
    fn round5_http_lite_json_hint_preserves_lite_format_and_prewarm_strips_parent_response_id() {
        // 1) Unknown model with is_lite_hint=true (e.g. HTTP header) or ws_request_header_lite in cm
        //    must still emit a Lite JSON hint (msg_<uuid> + passthrough) after ws_request_header_* is stripped.
        let raw_http = json!({
            "model": "gpt-99-unknown",
            "stream": true,
            "store": false,
            "prompt_cache_key": "019a0000-0000-7000-8000-000000009201",
            "text": {"format": {"type": "json_object"}},
            "input": [{
                "type": "message",
                "id": "msg_existing",
                "role": "user",
                "content": [{"type": "input_text", "text": "reply nicely"}],
                "internal_chat_message_metadata_passthrough": {"create_time": 1797074044.5}
            }],
            "client_metadata": {
                "x-codex-installation-id": "574490c0-4bd8-47c7-a690-d8b4d7a3df44",
                "session_id": "019a0000-0000-7000-8000-000000009201",
                "thread_id": "019a0000-0000-7000-8000-000000009201",
                "x-codex-window-id": "019a0000-0000-7000-8000-000000009201:0",
                "ws_request_header_x_openai_internal_codex_responses_lite": "true"
            }
        })
        .to_string();
        let rendered_http = render_http_body_with_guardian(&raw_http, false, false).unwrap();
        let parsed_http: Value = serde_json::from_str(&rendered_http).unwrap();
        assert!(parsed_http["client_metadata"]
            .get("ws_request_header_x_openai_internal_codex_responses_lite")
            .is_none());
        let hint = &parsed_http["input"][0];
        assert_eq!(hint["role"], "developer");
        assert!(
            hint["id"].as_str().is_some_and(|s| s.starts_with("msg_")),
            "HTTP Lite 未知模型 JSON hint 必须带 msg_<uuid>: {hint}"
        );
        assert!(
            hint.get("internal_chat_message_metadata_passthrough").is_some(),
            "HTTP Lite 未知模型 JSON hint 必须带 passthrough: {hint}"
        );

        // 2) Prewarm must strip parent_response_id (matching official guardian_review.rs:1336-1340).
        let raw_guardian = json!({
            "model": "gpt-6.3-astra",
            "stream": true,
            "store": false,
            "prompt_cache_key": "guardian:019a0000-0000-7000-8000-000000009202",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "review"}]}],
            "client_metadata": {
                "x-codex-installation-id": "574490c0-4bd8-47c7-a690-d8b4d7a3df44",
                "session_id": "019a0000-0000-7000-8000-000000009202",
                "thread_id": "019a0000-0000-7000-8000-000000009202",
                "x-codex-window-id": "019a0000-0000-7000-8000-000000009202:0",
                "parent_response_id": "resp_parent_999"
            }
        });
        let prewarm = build_prewarm_with_guardian(&raw_guardian.to_string(), &raw_guardian, true, true).unwrap();
        let prewarm_val: Value = serde_json::from_str(&prewarm).unwrap();
        assert!(
            prewarm_val["client_metadata"].get("parent_response_id").is_none(),
            "prewarm 不得携带 parent_response_id: {prewarm}"
        );
        assert!(
            prewarm_val["client_metadata"].get("guardian_credits_requested").is_none(),
            "Guardian prewarm 不得携带 guardian_credits_requested"
        );
    }
}
