//! KiroProvider::chat 的上游发包 + eventstream→Anthropic SSE 桥接。
//!
//! 真实金标准(test-cred-free.json 实测 generateAssistantResponse 200):
//! 响应 `application/vnd.amazon.eventstream`,frame 序列:
//! - `assistantResponseEvent` `{"content":"...","modelId":"..."}` — 文本(可多帧增量)
//! - `reasoningContentEvent` — Opus 原生 thinking 独立通道。payload 是 Smithy
//!   `ReasoningContent` **union**:常见一支 `{"text":..,"signature":..}`,另一支带
//!   `redactedContent`(安全遮蔽的加密推理;拆包 1.0.369 客户端确实从响应读
//!   `reasoningRedactedContent`)。**我方目前只实现前一支下行**,后一支仅抓样存证
//!   (见 [`crate::redacted_probe`]),其 signature 被显式丢弃以免污染归属。
//! - `tokenUsageEvent` `{"uncachedInputTokens":..,"cacheReadInputTokens":..,..}` — 精确计量
//! - `contextUsageEvent` `{"contextUsagePercentage":..}` — 上下文占比(tokenUsage 缺席时回退)
//! - `meteringEvent` `{"unit":"credit","usage":..}` — credit 计费(v53 已不用于缓存反推)
//!
//! 计费:帧循环只把计量帧记进 [`crate::billing::UsageSignals`],收尾一次调用
//! [`crate::billing::finalize`] 得出上报拆分(口径见该模块);output 逐帧累加(thinking+正文)。
//! thinking 签名透传见
//! [`crate::signature`],inline `<thinking>` 解析见 [`crate::inline_thinking`]。

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use futures::StreamExt;
use gw_core::account::Account;
use gw_core::error::{UpstreamError, UpstreamErrorKind};
use gw_core::provider::{ChatRequest, ChatStream, SseEvent, StreamItem};
use serde_json::json;

use crate::billing::{BillingCtx, CachePolicy, UsageSignals};
use crate::cache_sim::SimResult;
use crate::converter;
use crate::error_map::classify_chat_error;
use crate::kiro_types::request::KiroRequest;

/// 出站体积护栏:序列化体积超 `max_body_bytes` 时,从 history 剔最老媒体瘦身后重序列化;
/// 仍超限或无媒体可剔则 `Err(BadRequest)`(不发上游、不惩罚账号)。返回最终请求体字符串。
///
/// 🔵 对齐 kiro.rs v63 `enforce_upstream_body_limit`。无 headroom:caio 序列化的 body 即
/// 最终出站字节(profileArn 已在序列化前注入,发包路径只加 header 不改 body)。
#[cfg(test)]
fn enforce_body_limit(
    kiro_req: &mut KiroRequest,
    body: String,
    max_body_bytes: usize,
) -> Result<String, UpstreamError> {
    enforce_body_limit_with(kiro_req, body, max_body_bytes, |r| {
        serialize_for_wire_profile(
            r,
            false,
            false,
            crate::responses::ResponseBodyProfile::default(),
        )
    })
}

/// [`enforce_body_limit`] 的通用版:瘦身后用 `serialize` 重新序列化(两种协议各自的请求体)。
/// 瘦身动的是 `conversation_state.history`,两种协议的请求体都从它生成,所以剔除逻辑共用。
fn enforce_body_limit_with(
    kiro_req: &mut KiroRequest,
    body: String,
    max_body_bytes: usize,
    serialize: impl Fn(&KiroRequest) -> Result<String, serde_json::Error>,
) -> Result<String, UpstreamError> {
    if body.len() <= max_body_bytes {
        return Ok(body);
    }
    let need = body.len() - max_body_bytes;
    let shed = converter::shed_history_media(&mut kiro_req.conversation_state.history, need);
    if shed.dropped_documents + shed.dropped_images == 0 {
        // 没有可剔的历史媒体(超大的是文本/工具/当前消息),无法自动修复
        // 文案由我方生成、只含字节数,对外可见(客户据此自己减附件)。
        return Err(UpstreamError::bad_request_visible(format!(
            "请求体 {} 字节超出体积上限 {} 字节,且无历史媒体可剔除以瘦身;请减少附件或对话历史",
            body.len(),
            max_body_bytes
        )));
    }
    let reshrunk = serialize(kiro_req).map_err(|e| {
        UpstreamError::new(
            UpstreamErrorKind::Other,
            format!("体积护栏重序列化失败: {e}"),
        )
    })?;
    if reshrunk.len() > max_body_bytes {
        return Err(UpstreamError::bad_request_visible(format!(
            "请求体剔除历史媒体后仍 {} 字节,超出体积上限 {} 字节;请减少当前消息附件",
            reshrunk.len(),
            max_body_bytes
        )));
    }
    Ok(reshrunk)
}

#[cfg(test)]
fn serialize_for_wire_profile(
    kiro_req: &KiroRequest,
    responses: bool,
    modern_generate: bool,
    profile: crate::responses::ResponseBodyProfile,
) -> Result<String, serde_json::Error> {
    serialize_for_wire_profile_and_origin(
        kiro_req,
        responses,
        modern_generate,
        profile,
        crate::responses::IDE_ORIGIN,
    )
}

fn serialize_for_wire_profile_and_origin(
    kiro_req: &KiroRequest,
    responses: bool,
    modern_generate: bool,
    profile: crate::responses::ResponseBodyProfile,
    origin: &'static str,
) -> Result<String, serde_json::Error> {
    if responses {
        crate::responses::request_body_with_profile_and_origin(kiro_req, profile, origin)
    } else if modern_generate {
        if profile.session_title && !profile.default_v2_mode && profile.is_cli39 {
            crate::generate_body::request_body_cli39(kiro_req, true)
        } else {
            crate::generate_body::request_body(kiro_req)
        }
    } else {
        serde_json::to_string(kiro_req)
    }
}

fn convert_wire(responses: bool, modern_generate: bool) -> converter::ConvertWire {
    if responses {
        converter::ConvertWire::Responses
    } else if modern_generate {
        converter::ConvertWire::KiroRuntime
    } else {
        converter::ConvertWire::Kiro
    }
}

/// 渲染"发往 Kiro 前"的完整请求体 JSON,仅用于请求日志(调试)展示。
///
/// 纯函数:复刻 [`chat_stream`] 的转换 + thinking 覆写 + profileArn 注入,但**不跑 cache_sim、
/// 不做体积护栏、不发送上游**——无副作用,可在落库的 detach 异步任务里安全调用,绝不碰热路径。
/// 任何阶段失败都返回带说明的占位串(绝不 panic、不阻断日志落库)。
pub(crate) fn render_kiro_payload(
    req: &ChatRequest,
    account: &Account,
    feature_service: &crate::feature_config::FeatureConfigService,
    catalog_service: &crate::model_catalog::ModelCatalogService,
) -> String {
    let mut messages_req: crate::anthropic_types::MessagesRequest =
        match serde_json::from_value(req.body.clone()) {
            Ok(m) => m,
            Err(e) => return format!("<解析 Anthropic 请求体失败: {e}>"),
        };
    let client_explicit_reasoning =
        crate::catalog_reasoning::client_explicit_reasoning(&messages_req);
    crate::thinking_policy::override_thinking_from_model_name(&mut messages_req);
    // 上游 conversationId 按**账号**加盐:换号必须换 ID,否则同一个 conversationId
    // 会横跨一串 AWS 账号(号 ~50min 就死,而客户端会话跑几小时)——那是账号池最强的
    // 特征之一。调度亲和键不受影响(它走 scope="" 的口径)。
    // 盐必须与**真正发出去**的那次一致(见 `chat_stream`),否则落库的 payload 里的
    // conversationId 与上游实际收到的不是同一个,排查时对不上。machineId 用同一个
    // 按账号的派生口径(`generate_from_account`,与 provider 的 machine_identity 同源)。
    let scope = account_scope(
        &account.account_id,
        &crate::machine_id::generate_from_account(account),
        &req.body,
        &req.end_user,
    );
    let classification = crate::protocol::classify_request(&messages_req);
    let adapter =
        match crate::client_adapter::AdapterContext::for_account(account, &req.body, &messages_req)
        {
            Ok(adapter) => adapter.read_only(),
            Err(error) => return format!("<{error}>"),
        };
    let session_key = converter::affinity_key_from_body(&req.body).unwrap_or_default();
    let feature = feature_service.cached(account);
    let auto_responses = crate::protocol::uses_responses_readonly(
        account,
        &session_key,
        classification.call_path,
        &feature,
    );
    let region = if crate::machine_id::is_api_key_credential(account) {
        crate::cli_api_key::region::runtime_region(account)
    } else {
        crate::feature_config::account_region(account)
    };
    let endpoint = crate::endpoint::resolve_with_protocol(
        account,
        &region,
        crate::headers::env_base_override(),
        crate::converter::q_endpoint_enabled(),
        auto_responses,
    );
    let responses = endpoint.wire == crate::endpoint::Wire::Responses;
    let modern = matches!(
        endpoint.wire,
        crate::endpoint::Wire::KiroRuntime | crate::endpoint::Wire::Responses
    );
    if adapter.profile.is_some() && !modern {
        return format!(
            "<Kiro 客户端适配模式 {} 不支持老端点 {:?}，请将账号 endpoint 切到 auto/generate/responses 或改回 legacy>",
            crate::client_adapter::KiroSystemMode::for_account(account).as_str(),
            endpoint.wire
        );
    }
    let catalog = if modern {
        catalog_service.cached(account)
    } else {
        None
    };
    let catalog_model =
        crate::model_catalog::model_for_request(catalog.as_ref(), &messages_req.model);
    let conversion = match converter::convert_request_for_upstream_adapted(
        &messages_req,
        &scope,
        convert_wire(
            responses,
            endpoint.wire == crate::endpoint::Wire::KiroRuntime,
        ),
        catalog_model.map(|model| model.model_id.as_str()),
        gw_core::clients::ClientSystemPolicy::for_account(&account),
        adapter.profile.as_ref().map(|_| &adapter),
    ) {
        Ok(c) => c,
        Err(e) => return format!("<转换失败: {e}>"),
    };
    // legacy 线缆形态:思考强度走旧文本标签(结构化字段不发;例外 5.5 系按模型表照发结构化字段),
    // body 顶层 agentMode 省略(0.12.155 时代没有该字段)。见 wire_profile。
    // Generate/Responses 都不受历史 legacy 总开关影响。
    let legacy = crate::wire_profile::legacy_wire()
        && matches!(
            endpoint.wire,
            crate::endpoint::Wire::Rest | crate::endpoint::Wire::AwsJson10
        );
    let subagent = is_subagent_request_for(&conversion.conversation_state, classification);
    let mut kiro_req = KiroRequest {
        conversation_state: conversion.conversation_state,
        profile_arn: (!crate::machine_id::is_api_key_credential(account))
            .then(|| crate::headers::resolve_profile_arn(account))
            .flatten(),
        additional_model_request_fields: if crate::machine_id::is_api_key_credential(account) {
            None
        } else {
            crate::catalog_reasoning::wire_additional_model_request_fields(
                &messages_req,
                legacy,
                catalog_model,
                client_explicit_reasoning,
            )
        },
        agent_mode: request_agent_mode_for_account(
            account,
            legacy,
            adapter.profile.is_some(),
            classification,
            subagent,
        ),
        system_prompt: None,
    };
    crate::system_injection::apply(
        &mut kiro_req,
        adapter.profile.is_none()
            && feature.system_field_injection()
            && matches!(
                endpoint.wire,
                crate::endpoint::Wire::KiroRuntime | crate::endpoint::Wire::Responses
            ),
    );
    if responses {
        if adapter.profile.is_none() {
            // legacy 日志的续接 ID 只示意随机形状；新档案保留按文本用户轮次派生的值。
            crate::responses::fresh_continuation_id(&mut kiro_req);
        }
        return crate::responses::request_body_with_profile_and_origin(
            &kiro_req,
            crate::responses::ResponseBodyProfile {
                default_v2_mode: !crate::client_adapter::KiroSystemMode::for_account(account).is_cli_api_key()
                && (adapter.profile.is_some() || feature.default_v2_mode()),
                session_title: classification.session_title,
                is_cli39: crate::machine_id::is_api_key_credential(account),
            },
            crate::client_adapter::KiroSystemMode::for_account(account).origin(),
        )
        .and_then(|b| serde_json::from_str::<serde_json::Value>(&b))
        .and_then(|v| serde_json::to_string_pretty(&v))
        .unwrap_or_else(|e| format!("<序列化失败: {e}>"));
    }
    if endpoint.wire == crate::endpoint::Wire::KiroRuntime {
        return crate::generate_body::request_body(&kiro_req)
            .and_then(|body| serde_json::from_str::<serde_json::Value>(&body))
            .and_then(|value| serde_json::to_string_pretty(&value))
            .unwrap_or_else(|e| format!("<序列化失败: {e}>"));
    }
    serde_json::to_string_pretty(&kiro_req).unwrap_or_else(|e| format!("<序列化失败: {e}>"))
}

/// 发起一次 generateAssistantResponse,返回 Anthropic SSE 事件流。
///
/// - `client`:worker 的 egress client(固定出口 IP)。
/// - `machine_id`:本账号设备指纹(由 KiroProvider::machine_identity 派生)。
/// 账号作用域盐。**空串在 `convert_request` 里的语义是「不加盐」,所以绝不能把一个
/// 可能为空的值直接传进去。**
///
/// `account_id` 是 accounts 表的主键,正常不该为空;但 SQLite 允许空串主键,而遗留/
/// 导入异常/数据损坏的号真有可能带着 `account_id=""` 进来。那时两个后果都是静默的:
/// 消息路径退回无盐 ID,而 **metadata 路径会把客户端的 session UUID 原文发给上游** ——
/// 恰好是这次改动要消除的那条最强关联特征,却没有任何日志或报错暴露它。
///
/// 所以这里退回 `machine_id`:它同样是**按账号**的(显式配置或按凭据派生),且保证非空。
/// 换号一样换盐,伪装不破;同时吵一声,让这个本不该存在的号被发现。
pub(crate) fn is_subagent_request(
    state: &crate::kiro_types::conversation::ConversationState,
) -> bool {
    state
        .root_conversation_id
        .as_deref()
        .is_some_and(|root| root != state.conversation_id)
}

/// 排除标题与分类器等辅助线程，仅真正的子代理才返回 true。
pub(crate) fn is_subagent_request_for(
    state: &crate::kiro_types::conversation::ConversationState,
    classification: crate::protocol::CallClassification,
) -> bool {
    !classification.session_title
        && classification.call_path == crate::endpoint::CallPath::Main
        && is_subagent_request(state)
}

#[cfg(test)]
pub(crate) fn request_agent_mode(legacy: bool, adapted: bool, subagent: bool) -> Option<String> {
    request_agent_mode_for(
        legacy,
        adapted,
        crate::protocol::CallClassification {
            call_path: crate::endpoint::CallPath::Main,
            session_title: false,
        },
        subagent,
    )
}

fn request_agent_mode_for_account(
    account: &Account,
    legacy: bool,
    adapted: bool,
    classification: crate::protocol::CallClassification,
    subagent: bool,
) -> Option<String> {
    let mode = request_agent_mode_for(legacy, adapted, classification, subagent);
    if crate::machine_id::is_api_key_credential(account) && !classification.session_title {
        Some(crate::kiro_types::request::DEFAULT_AGENT_MODE.into())
    } else {
        mode
    }
}

pub(crate) fn request_agent_mode_for(
    legacy: bool,
    adapted: bool,
    classification: crate::protocol::CallClassification,
    subagent: bool,
) -> Option<String> {
    if legacy {
        None
    } else if !adapted {
        Some(crate::kiro_types::request::DEFAULT_AGENT_MODE.into())
    } else if classification.session_title {
        Some(crate::kiro_types::request::SESSION_TITLE_AGENT_MODE.into())
    } else if classification.call_path == crate::endpoint::CallPath::Auxiliary {
        Some(crate::kiro_types::request::DEFAULT_V2_AGENT_MODE.into())
    } else if subagent {
        Some(crate::kiro_types::request::SUB_AGENT_AGENT_MODE.into())
    } else {
        Some(crate::kiro_types::request::DEFAULT_V2_AGENT_MODE.into())
    }
}

/// 上游 conversationId 的盐:账号(空主键时退回 machineId)。
///
/// **无会话号**(走内容指纹 v2,见 `converter::session::derive_conversation_id_from_messages`)
/// 且带终端用户的请求再并入终端用户(12-18)。v2 指纹只看 system 前缀 + 首条有效 user,
/// 不同终端用户开场相同就会在同一个号上拿到同一个 conversationId;而按它分键的进程级表
/// —— 已加载工具回放 `client_adapter::loaded_cache`、session_context 模型历史 ——
/// 会把 A 会话的思考与加载记录回放进 B 的请求。并入终端用户后跨用户必然分开;同一终端用户
/// 同开场的多会话仍共用(已知代价)。有会话号(Claude Code)或无终端用户(直连)时盐与以前相同。
/// 发包(`chat_stream`)与请求日志副本(`render_kiro_payload`)必须走这同一个函数。
fn account_scope(
    account_id: &str,
    machine_id: &str,
    body: &serde_json::Value,
    end_user: &str,
) -> String {
    let base = if !account_id.is_empty() {
        account_id.to_string()
    } else {
        tracing::warn!(
            "kiro 账号的 account_id 为空(数据异常),conversationId 的账号盐退回 machineId。\
             请检查该号的入库来源 —— 空主键的号不该存在"
        );
        machine_id.to_string()
    };
    let end_user = end_user.trim();
    if end_user.is_empty() || converter::session_id_from_body(body).is_some() {
        return base;
    }
    format!("{base}\u{1f}eu:{end_user}")
}

/// 历史里是否带了客户端回传的思考(`reasoningContent`)。
///
/// 上游回 `THINKING_SIGNATURE_INVALID` 时,只有历史里确实带了思考,才能把错误归给
/// 「客户端回传的签名无效」;没带思考却报这个码属于异常,走普通错误分类。
fn history_has_reasoning(req: &KiroRequest, responses: bool) -> bool {
    req.conversation_state.history.iter().any(|msg| match msg {
        crate::kiro_types::conversation::Message::Assistant(a) => {
            match &a.assistant_response_message.reasoning_content {
                // 新协议会丢掉空文本/空签名/空密文的思考(见 responses::reasoning_item),
                // 口径必须与实际发出去的报文一致,否则没发思考也会被当成伪造签名。
                Some(r) if responses => crate::responses::replays_reasoning(r),
                Some(_) => true,
                None => false,
            }
        }
        _ => false,
    })
}

/// 上游验签失败 → 伪造/篡改签名错误(不换号、不惩罚账号、会话拦截)。
///
/// 2026-12-06 前是「剥掉全历史思考静默重试一次」(对齐官方客户端 Z4)。用户改定:假签名直接
/// 报错并拦截会话 —— 静默重试让探测者拿真签名配改过的思考反复试,重试后又被分类器拒答,
/// 拒答记在号上。代价:同一会话在 opus-5.5 / sonnet-5.5 间切换(签名信封相同、本地分不出)
/// 若被上游判无效,也会报错;用户接受。
///
/// 只在「400 + 错误体含 THINKING_SIGNATURE_INVALID(大小写不敏感,新协议是小写 code)+ 历史里
/// 确实带了思考」时返回错误;否则 `None`,交给普通错误分类。
fn signature_rejection(
    status: u16,
    body_text: &str,
    history_has_reasoning: bool,
) -> Option<UpstreamError> {
    if status != 400
        || !history_has_reasoning
        || !body_text
            .to_ascii_uppercase()
            .contains("THINKING_SIGNATURE_INVALID")
    {
        return None;
    }
    let shown: String = body_text.chars().take(300).collect();
    Some(UpstreamError::new(
        UpstreamErrorKind::SignatureInvalid,
        format!("上游验签失败(THINKING_SIGNATURE_INVALID) status={status} body={shown}"),
    ))
}

/// Estimate input tokens for a server-tool continuation.
fn continuation_input_tokens(request: &KiroRequest, modern: bool) -> SimResult {
    let fingerprints = if modern {
        crate::request_fingerprint::fingerprints_from_request(request)
    } else {
        crate::cache_sim::fingerprints_from_state(&request.conversation_state)
    };
    let total_tokens: u64 = fingerprints.iter().map(|part| u64::from(part.tokens)).sum();
    SimResult {
        cache_read_tokens: 0,
        total_tokens: total_tokens.min(u64::from(u32::MAX)) as u32,
    }
}

pub(crate) async fn chat_stream(
    client: reqwest::Client,
    account: Arc<Account>,
    machine_id: String,
    mut req: ChatRequest,
    cache_policy: CachePolicy,
    max_body_bytes: usize,
    feature_service: Arc<crate::feature_config::FeatureConfigService>,
    catalog_service: Arc<crate::model_catalog::ModelCatalogService>,
    session_id: String,
) -> Result<ChatStream, UpstreamError> {
    // 1. 解析 Anthropic body → 强类型 MessagesRequest
    let mut messages_req: crate::anthropic_types::MessagesRequest =
        serde_json::from_value(req.body.clone())
            // serde 报的是 **Anthropic 请求体自身**的字段路径,不涉上游身份 → 对外可见。
            .map_err(|e| {
                UpstreamError::bad_request_visible(format!("Anthropic 请求体解析失败: {e}"))
            })?;

    crate::cli_api_key::validate_config(&account).map_err(UpstreamError::bad_request_visible)?;

    // 1.5 块2a:按模型名覆写 thinking 配置(Opus 全系默认开 adaptive 保智力;
    // 非 Opus -thinking 后缀 enabled;结构化输出与 thinking 互斥)。🔵 kiro.rs 稳定经验。
    let client_explicit_reasoning =
        crate::catalog_reasoning::client_explicit_reasoning(&messages_req);
    crate::thinking_policy::override_thinking_from_model_name(&mut messages_req);

    // auto/generate/responses 先按需取同一份 feature 快照，再同时决定协议、UA 和 metadata。
    let classification = crate::protocol::classify_request(&messages_req);
    let adapter = crate::client_adapter::AdapterContext::for_account(&account, &req.body, &messages_req)
        .map_err(|error| {
            tracing::warn!(account = %account.account_id, client = crate::client_adapter::recognize_client(&messages_req).as_str(), error = %error, "Kiro 客户端白名单拒绝");
            UpstreamError::bad_request_visible(error)
        })?;
    let session_key = if session_id.is_empty() {
        converter::affinity_key_from_body(&req.body).unwrap_or_default()
    } else {
        session_id
    };
    let control_started = tokio::time::Instant::now();
    let is_cli39 = crate::machine_id::is_api_key_credential(&account);
    let region = if is_cli39 {
        // 数据面**不等发现**:显式区域优先,否则立即 us-east-1(实抓 7/7 推理都在这里)。
        // 区域发现与 InvokeMCP tools/list 都在后台跑,失败只记诊断,绝不把号标坏。
        let region = crate::cli_api_key::region::runtime_region(&account);
        crate::cli_api_key::region::spawn_discovery(&client, &account);
        crate::cli_api_key::control::spawn_invoke_mcp_tools_list(&client, &account, &region);
        region
    } else {
        crate::feature_config::account_region(&account)
    };
    let feature = if crate::endpoint::feature_endpoint(&account).is_some() {
        feature_service.resolve(&account, client.clone()).await
    } else {
        crate::feature_config::FeatureConfig::default()
    };
    let auto_responses =
        crate::protocol::uses_responses(&account, &session_key, classification.call_path, &feature);
    let endpoint = crate::endpoint::resolve_with_protocol(
        &account,
        &region,
        crate::headers::env_base_override(),
        crate::converter::q_endpoint_enabled(),
        auto_responses,
    );
    let responses = endpoint.wire == crate::endpoint::Wire::Responses;
    let modern = matches!(
        endpoint.wire,
        crate::endpoint::Wire::KiroRuntime | crate::endpoint::Wire::Responses
    );
    if adapter.profile.is_some() && !modern {
        return Err(UpstreamError::bad_request_visible(format!(
            "Kiro 客户端适配模式 {} 不支持老端点 {:?}，请将账号 endpoint 切到 auto/generate/responses 或改回 legacy",
            crate::client_adapter::KiroSystemMode::for_account(&account).as_str(),
            endpoint.wire
        )));
    }
    // 目录预算:CLI39 用**独立**的 5 秒(发现与 InvokeMCP 已移到后台,不再吃掉控制面预算);
    // 非 ksk_ 保持「与 feature 共享 5 秒」的既有口径,首请求时序不变。
    let remaining = if is_cli39 {
        std::time::Duration::from_secs(5)
    } else {
        std::time::Duration::from_secs(5).saturating_sub(control_started.elapsed())
    };
    let catalog = if modern {
        catalog_service
            .resolve(&account, client.clone(), feature.clone(), remaining)
            .await
    } else {
        None
    };
    let catalog_model =
        crate::model_catalog::model_for_request(catalog.as_ref(), &messages_req.model);

    // 2. converter:Anthropic → Kiro ConversationState
    let conversion = converter::convert_request_for_upstream_adapted(
        &messages_req,
        &account_scope(&account.account_id, &machine_id, &req.body, &req.end_user),
        convert_wire(
            responses,
            endpoint.wire == crate::endpoint::Wire::KiroRuntime,
        ),
        catalog_model.map(|model| model.model_id.as_str()),
        gw_core::clients::ClientSystemPolicy::for_account(&account),
        adapter.profile.as_ref().map(|_| &adapter),
    )
    .map_err(|e| {
        // UnsupportedModel / EmptyMessages 都是请求本身问题 → BadRequest(不换号)。
        // 文案只有「模型不支持: <客户请求的模型名>」/「消息列表为空」→ 对外可见。
        UpstreamError::bad_request_visible(format!("转换失败: {e}"))
    })?;
    tracing::debug!(
        client = conversion.client.as_str(),
        origin = conversion.origin.as_str(),
        "客户端识别"
    );
    // 工具防御性修复字段表(随流式状态机走到收尾解包双编码参数)。在 conversation_state
    // 被移入 KiroRequest 前先取出。
    let tool_repair_fields = conversion.tool_repair_fields;
    let tool_name_map = conversion.tool_name_map;
    let tool_restorer = conversion.tool_restorer;

    // 3. 组装顶层 KiroRequest(注入 profileArn:显式值 > 按 idp 固定兜底,对齐 static_flow)
    let profile_arn = if crate::machine_id::is_api_key_credential(&account) {
        None
    } else {
        crate::headers::resolve_profile_arn(&account)
    };
    // 思考强度走 1.0.212 的结构化字段(旧的正文文本标签见 converter::history 的开关)。
    // legacy 线缆形态:结构化字段与 body 顶层 agentMode 都不发(见 wire_profile);
    // 例外:模型表 structured_effort_only 的模型(opus-5.5 / sonnet-5.5)照发 additionalModelRequestFields。
    // 1.6.42 的 KiroRuntime/Responses 都不受历史 legacy 总开关影响。
    let legacy = crate::wire_profile::legacy_wire()
        && matches!(
            endpoint.wire,
            crate::endpoint::Wire::Rest | crate::endpoint::Wire::AwsJson10
        );
    let amrf = if crate::machine_id::is_api_key_credential(&account) {
        None
    } else {
        crate::catalog_reasoning::wire_additional_model_request_fields(
            &messages_req,
            legacy,
            catalog_model,
            client_explicit_reasoning,
        )
    };
    if let Some(v) = &amrf {
        tracing::debug!(model = %messages_req.model, fields = %v, "additionalModelRequestFields");
    }
    let subagent = is_subagent_request_for(&conversion.conversation_state, classification);
    let mut kiro_req = KiroRequest {
        conversation_state: conversion.conversation_state,
        profile_arn: profile_arn.clone(),
        additional_model_request_fields: amrf,
        agent_mode: request_agent_mode_for_account(
            &account,
            legacy,
            adapter.profile.is_some(),
            classification,
            subagent,
        ),
        system_prompt: None,
    };
    let modern_generate = endpoint.wire == crate::endpoint::Wire::KiroRuntime;
    crate::system_injection::apply(
        &mut kiro_req,
        adapter.profile.is_none()
            && feature.system_field_injection()
            && (modern_generate || responses),
    );
    if responses && adapter.profile.is_none() {
        // legacy 每个请求随机一个新 ID；新档案的文本轮次 ID 已在 converter 中派生。
        crate::responses::fresh_continuation_id(&mut kiro_req);
    }
    let response_profile = crate::responses::ResponseBodyProfile {
        default_v2_mode: !crate::client_adapter::KiroSystemMode::for_account(&account).is_cli_api_key()
            && (adapter.profile.is_some() || feature.default_v2_mode()),
        session_title: classification.session_title,
        is_cli39,
    };
    let target_origin = crate::client_adapter::KiroSystemMode::for_account(&account).origin();
    let mut body = serialize_for_wire_profile_and_origin(
        &kiro_req,
        responses,
        modern_generate,
        response_profile,
        target_origin,
    )
    .map_err(|e| {
        UpstreamError::new(
            UpstreamErrorKind::Other,
            format!("序列化 KiroRequest 失败: {e}"),
        )
    })?;

    // 3.5 出站体积护栏(🔵 kiro.rs v63):超上游报文上限 → 先从 history 剔最老媒体瘦身,
    // 仍超限则本地 BadRequest(不发上游、不惩罚账号)。整个会话从"超限即每轮必 400 毒化"
    // 剔除会就地更新 kiro_req.conversation_state.history。
    body = enforce_body_limit_with(&mut kiro_req, body, max_body_bytes, |r| {
        serialize_for_wire_profile_and_origin(
            r,
            responses,
            modern_generate,
            response_profile,
            target_origin,
        )
    })?;

    let sim = SimResult {
        total_tokens: crate::text_tokens::count_request_tokens(&req.body)
            .min(u64::from(u32::MAX)) as u32,
        cache_read_tokens: 0,
    };
    let cache_profile = crate::prompt_cache::begin_claude_profile(
        std::mem::take(&mut req.body),
        &req.model,
        cache_policy.cap_ratio,
    );

    // 3.7 毒报文备忘录(🔵 kiro.rs v63):同字节级 payload 近期已在**多个不同账号**上被上游
    // 确定性 400 过 → 本地 BadRequest 拦截,不再打上游。兜住无视 400 仍重试的客户端。
    //
    // 「多账号」是 2026-08-02 修的:单账号 400 不判毒,否则一个坏号(如 profileArn 缺失的
    // krs-52,对任何请求都回 "Improperly formed")会把它碰到的每一份 body 全局毒化 600s。
    // 文案直接透传上游原文 —— 旧文案臆测"减少附件或历史",而实测失败请求平均 91 条消息、
    // 成功请求 242 条,体积与此无关,那句提示只会把人引向错误方向。
    // /v1/responses 的请求体里有每轮随机的 `kiro:agent_continuation_id`,指纹要把它去掉,
    // 否则同一份坏报文换号/重发永远对不上(毒报文备忘录形同虚设)。
    let poison_fp = match kiro_req.conversation_state.agent_continuation_id.as_deref() {
        Some(id) if responses => crate::poison_memo::fingerprint(&body.replacen(id, "", 1)),
        _ => crate::poison_memo::fingerprint(&body),
    };
    if let Some(upstream_msg) = crate::poison_memo::poisoned_reason(&poison_fp) {
        return Err(UpstreamError::bad_request_visible(format!(
            "该请求体已在多个账号上被上游确定性拒绝(HTTP 400),重试相同请求不会成功。上游原文: {upstream_msg}"
        )));
    }

    // 4. bearer token(apikey→kiro_api_key,social/IdC→access_token;刷新/重试由 scheduler 层负责)
    let access_token = crate::headers::bearer_token(&account)
        .ok_or_else(|| {
            UpstreamError::new(
                UpstreamErrorKind::TokenInvalid,
                "账号缺少凭据(access_token / kiro_api_key)",
            )
        })?
        .to_string();

    // 5. 发包：R23 版本画像与历史手选端点分别使用各自完整的头链和 UA。
    let url = endpoint.url();
    let version = crate::headers::kiro_version(&account);
    let op = if responses {
        "/v1/responses"
    } else {
        "generateAssistantResponse"
    };
    let body_len = body.len();
    let ua_group = feature.ua_group();
    let mode_identifier = if adapter.profile.is_some() || feature.default_v2_mode() {
        "default-v2"
    } else {
        "vibe"
    };
    let ide_version = (crate::client_adapter::KiroSystemMode::for_account(&account)
        == crate::client_adapter::KiroSystemMode::KiroIde)
        .then(|| {
            if responses {
                crate::client_adapter::IdeVersion::V1743
            } else {
                crate::client_adapter::IdeVersion::V1642
            }
        });
    let build = || {
        if crate::machine_id::is_api_key_credential(&account) {
            let invocation_id = uuid::Uuid::new_v4().to_string();
            return match endpoint.wire {
                crate::endpoint::Wire::Responses => crate::cli_api_key::wire::apply_responses_headers(
                    client.post(&url),
                    &endpoint,
                    &access_token,
                    body_len,
                ),
                crate::endpoint::Wire::KiroRuntime => crate::cli_api_key::wire::apply_generate_headers(
                    client.post(&url),
                    &endpoint,
                    &access_token,
                    body_len,
                    classification.session_title,
                    &invocation_id,
                    if classification.session_title { 1 } else { 3 },
                ),
                crate::endpoint::Wire::Rest | crate::endpoint::Wire::AwsJson10 => {
                    unreachable!("ksk_ legacy 端点在账号校验阶段拒绝")
                }
            };
        }
        match endpoint.wire {
            crate::endpoint::Wire::Responses => crate::wire_1642::apply_responses_headers_with_ide(
                client.post(&url),
                &account,
                &endpoint,
                &access_token,
                &machine_id,
                profile_arn.as_deref(),
                body_len,
                classification.session_title,
                ua_group,
                ide_version,
            ),
            crate::endpoint::Wire::KiroRuntime => crate::wire_1642::apply_generate_headers_with_ide(
                client.post(&url),
                &account,
                &endpoint,
                &access_token,
                &machine_id,
                body_len,
                classification.session_title,
                mode_identifier,
                ua_group,
                ide_version,
            ),
            crate::endpoint::Wire::Rest | crate::endpoint::Wire::AwsJson10 => {
                crate::headers::apply_streaming_headers(
                    client.post(&url),
                    &account,
                    &endpoint,
                    &access_token,
                    &machine_id,
                    &version,
                )
            }
        }
    };
    let classify = |status: u16, body: &str| {
        if responses {
            crate::error_map::classify_responses_error(status, body)
        } else {
            classify_chat_error(status, body)
        }
    };
    let resp = build().body(body).send().await.map_err(|e| {
        UpstreamError::network(format!("{op} 请求失败: {e}"))
            .with_delivery(gw_core::error::RequestDelivery::Unknown)
    })?;

    let status = resp.status();
    let resp = resp;
    if !status.is_success() {
        let body_text = resp.text().await.unwrap_or_default();
        // 验签失败(客户端回传的思考签名不被上游接受)→ 直接报伪造签名错误,不剥离重试
        // (2026-12-06 用户定,见 [`signature_rejection`])。
        // 新协议的错误码是小写 code(`…thinking_signature_invalid`),大小写不敏感地认。
        if let Some(err) = signature_rejection(
            status.as_u16(),
            &body_text,
            history_has_reasoning(&kiro_req, responses),
        ) {
            tracing::warn!(account = %account.account_id, "上游 THINKING_SIGNATURE_INVALID:客户端回传的思考签名无效,按伪造签名报错(不重试、不换号)");
            return Err(err);
        } else {
            let err = classify(status.as_u16(), &body_text);
            // 只记**报文格式/体积类**的确定性 400("Improperly formed request")。
            //
            // ⚠️ 短语门**不足以**区分「报文坏」与「账号坏」:2026-08-02 实测,`profileArn` 缺失的
            // 账号(krs-52)对任何请求都回同样的 "Improperly formed request." —— 账号问题穿着
            // 报文问题的外衣。所以这里只做**记录**,真正判毒由 `poison_memo` 按「同一 body 在
            // ≥2 个不同账号上都失败」裁决;单账号失败仅留痕,交给账号生命周期处理。
            if status.as_u16() == 400
                && err.kind == UpstreamErrorKind::BadRequest
                && body_text.contains("Improperly formed")
            {
                crate::poison_memo::remember(poison_fp, &account.account_id, body_text.trim());
            }
            return Err(err);
        }
    }

    // 6. 流式读响应字节 → eventstream 解码 → Anthropic SSE StreamItem
    let model = req.model.clone();
    // thinking 是否启用(经 override_thinking 覆写后的有效值):决定 inline `<thinking>` 解析激活。
    let thinking_enabled = messages_req
        .thinking
        .as_ref()
        .map(|t| t.is_enabled())
        .unwrap_or(false);
    let byte_stream = resp.bytes_stream();
    let billing = BillingCtx {
        sim,
        cache_profile,
        cache_managed: true,
        policy: cache_policy,
        kiro_model: kiro_req
            .conversation_state
            .current_message
            .user_input_message
            .model_id
            .clone(),
        enterprise: crate::headers::is_enterprise_priced(&account),
    };
    let events = if responses {
        crate::stream::responses_events(byte_stream)
    } else {
        crate::stream::aws_events(byte_stream)
    };
    if adapter
        .profile
        .as_ref()
        .is_some_and(|profile| matches!(
            profile.mode,
            crate::client_adapter::KiroSystemMode::KiroIde
                | crate::client_adapter::KiroSystemMode::KiroCliApiKey
        ))
    {
        let initial_user_index = messages_req
            .messages
            .iter()
            .rposition(|message| message.role == "user")
            .map(|last| {
                crate::client_adapter::user_turn_count(&messages_req.messages[..=last])
                    .saturating_sub(1)
            })
            .unwrap_or(0);
        let continuation = HttpContinuation {
            client: client.clone(),
            account: account.clone(),
            endpoint: endpoint.clone(),
            access_token: access_token.clone(),
            machine_id: machine_id.clone(),
            profile_arn: profile_arn.clone(),
            classification,
            response_profile,
            target_origin,
            responses,
            modern_generate,
            max_body_bytes,
            ua_group,
            mode_identifier,
            ide_version,
        };
        return Ok(Box::pin(adapted_ide_stream(
            events,
            kiro_req,
            initial_user_index,
            model,
            thinking_enabled,
            billing,
            tool_repair_fields,
            tool_name_map,
            tool_restorer,
            continuation,
        )));
    }
    Ok(Box::pin(eventstream_to_anthropic_with_restorer(
        events,
        model,
        thinking_enabled,
        billing,
        tool_repair_fields,
        tool_name_map,
        tool_restorer,
    )))
}

const MAX_SERVER_TOOL_ROUNDS: usize = 6;
const SERVER_ROUND_TEXT_HOLD_BYTES: usize = 512;

struct RoundTransport {
    events: crate::stream::EventStream,
    sim: SimResult,
}

trait ContinuationSender: Send + 'static {
    fn profile_mode(&self) -> crate::client_adapter::KiroSystemMode {
        crate::client_adapter::KiroSystemMode::KiroIde
    }

    fn convert_wire(&self) -> converter::ConvertWire {
        converter::ConvertWire::KiroRuntime
    }

    fn send<'a>(
        &'a mut self,
        request: &'a mut KiroRequest,
    ) -> futures::future::BoxFuture<'a, Result<RoundTransport, UpstreamError>>;
}

struct HttpContinuation {
    client: reqwest::Client,
    account: Arc<Account>,
    endpoint: crate::endpoint::Endpoint,
    access_token: String,
    machine_id: String,
    profile_arn: Option<String>,
    classification: crate::protocol::CallClassification,
    response_profile: crate::responses::ResponseBodyProfile,
    target_origin: &'static str,
    responses: bool,
    modern_generate: bool,
    max_body_bytes: usize,
    ua_group: crate::client_profile::UaGroup,
    mode_identifier: &'static str,
    ide_version: Option<crate::client_adapter::IdeVersion>,
}

impl ContinuationSender for HttpContinuation {
    fn profile_mode(&self) -> crate::client_adapter::KiroSystemMode {
        crate::client_adapter::KiroSystemMode::for_account(&self.account)
    }

    fn convert_wire(&self) -> converter::ConvertWire {
        if self.responses {
            converter::ConvertWire::Responses
        } else {
            converter::ConvertWire::KiroRuntime
        }
    }

    fn send<'a>(
        &'a mut self,
        request: &'a mut KiroRequest,
    ) -> futures::future::BoxFuture<'a, Result<RoundTransport, UpstreamError>> {
        Box::pin(async move {
            let body = serialize_for_wire_profile_and_origin(
                request,
                self.responses,
                self.modern_generate,
                self.response_profile,
                self.target_origin,
            )
            .map_err(|error| {
                UpstreamError::new(
                    UpstreamErrorKind::Other,
                    format!("序列化 KiroRequest 失败: {error}"),
                )
            })?;
            let body = enforce_body_limit_with(request, body, self.max_body_bytes, |request| {
                serialize_for_wire_profile_and_origin(
                    request,
                    self.responses,
                    self.modern_generate,
                    self.response_profile,
                    self.target_origin,
                )
            })?;
            let sim = continuation_input_tokens(
                request,
                self.responses || self.modern_generate,
            );
            let poison_fp = match request.conversation_state.agent_continuation_id.as_deref() {
                Some(id) if self.responses => {
                    crate::poison_memo::fingerprint(&body.replacen(id, "", 1))
                }
                _ => crate::poison_memo::fingerprint(&body),
            };
            if let Some(upstream_msg) = crate::poison_memo::poisoned_reason(&poison_fp) {
                return Err(UpstreamError::bad_request_visible(format!(
                    "该请求体已在多个账号上被上游确定性拒绝(HTTP 400),重试相同请求不会成功。上游原文: {upstream_msg}"
                )));
            }
            let url = self.endpoint.url();
            let body_len = body.len();
            let builder = if crate::machine_id::is_api_key_credential(&self.account) {
                let invocation_id = uuid::Uuid::new_v4().to_string();
                match self.endpoint.wire {
                    crate::endpoint::Wire::Responses => {
                        crate::cli_api_key::wire::apply_responses_headers(
                            self.client.post(&url),
                            &self.endpoint,
                            &self.access_token,
                            body_len,
                        )
                    }
                    crate::endpoint::Wire::KiroRuntime => {
                        crate::cli_api_key::wire::apply_generate_headers(
                            self.client.post(&url),
                            &self.endpoint,
                            &self.access_token,
                            body_len,
                            self.classification.session_title,
                            &invocation_id,
                            if self.classification.session_title { 1 } else { 3 },
                        )
                    }
                    crate::endpoint::Wire::Rest | crate::endpoint::Wire::AwsJson10 => {
                        return Err(UpstreamError::bad_request(
                            "ksk_ 服务端工具续发不支持 legacy 端点",
                        ));
                    }
                }
            } else {
                match self.endpoint.wire {
                    crate::endpoint::Wire::Responses => {
                        crate::wire_1642::apply_responses_headers_with_ide(
                            self.client.post(&url),
                            &self.account,
                            &self.endpoint,
                            &self.access_token,
                            &self.machine_id,
                            self.profile_arn.as_deref(),
                            body_len,
                            self.classification.session_title,
                            self.ua_group,
                            self.ide_version,
                        )
                    }
                    crate::endpoint::Wire::KiroRuntime => {
                        crate::wire_1642::apply_generate_headers_with_ide(
                            self.client.post(&url),
                            &self.account,
                            &self.endpoint,
                            &self.access_token,
                            &self.machine_id,
                            body_len,
                            self.classification.session_title,
                            self.mode_identifier,
                            self.ua_group,
                            self.ide_version,
                        )
                    }
                    crate::endpoint::Wire::Rest | crate::endpoint::Wire::AwsJson10 => {
                        return Err(UpstreamError::new(
                            UpstreamErrorKind::Other,
                            "KiroIde 服务端工具续发不支持老端点",
                        ));
                    }
                }
            };
            let response = builder.body(body).send().await.map_err(|error| {
                UpstreamError::network(format!("服务端工具续发请求失败: {error}"))
                    .with_delivery(gw_core::error::RequestDelivery::Unknown)
            })?;
            let status = response.status();
            if !status.is_success() {
                let body_text = response.text().await.unwrap_or_default();
                if let Some(error) = signature_rejection(
                    status.as_u16(),
                    &body_text,
                    history_has_reasoning(request, self.responses),
                ) {
                    return Err(error);
                }
                let error = if self.responses {
                    crate::error_map::classify_responses_error(status.as_u16(), &body_text)
                } else {
                    classify_chat_error(status.as_u16(), &body_text)
                };
                if status.as_u16() == 400
                    && error.kind == UpstreamErrorKind::BadRequest
                    && body_text.contains("Improperly formed")
                {
                    crate::poison_memo::remember(
                        poison_fp,
                        &self.account.account_id,
                        body_text.trim(),
                    );
                }
                return Err(error);
            }
            let byte_stream = response.bytes_stream();
            let events = if self.responses {
                crate::stream::responses_events(byte_stream)
            } else {
                crate::stream::aws_events(byte_stream)
            };
            Ok(RoundTransport { events, sim })
        })
    }
}

#[derive(Debug)]
struct ServerToolCall {
    id: String,
    name: String,
    raw_arguments: String,
}

impl ServerToolCall {
    fn entry(&self) -> crate::kiro_types::tool::ToolUseEntry {
        let input = if self.raw_arguments.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&self.raw_arguments).unwrap_or_else(|_| json!(self.raw_arguments))
        };
        crate::kiro_types::tool::ToolUseEntry::new(&self.id, &self.name).with_input(input)
    }
}

struct ClassifiedServerCall {
    call: ServerToolCall,
    action: crate::client_adapter::NativeToolAction,
}

enum PendingRoundEvent {
    Text(String),
    Reasoning(String, Option<String>),
}

struct ServerRound {
    content: String,
    reasoning_text: String,
    reasoning_signature: Option<String>,
    redacted_content: Option<String>,
    reasoning_seq: u32,
    open_call: Option<ServerToolCall>,
    calls: Vec<ClassifiedServerCall>,
    pending: Vec<PendingRoundEvent>,
    pending_text_bytes: usize,
    streaming: bool,
    client_content: bool,
    opening: crate::restriction_text::OpeningHold,
    refusal: Option<Refusal>,
    stop_reason: Option<String>,
    saw_payload: bool,
    saw_terminal: bool,
}

impl ServerRound {
    fn new() -> Self {
        Self {
            content: String::new(),
            reasoning_text: String::new(),
            reasoning_signature: None,
            redacted_content: None,
            reasoning_seq: 0,
            open_call: None,
            calls: Vec::new(),
            pending: Vec::new(),
            pending_text_bytes: 0,
            streaming: false,
            client_content: false,
            opening: crate::restriction_text::OpeningHold::new(),
            refusal: None,
            stop_reason: None,
            saw_payload: false,
            saw_terminal: false,
        }
    }

    fn apply_pending(tracker: &mut BlockTracker, event: PendingRoundEvent) -> Vec<SseEvent> {
        match event {
            PendingRoundEvent::Text(text) => tracker.on_text(&text),
            PendingRoundEvent::Reasoning(text, signature) => {
                tracker.on_reasoning(&text, signature.as_deref())
            }
        }
    }

    fn flush_pending(&mut self, tracker: &mut BlockTracker) -> Vec<SseEvent> {
        self.streaming = true;
        self.pending_text_bytes = 0;
        let mut events = Vec::new();
        for event in self.pending.drain(..) {
            if matches!(&event, PendingRoundEvent::Text(text) if !text.is_empty())
                || matches!(&event, PendingRoundEvent::Reasoning(text, _) if !text.is_empty())
            {
                self.client_content = true;
            }
            events.extend(Self::apply_pending(tracker, event));
        }
        events
    }

    fn deliver(&mut self, tracker: &mut BlockTracker, event: PendingRoundEvent) -> Vec<SseEvent> {
        if self.streaming {
            if matches!(&event, PendingRoundEvent::Text(text) if !text.is_empty())
                || matches!(&event, PendingRoundEvent::Reasoning(text, _) if !text.is_empty())
            {
                self.client_content = true;
            }
            return Self::apply_pending(tracker, event);
        }
        if let PendingRoundEvent::Text(text) = &event {
            self.pending_text_bytes += text.len();
        }
        self.pending.push(event);
        if self.pending_text_bytes >= SERVER_ROUND_TEXT_HOLD_BYTES {
            self.flush_pending(tracker)
        } else {
            Vec::new()
        }
    }

    fn on_text(&mut self, tracker: &mut BlockTracker, text: &str) -> Vec<SseEvent> {
        self.content.push_str(text);
        self.opening
            .push(text)
            .map(|text| self.deliver(tracker, PendingRoundEvent::Text(text)))
            .unwrap_or_default()
    }

    fn on_reasoning(
        &mut self,
        tracker: &mut BlockTracker,
        text: &str,
        signature: Option<&str>,
        redacted: Option<&str>,
        model: &str,
    ) -> Vec<SseEvent> {
        self.reasoning_text.push_str(text);
        if let Some(signature) = signature.filter(|signature| !signature.is_empty()) {
            self.reasoning_signature = Some(signature.to_string());
        }
        if let Some(redacted) = redacted.filter(|redacted| !redacted.is_empty()) {
            self.redacted_content = Some(redacted.to_string());
        }
        let held = self.opening.on_reasoning();
        let mut events = if held.is_empty() {
            Vec::new()
        } else {
            self.deliver(tracker, PendingRoundEvent::Text(held))
        };
        let signature = if redacted.is_some() { None } else { signature };
        events.extend(self.deliver(
            tracker,
            PendingRoundEvent::Reasoning(text.to_string(), signature.map(str::to_string)),
        ));
        if redacted.is_some() {
            crate::redacted_probe::capture(
                &json!({"redactedContent": redacted}),
                model,
                self.reasoning_seq,
                tracker.reasoning_block_open(),
            );
            self.reasoning_seq += 1;
        }
        events
    }

    fn complete_call(
        &mut self,
        tracker: &mut BlockTracker,
        restorer: &crate::client_adapter::ToolRestorer,
        call: ServerToolCall,
    ) -> Vec<SseEvent> {
        let action = restorer.classify_native_tool(&call.name, &call.raw_arguments);
        let client = matches!(
            &action,
            crate::client_adapter::NativeToolAction::ClientTool { .. }
        );
        let mut events = if client {
            self.flush_pending(tracker)
        } else {
            Vec::new()
        };
        if client {
            self.client_content = true;
            events.extend(tracker.on_tool_use(&call.name, &call.id, &call.raw_arguments, true));
        }
        self.calls.push(ClassifiedServerCall { call, action });
        events
    }

    fn on_tool(
        &mut self,
        tracker: &mut BlockTracker,
        restorer: &crate::client_adapter::ToolRestorer,
        name: &str,
        id: &str,
        input: &str,
        stop: bool,
    ) -> Vec<SseEvent> {
        if id.is_empty() {
            tracing::warn!("toolUseEvent 缺 toolUseId,已丢弃");
            return Vec::new();
        }
        let mut events = Vec::new();
        if self.open_call.as_ref().is_some_and(|call| call.id != id) {
            if let Some(previous) = self.open_call.take() {
                events.extend(self.complete_call(tracker, restorer, previous));
            }
        }
        let call = self.open_call.get_or_insert_with(|| ServerToolCall {
            id: id.to_string(),
            name: name.to_string(),
            raw_arguments: String::new(),
        });
        if !name.is_empty() {
            call.name = name.to_string();
        }
        call.raw_arguments.push_str(input);
        if stop {
            if let Some(call) = self.open_call.take() {
                events.extend(self.complete_call(tracker, restorer, call));
            }
        }
        events
    }

    fn finish_calls(
        &mut self,
        tracker: &mut BlockTracker,
        restorer: &crate::client_adapter::ToolRestorer,
    ) -> Vec<SseEvent> {
        self.open_call
            .take()
            .map(|call| self.complete_call(tracker, restorer, call))
            .unwrap_or_default()
    }

    fn has_server_tools(&self) -> bool {
        self.calls.iter().any(|call| {
            !matches!(
                call.action,
                crate::client_adapter::NativeToolAction::ClientTool { .. }
            )
        })
    }

    fn has_client_tools(&self) -> bool {
        self.calls.iter().any(|call| {
            matches!(
                call.action,
                crate::client_adapter::NativeToolAction::ClientTool { .. }
            )
        })
    }

    fn server_results(
        &self,
        restorer: &crate::client_adapter::ToolRestorer,
    ) -> Vec<crate::kiro_types::tool::ToolResult> {
        self.calls
            .iter()
            .filter_map(|call| match &call.action {
                crate::client_adapter::NativeToolAction::LoadResource { .. } => {
                    Some(crate::kiro_types::tool::ToolResult::success(
                        &call.call.id,
                        restorer.handle_load_resource(&call.call.raw_arguments),
                    ))
                }
                crate::client_adapter::NativeToolAction::UnmappedNative { reason } => Some(
                    crate::kiro_types::tool::ToolResult::error(&call.call.id, reason),
                ),
                crate::client_adapter::NativeToolAction::ClientTool { .. } => None,
            })
            .collect()
    }

    fn assistant(&self) -> crate::kiro_types::conversation::HistoryAssistantMessage {
        use crate::kiro_types::conversation::{
            AssistantMessage, HistoryAssistantMessage, ReasoningContent, ReasoningText,
        };
        let reasoning_content = if let Some(redacted) = &self.redacted_content {
            Some(ReasoningContent::Redacted {
                redacted_content: redacted.clone(),
            })
        } else {
            self.reasoning_signature
                .as_ref()
                .map(|signature| ReasoningContent::ReasoningText {
                    reasoning_text: ReasoningText {
                        text: self.reasoning_text.clone(),
                        signature: signature.clone(),
                    },
                })
        };
        let mut assistant = AssistantMessage::new(&self.content)
            .with_tool_uses(self.calls.iter().map(|call| call.call.entry()).collect());
        assistant.reasoning_content = reasoning_content;
        HistoryAssistantMessage {
            assistant_response_message: assistant,
        }
    }

    fn mixed_replay(
        &self,
        restorer: &crate::client_adapter::ToolRestorer,
    ) -> Option<crate::client_adapter::loaded_cache::MixedReplay> {
        let client_tool_use_id = self.calls.iter().find_map(|call| {
            matches!(
                call.action,
                crate::client_adapter::NativeToolAction::ClientTool { .. }
            )
            .then(|| call.call.id.clone())
        })?;
        Some(crate::client_adapter::loaded_cache::MixedReplay {
            client_tool_use_id,
            ordered_uses: self.calls.iter().map(|call| call.call.entry()).collect(),
            server_use_ids: self
                .calls
                .iter()
                .filter(|call| {
                    !matches!(
                        call.action,
                        crate::client_adapter::NativeToolAction::ClientTool { .. }
                    )
                })
                .map(|call| call.call.id.clone())
                .collect(),
            results: self.server_results(restorer),
        })
    }
}

fn append_server_tool_round(
    request: &mut KiroRequest,
    assistant_turn: crate::kiro_types::conversation::HistoryAssistantMessage,
    tool_results: Vec<crate::kiro_types::tool::ToolResult>,
) {
    use crate::kiro_types::conversation::{
        CurrentMessage, HistoryUserMessage, Message, UserInputMessage, UserInputMessageContext,
        UserMessage,
    };
    let state = &mut request.conversation_state;
    let previous = std::mem::take(&mut state.current_message.user_input_message);
    let model_id = previous.model_id.clone();
    let origin = previous.origin.clone();
    let tools = previous.user_input_message_context.tools.clone();
    let tools_present = previous.user_input_message_context.tools_present;
    let history_user = UserMessage {
        content: previous.content,
        model_id: previous.model_id,
        origin: previous.origin,
        images: previous.images,
        documents: previous.documents,
        user_input_message_context: UserInputMessageContext {
            tool_results: previous.user_input_message_context.tool_results,
            tools: Vec::new(),
            tools_present: false,
        },
        cache_point: previous.cache_point,
        client_cache_config: previous.client_cache_config,
    };
    state.history.push(Message::User(HistoryUserMessage {
        user_input_message: history_user,
    }));
    state.history.push(Message::Assistant(assistant_turn));
    let mut next = UserInputMessage::new("", model_id);
    next.origin = origin;
    next.user_input_message_context = UserInputMessageContext {
        tool_results,
        tools,
        tools_present,
    };
    state.current_message = CurrentMessage::new(next);
}

async fn emit_adapted_events(
    tx: &tokio::sync::mpsc::Sender<Result<StreamItem, UpstreamError>>,
    events: Vec<SseEvent>,
) -> bool {
    for event in events {
        if tx.send(Ok(StreamItem::Sse(event))).await.is_err() {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn adapted_ide_stream<S>(
    events: crate::stream::EventStream,
    mut kiro_req: KiroRequest,
    initial_user_index: usize,
    model: String,
    thinking_enabled: bool,
    mut billing: BillingCtx,
    tool_repair_fields: HashMap<String, HashSet<String>>,
    tool_name_map: HashMap<String, String>,
    tool_restorer: crate::client_adapter::ToolRestorer,
    mut continuation: S,
) -> impl futures::Stream<Item = Result<StreamItem, UpstreamError>> + Send
where
    S: ContinuationSender,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<StreamItem, UpstreamError>>(32);
    tokio::spawn(async move {
        let msg_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
        let sim_total = billing.sim.total_tokens.min(i32::MAX as u32) as i32;
        let start = SseEvent::new(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": msg_id, "type": "message", "role": "assistant",
                    "model": model, "content": [],
                    "stop_reason": null, "stop_sequence": null,
                    "usage": {"input_tokens": sim_total.max(0), "output_tokens": 1}
                }
            }),
        );
        if tx.send(Ok(StreamItem::Sse(start))).await.is_err() {
            return;
        }
        let mut tracker = BlockTracker::new(model.clone(), thinking_enabled);
        tracker.set_tool_repair_fields(tool_repair_fields);
        tracker.set_tool_name_map(tool_name_map);
        tracker.set_tool_restorer(tool_restorer.clone());
        tracker.set_emit_signature(crate::converter::thinking_signature_enabled());
        let initial_anchor = crate::client_adapter::loaded_cache::anchor_for_parts(
            &kiro_req
                .conversation_state
                .current_message
                .user_input_message
                .content,
            &kiro_req
                .conversation_state
                .current_message
                .user_input_message
                .user_input_message_context
                .tool_results,
        );
        let mode = continuation.profile_mode();
        let wire = continuation.convert_wire();
        let conversation_id = kiro_req.conversation_state.conversation_id.clone();
        let mut signals = UsageSignals::default();
        let mut output = crate::text_tokens::OutputTally::default();
        let mut legacy_output_tokens = 0_i64;
        let mut events = Some(events);
        let mut server_rounds = 0_usize;
        let mut client_output = false;
        let window = crate::converter::get_context_window_size(&model);

        loop {
            let Some(current_events) = events.take() else {
                return;
            };
            futures::pin_mut!(current_events);
            let mut round = ServerRound::new();
            let mut stream_err = None;
            while let Some(item) = current_events.next().await {
                let frame = match item {
                    Ok(frame) => frame,
                    Err(error) => {
                        stream_err = Some(error);
                        break;
                    }
                };
                match frame.message_type().unwrap_or("event") {
                    "exception" => {
                        let exception = frame.exception_type().unwrap_or("unknown");
                        if exception == "ContentLengthExceededException" {
                            round.stop_reason = Some("max_tokens".to_string());
                        } else {
                            stream_err = Some(UpstreamError::new(
                                UpstreamErrorKind::ServerError,
                                format!("上游异常 {exception}: {}", frame.payload_as_str()),
                            ));
                            break;
                        }
                        continue;
                    }
                    "error" => {
                        let code = frame.error_code().unwrap_or("unknown");
                        stream_err = Some(UpstreamError::new(
                            UpstreamErrorKind::ServerError,
                            format!("上游错误 {code}: {}", frame.payload_as_str()),
                        ));
                        break;
                    }
                    _ => {}
                }
                if frame.event_type() == Some(crate::stream::KEEPALIVE_EVENT) {
                    if tx.send(Ok(StreamItem::UpstreamKeepAlive)).await.is_err() {
                        return;
                    }
                    continue;
                }
                round.saw_payload = true;
                let event = frame.event_type().map(str::to_string);
                if round.refusal.is_some()
                    && matches!(
                        event.as_deref(),
                        Some("assistantResponseEvent" | "reasoningContentEvent" | "toolUseEvent")
                    )
                {
                    continue;
                }
                match event.as_deref() {
                    Some("assistantResponseEvent") => {
                        if let Ok(value) = frame.payload_as_json::<serde_json::Value>() {
                            if let Some(text) = value.get("content").and_then(|v| v.as_str()) {
                                output.add(text);
                                legacy_output_tokens +=
                                    crate::text_tokens::legacy_output_tokens(text);
                                let emitted = round.on_text(&mut tracker, text);
                                if !emit_adapted_events(&tx, emitted).await {
                                    return;
                                }
                            }
                        }
                    }
                    Some("reasoningContentEvent") => {
                        if let Ok(value) = frame.payload_as_json::<serde_json::Value>() {
                            let text = value.get("text").and_then(|v| v.as_str()).unwrap_or("");
                            let signature = value.get("signature").and_then(|v| v.as_str());
                            let redacted = value.get("redactedContent").and_then(|v| v.as_str());
                            output.add(text);
                            legacy_output_tokens += crate::text_tokens::legacy_output_tokens(text);
                            let emitted =
                                round.on_reasoning(&mut tracker, text, signature, redacted, &model);
                            if !emit_adapted_events(&tx, emitted).await {
                                return;
                            }
                        }
                    }
                    Some("toolUseEvent") => {
                        if let Ok(value) = frame.payload_as_json::<serde_json::Value>() {
                            let name = value.get("name").and_then(|v| v.as_str()).unwrap_or("");
                            let id = value
                                .get("toolUseId")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let input = value.get("input").and_then(|v| v.as_str()).unwrap_or("");
                            let stop = value.get("stop").and_then(|v| v.as_bool()).unwrap_or(false);
                            output.add(input);
                            legacy_output_tokens += (input.len() as i64 + 3) / 4;
                            let emitted =
                                round.on_tool(&mut tracker, &tool_restorer, name, id, input, stop);
                            if !emit_adapted_events(&tx, emitted).await {
                                return;
                            }
                        }
                    }
                    Some("tokenUsageEvent") => {
                        if let Ok(value) = frame.payload_as_json::<serde_json::Value>() {
                            let uncached = value
                                .get("uncachedInputTokens")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            let cache_read = value
                                .get("cacheReadInputTokens")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            signals.record_token_usage(uncached, cache_read);
                        }
                    }
                    Some("contextUsageEvent") => {
                        if let Ok(value) = frame.payload_as_json::<serde_json::Value>() {
                            let pct = value
                                .get("contextUsagePercentage")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0);
                            signals.context_usage_est = Some((pct * window as f64 / 100.0) as i32);
                            if pct >= 100.0 {
                                round.stop_reason =
                                    Some("model_context_window_exceeded".to_string());
                            }
                        }
                    }
                    Some("meteringEvent") => {
                        round.saw_terminal = true;
                        if let Ok(value) = frame.payload_as_json::<serde_json::Value>() {
                            if let Some(usage) = value.get("usage").and_then(|v| v.as_f64()) {
                                signals.metering_credit =
                                    Some(signals.metering_credit.unwrap_or(0.0) + usage);
                            }
                        }
                    }
                    Some("metadataEvent") => {
                        round.saw_terminal = true;
                        if let Ok(value) = frame.payload_as_json::<serde_json::Value>() {
                            crate::upstream_watch::observe_metadata(&value);
                            if value.get("stopReason").and_then(|v| v.as_str())
                                == Some("MAX_TOKENS")
                            {
                                round.stop_reason = Some("max_tokens".to_string());
                            }
                            if let Some(refusal) = parse_refusal(&value) {
                                round.refusal = Some(refusal);
                            }
                        }
                    }
                    Some(other) if other.contains("xception") || other.contains("rror") => {
                        if other.contains("ContentLengthExceeded") {
                            round.stop_reason = Some("max_tokens".to_string());
                        } else {
                            stream_err = Some(UpstreamError::new(
                                UpstreamErrorKind::ServerError,
                                format!("上游异常事件 {other}: {}", frame.payload_as_str()),
                            ));
                            break;
                        }
                    }
                    Some(other) => {
                        crate::upstream_watch::observe_event(other, &frame.payload_as_str());
                    }
                    None => {}
                }
            }
            let emitted = round.finish_calls(&mut tracker, &tool_restorer);
            if !emit_adapted_events(&tx, emitted).await {
                return;
            }
            client_output |= round.client_content;

            if let Some(error) = stream_err {
                if round.refusal.is_none() {
                    let _ = tx.send(Err(error)).await;
                    return;
                }
                tracing::warn!(model = %model, "拒答信号之后上游流又报错,按拒答处理: {error}");
            }
            if round.saw_payload && !round.saw_terminal && round.stop_reason.is_none() {
                tracing::warn!(model = %model, "服务端工具循环上游静默掐流，停止续发");
                let _ = tx.send(Ok(StreamItem::UpstreamCut)).await;
                let _ = tx
                    .send(Err(UpstreamError::new(
                        UpstreamErrorKind::Other,
                        "上游在服务端工具轮次静默掐流",
                    )))
                    .await;
                return;
            }
            if round.opening.is_restriction() {
                let _ = tx
                    .send(Err(UpstreamError::new(
                        UpstreamErrorKind::ModelNotAvailable,
                        "kiro 号被限制使用此模型(上游正文提示 access to this model is restricted)",
                    )
                    .with_status(400)
                    .as_model_restriction()))
                    .await;
                return;
            }
            if let Some(refusal) = &round.refusal {
                let explanation = refusal
                    .explanation
                    .is_empty()
                    .then(|| round.opening.refusal_text().map(str::to_string))
                    .flatten()
                    .unwrap_or_else(|| refusal.explanation.clone());
                if is_model_restriction(&explanation) {
                    let _ = tx
                        .send(Err(UpstreamError::new(
                            UpstreamErrorKind::ModelNotAvailable,
                            format!("kiro 模型访问被暂时限制: {explanation}"),
                        )
                        .with_status(400)
                        .as_model_restriction()))
                        .await;
                } else {
                    let _ = tx
                        .send(Err(UpstreamError::content_filtered(
                            &refusal.category,
                            &explanation,
                        )))
                        .await;
                }
                return;
            }

            let pure_server = round.has_server_tools() && !round.has_client_tools();
            if pure_server && round.stop_reason.is_none() {
                if server_rounds < MAX_SERVER_TOOL_ROUNDS {
                    let closing = tracker.close_active_block();
                    if !emit_adapted_events(&tx, closing).await {
                        return;
                    }
                    let assistant = round.assistant();
                    let results = round.server_results(&tool_restorer);
                    let previous = &kiro_req
                        .conversation_state
                        .current_message
                        .user_input_message;
                    crate::client_adapter::loaded_cache::record_independent_for_wire(
                        mode,
                        &conversation_id,
                        wire,
                        crate::client_adapter::loaded_cache::IndependentReplay {
                            user_index: initial_user_index,
                            anchor: initial_anchor,
                            assistant: assistant.clone(),
                            results: results.clone(),
                            model_id: previous.model_id.clone(),
                            origin: previous.origin.clone(),
                        },
                    );
                    append_server_tool_round(&mut kiro_req, assistant, results);
                    if tx.send(Ok(StreamItem::UpstreamKeepAlive)).await.is_err() {
                        return;
                    }
                    match continuation.send(&mut kiro_req).await {
                        Ok(transport) => {
                            billing.sim = transport.sim;
                            events = Some(transport.events);
                        }
                        Err(error) => {
                            let _ = tx.send(Err(error)).await;
                            return;
                        }
                    }
                    server_rounds += 1;
                    tracker.reset_round();
                    continue;
                }
                tracing::warn!(
                    max_rounds = MAX_SERVER_TOOL_ROUNDS,
                    "模型连续请求服务端工具，已达内部续发上限"
                );
                if round.content.trim().is_empty() && !client_output {
                    let _ = tx
                        .send(Err(UpstreamError::new(
                            UpstreamErrorKind::Other,
                            format!(
                                "模型连续超过 {MAX_SERVER_TOOL_ROUNDS} 次请求服务端工具，已停止续发"
                            ),
                        )))
                        .await;
                    return;
                }
            }

            if round.has_server_tools() && round.has_client_tools() {
                if let Some(replay) = round.mixed_replay(&tool_restorer) {
                    crate::client_adapter::loaded_cache::record_mixed_for_wire(
                        mode,
                        &conversation_id,
                        wire,
                        replay,
                    );
                }
            }
            if !round.opening.is_restriction() && round.refusal.is_none() {
                let held = round.opening.release();
                if !held.is_empty() {
                    let emitted = round.deliver(&mut tracker, PendingRoundEvent::Text(held));
                    if !emit_adapted_events(&tx, emitted).await {
                        return;
                    }
                }
            }
            if !round.streaming {
                let emitted = round.flush_pending(&mut tracker);
                if !emit_adapted_events(&tx, emitted).await {
                    return;
                }
            }
            client_output |= round.client_content;
            let finish_events = tracker.finish();
            if !emit_adapted_events(&tx, finish_events).await {
                return;
            }
            if tracker.thinking_only_max_tokens && round.stop_reason.is_none() {
                round.stop_reason = Some("max_tokens".to_string());
            }
            if !client_output && round.stop_reason.is_none() {
                let _ = tx
                    .send(Err(UpstreamError::new(
                        UpstreamErrorKind::EmptyResponse,
                        "上游空响应(零内容产出)",
                    )))
                    .await;
                return;
            }
            let stop_reason = round.stop_reason.unwrap_or_else(|| {
                if tracker.has_tool_use {
                    "tool_use".to_string()
                } else {
                    "end_turn".to_string()
                }
            });
            let outcome = crate::billing::finalize(
                &signals,
                &billing,
                crate::billing::OutputCounts {
                    tokenized: output.tokens(crate::converter::tokenizer_for_kiro_model(
                        &billing.kiro_model,
                    )),
                    legacy: legacy_output_tokens,
                },
                client_output,
            );
            tracing::debug!(
                model = %model,
                server_rounds,
                context = ?signals.context_usage_est,
                input = outcome.input_total,
                output = outcome.output_tokens,
                cache_read = outcome.cache_read,
                credit = ?signals.metering_credit,
                decision = ?outcome.decision,
                "服务端工具循环计费收尾"
            );
            let usage_json = outcome.usage_json();
            let _ = tx
                .send(Ok(StreamItem::Sse(SseEvent::new(
                    "message_delta",
                    json!({"type":"message_delta",
                           "delta":{"stop_reason":stop_reason,"stop_sequence":null},
                           "usage": usage_json}),
                ))))
                .await;
            let _ = tx
                .send(Ok(StreamItem::Sse(SseEvent::new(
                    "message_stop",
                    json!({"type":"message_stop"}),
                ))))
                .await;
            let _ = tx
                .send(Ok(StreamItem::Usage(outcome.chat_usage(&signals))))
                .await;
            return;
        }
    });
    tokio_stream::wrappers::ReceiverStream::new(rx)
}

/// 把上游字节流(AWS eventstream)桥接成 Anthropic SSE StreamItem 流。
///
/// 时序:message_start → [thinking 块(reasoningContentEvent / inline `<thinking>`)→
/// signature_delta → stop] → text 块 → stop → message_delta → message_stop + Usage。
/// 🔵 reasoning/签名/inline 状态机逻辑搬自 kiro.rs(已上线稳定)stream.rs。
///
/// `billing`:模拟器结果 + 计费参数快照,收尾交给 [`crate::billing::finalize`]。
#[allow(clippy::too_many_arguments)]
fn eventstream_to_anthropic_with_restorer(
    events: crate::stream::EventStream,
    model: String,
    thinking_enabled: bool,
    billing: BillingCtx,
    tool_repair_fields: HashMap<String, HashSet<String>>,
    tool_name_map: HashMap<String, String>,
    tool_restorer: crate::client_adapter::ToolRestorer,
) -> impl futures::Stream<Item = Result<StreamItem, UpstreamError>> + Send {
    async_stream_like_with_restorer(
        events,
        model,
        thinking_enabled,
        billing,
        tool_repair_fields,
        tool_name_map,
        tool_restorer,
    )
}

/// 流状态机:管理块索引与 thinking/text 块的惰性开闭 + reasoning 签名。
///
/// Anthropic 时序铁律:thinking 块必须在 text 块**之前**且独立闭合;thinking 块 stop 前
/// **默认**发一个 signature_delta——除非 `emit_signature=false`(多上游反代关签名,见该字段),
/// 此时 thinking 块照常 start/delta/stop 但不带 signature。块按出现顺序惰性开启(不预先固定
/// index 0=text),故 reasoning 先到时拿 index 0、text 拿 index 1;无 reasoning 时 text 拿 index 0。
struct BlockTracker {
    /// 下一个可用 content_block 索引。
    next_index: usize,
    /// 当前 thinking(reasoning)块是否开着。
    reasoning_active: bool,
    /// thinking 块索引(开着时有效)。
    thinking_index: Option<usize>,
    /// text 块索引(已开则有效;text 一旦开就保持到收尾)。
    text_index: Option<usize>,
    /// 是否见过原生 reasoning(见过后正文绕过任何 inline 解析,直接 text_delta)。
    native_reasoning_seen: bool,
    /// 关闭 thinking 块时透传的签名(**原样透传上游字节,不改写 f6**;上游无签名则 None
    /// → 走 `synthesize_signature` 合成)。2026-08-19 起停止改写:签名要随客户端历史回传
    /// 上行验签,改写过的会吃 400 THINKING_SIGNATURE_INVALID。
    reasoning_signature: Option<String>,
    /// 客户端请求的官方模型名。**仅** `synthesize_signature` 用(上游无签名时的兜底);
    /// 真签名已不再按它改写 f6。
    model: String,
    /// 累积的 thinking 文本(上游无签名时用于合成签名;native 与 inline 共用)。
    thinking_text: String,
    /// 是否启用 thinking(决定 inline `<thinking>` 解析是否激活)。
    thinking_enabled: bool,
    /// inline `<thinking>` 正文解析器(非 Opus 模型 thinking 走正文标签)。
    inline: crate::inline_thinking::InlineThinkingParser,
    /// 累计的输出字符(推理摘要 + 正文 + 工具参数),收尾时按模型分词器折算成 token。
    /// 点位沿用 kiro.rs:在 process_assistant_response / process_reasoning_content 处累加原始内容串。
    output: crate::text_tokens::OutputTally,
    /// 同一批内容的旧口径输出估算(逐帧累加,工具参数按字节 /4)。`cache_io_correction`
    /// 关闭时计费用,与改动前逐字节一致。
    legacy_output_tokens: i64,
    /// 是否出现过 tool_use(stop_reason 优先级判定用)。
    has_tool_use: bool,
    /// 当前开着的 tool_use 块 (块索引, toolUseId)。块不可交错——任一时刻至多一个块开着,
    /// 开新块前必关当前块。同一 toolUseId 的增量多帧匹配此项,只 start 一次。
    open_tool: Option<(usize, String)>,
    /// 已 stop 的 toolUseId 集合:用于忽略 stop 后迟到/重复帧(防向已关闭块再发 delta/stop)。
    stopped_tools: HashSet<String>,
    /// 是否开过 thinking 块(native 或 inline;thinking-only 兜底与空响应判定用)。
    thinking_opened: bool,
    /// 是否开过 text 块(text_index 会被 tool_use 关闭重置,故单独记"曾开过")。
    text_opened: bool,
    /// finish() 判定为 thinking-only:整流只有 thinking 块 → 收尾强制 stop_reason=max_tokens。
    thinking_only_max_tokens: bool,
    /// 工具防御性修复字段表（短名 → array/object 字段集）。空 = 不修复任何工具。
    /// 见 [`crate::tool_repair`]:模型偶发把 array/object 参数双重编码成字符串。
    tool_repair_fields: HashMap<String, HashSet<String>>,
    /// 上游短名 → 客户端原名；只有超过 63 字节硬限制的工具才有条目。
    tool_name_map: HashMap<String, String>,
    /// 新模式的工具名与参数还原表；空表时完全走 legacy 逐帧路径。
    tool_restorer: crate::client_adapter::ToolRestorer,
    /// 当前开着的 tool_use 若需修复,缓冲其 input(配待修复字段集)。None = 逐帧透传。
    /// caio 任一时刻至多一个块开着(见 open_tool),故单 Option 即可对应当前工具。
    tool_buf: Option<ToolInputBuffer>,
    /// 关闭 thinking 块时是否发 `signature_delta`。默认 **true**(现状:带签名)。
    /// prod 路径据 [`crate::converter::thinking_signature_enabled`] 每请求读一次设入;关掉后
    /// thinking 块照常输出但不带签名(多上游反代防 Kiro 合成签名漂到真 Anthropic/Bedrock 被拒)。
    emit_signature: bool,
}

/// 需修复工具的 input 累积缓冲。`fields` 在首帧据工具短名解析自 `tool_repair_fields`，
/// 与 `buf` 一起留存,避免续帧/收尾帧无 name 时无法再查表。
struct ToolInputBuffer {
    buf: String,
    fields: HashSet<String>,
    native_name: String,
    /// 适配调用要延迟开块，等参数齐全后一起还原名称与 JSON。
    defer_start: bool,
}

impl BlockTracker {
    fn new(model: String, thinking_enabled: bool) -> Self {
        Self {
            next_index: 0,
            reasoning_active: false,
            thinking_index: None,
            text_index: None,
            native_reasoning_seen: false,
            reasoning_signature: None,
            model,
            thinking_text: String::new(),
            thinking_enabled,
            inline: crate::inline_thinking::InlineThinkingParser::new(),
            output: Default::default(),
            legacy_output_tokens: 0,
            has_tool_use: false,
            open_tool: None,
            stopped_tools: HashSet::new(),
            thinking_opened: false,
            text_opened: false,
            thinking_only_max_tokens: false,
            tool_repair_fields: HashMap::new(),
            tool_name_map: HashMap::new(),
            tool_restorer: crate::client_adapter::ToolRestorer::default(),
            tool_buf: None,
            emit_signature: true,
        }
    }

    /// 注入工具防御性修复字段表(converter 据各工具 input_schema 算得)。
    /// 仅 prod 路径调用;测试默认空表 = 不修复,行为与改动前一致。
    fn set_tool_repair_fields(&mut self, fields: HashMap<String, HashSet<String>>) {
        self.tool_repair_fields = fields;
    }

    fn set_tool_name_map(&mut self, names: HashMap<String, String>) {
        self.tool_name_map = names;
    }

    fn set_tool_restorer(&mut self, restorer: crate::client_adapter::ToolRestorer) {
        self.tool_restorer = restorer;
    }

    /// 设置是否在 thinking 块上附 signature。prod 路径每请求据进程级热开关
    /// [`crate::converter::thinking_signature_enabled`] 读一次设入;测试可直接置 false 验证。
    fn set_emit_signature(&mut self, v: bool) {
        self.emit_signature = v;
    }

    fn reset_round(&mut self) {
        self.reasoning_active = false;
        self.thinking_index = None;
        self.text_index = None;
        self.native_reasoning_seen = false;
        self.reasoning_signature = None;
        self.thinking_text.clear();
        self.inline = crate::inline_thinking::InlineThinkingParser::new();
        self.has_tool_use = false;
        self.open_tool = None;
        self.stopped_tools.clear();
        self.thinking_opened = false;
        self.text_opened = false;
        self.thinking_only_max_tokens = false;
        self.tool_buf = None;
    }

    /// 当前是否有 thinking 块开着。**仅供 redacted 抓样记录上下文**
    /// (对抗评审 r2 #5:样本要能回答"明文与 redacted 是否共存、谁先谁后")——
    /// redacted 帧到达时若已有块开着,说明二者共存于同一段推理。
    fn reasoning_block_open(&self) -> bool {
        self.reasoning_active
    }

    /// 处理 reasoningContentEvent:捕获签名 + 逐片发 thinking_delta。
    fn on_reasoning(&mut self, text: &str, signature: Option<&str>) -> Vec<SseEvent> {
        // 1) 先捕获签名(上游在 thinking 流最后一帧单独下发 {"signature":...},无 text)。
        //    **原样透传,不再改写 f6 模型代号**(2026-08-19 起):签名要随客户端历史
        //    回传上行做结构化 reasoningContent 回放,上游验签只认原代号,改写过的
        //    签名会吃 400 THINKING_SIGNATURE_INVALID(探针实测)。f6 代号泄漏给
        //    第三方检测平台的风险,用户已明确不关心(用户体验优先)。
        //    历史遗留的改写签名(本次改动之前下发的,f6=官方名)在回传时按「代号不匹配」
        //    **丢弃**,不做反写 —— 反写方案已评估否决:改写是破坏性覆盖(原 f6 字节不复存在),
        //    反写只能照代号表重建,而重写用的是**客户端请求名**、与上游实际服务模型不恒等,
        //    猜错即 400。宁可丢一轮推理。见 history.rs::build_reasoning_content。
        if let Some(sig) = signature {
            if !sig.is_empty() {
                self.reasoning_signature = Some(sig.to_string());
            }
        }
        if text.is_empty() {
            return Vec::new();
        }
        // 2) 顺序保护:已产出过正文/工具块且无活跃 reasoning → reasoning 迟到,丢弃。
        //    用单调的 text_opened/has_tool_use(而非 text_index——它会在 text→tool 边界被
        //    close_active_block 置 None,导致迟到 reasoning 误判为合法而在 text/tool 后重开 thinking)。
        if (self.text_opened || self.has_tool_use) && !self.reasoning_active {
            tracing::warn!("reasoningContentEvent 迟于正文/工具到达,已丢弃以避免非法块顺序");
            return Vec::new();
        }
        self.native_reasoning_seen = true;
        self.thinking_text.push_str(text);
        // output 计 thinking(对齐 kiro.rs:reasoning 文本也计入输出)。
        self.output.add(text);
        self.legacy_output_tokens += crate::text_tokens::legacy_output_tokens(text);

        let mut events = Vec::new();
        // 3) 开 thinking 块(首片段或重开)+ 发 delta。
        events.extend(self.open_thinking_block_if_needed());
        events.push(self.thinking_delta(text));
        events
    }

    /// 关闭当前开着的内容块(reasoning / text / tool 中至多一个)。块不可交错的不变量:
    /// 开任何新块前都先调它。三个 close_*_if_open 各自在未开时是 no-op,故至多一个产出事件。
    fn close_active_block(&mut self) -> Vec<SseEvent> {
        let mut events = self.close_reasoning_if_open();
        events.extend(self.close_text_if_open());
        events.extend(self.close_open_tool());
        events
    }

    /// 关闭开着的 tool_use 块(若有):先冲洗缓冲(修复后)的 input,再发 content_block_stop
    /// + 记入 stopped_tools。这统一了正常 stop 与"新工具强关旧工具 / finish 收尾未 stop"边界——
    ///   缓冲路径只在此处下发一次完整(已解包修复)的 input_json_delta。
    fn close_open_tool(&mut self) -> Vec<SseEvent> {
        match self.open_tool.take() {
            Some((idx, id)) => {
                let mut events = Vec::new();
                if let Some(tb) = self.tool_buf.take() {
                    let mut repaired = crate::tool_repair::repair_str(&tb.buf, &tb.fields);
                    if tb.defer_start {
                        if repaired.trim().is_empty() {
                            repaired = "{}".into();
                        }
                        let (client_name, restored_json) =
                            self.tool_restorer.restore_json(&tb.native_name, &repaired);
                        repaired = restored_json;
                        events.push(SseEvent::new(
                            "content_block_start",
                            json!({"type":"content_block_start","index":idx,
                                   "content_block":{"type":"tool_use","id":id.clone(),"name":client_name,"input":{}}}),
                        ));
                    }
                    if !repaired.is_empty() {
                        self.output.add(&repaired);
                        self.legacy_output_tokens += (repaired.len() as i64 + 3) / 4;
                        events.push(SseEvent::new(
                            "content_block_delta",
                            json!({"type":"content_block_delta","index":idx,
                                   "delta":{"type":"input_json_delta","partial_json":repaired}}),
                        ));
                    }
                }
                self.stopped_tools.insert(id);
                events.push(SseEvent::new(
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":idx}),
                ));
                events
            }
            None => {
                // open_tool 为 None 时不应有缓冲;防御性清理,避免泄漏到下一个工具。
                self.tool_buf = None;
                Vec::new()
            }
        }
    }

    /// 开 thinking 块(若未开),返回 content_block_start(若发生)。共用于 native/inline 路径。
    /// 开块前关掉任何开着的 text/tool 块(thinking 必须独立,不与其它块交错)。
    fn open_thinking_block_if_needed(&mut self) -> Vec<SseEvent> {
        if self.reasoning_active {
            return Vec::new();
        }
        let mut events = self.close_active_block();
        let idx = self.next_index;
        self.next_index += 1;
        self.thinking_index = Some(idx);
        self.reasoning_active = true;
        self.thinking_opened = true;
        events.push(SseEvent::new(
            "content_block_start",
            json!({"type":"content_block_start","index":idx,
                   "content_block":{"type":"thinking","thinking":""}}),
        ));
        events
    }

    /// 发一个 thinking_delta(块须已开)。
    fn thinking_delta(&self, text: &str) -> SseEvent {
        let idx = self.thinking_index.unwrap_or(0);
        SseEvent::new(
            "content_block_delta",
            json!({"type":"content_block_delta","index":idx,
                   "delta":{"type":"thinking_delta","thinking":text}}),
        )
    }

    /// 关闭开着的 thinking 块(若有):发 signature_delta + content_block_stop。
    /// 时序铁律:stopped 块不能再 delta,故 signature 必须在 stop 前。
    /// native 与 inline 路径共用:有真签名则**原样透传**,否则按累积 thinking 文本合成。
    fn close_reasoning_if_open(&mut self) -> Vec<SseEvent> {
        if !self.reasoning_active {
            return Vec::new();
        }
        let mut events = Vec::new();
        if let Some(idx) = self.thinking_index {
            // emit_signature 关时:thinking 块照常闭合(content_block_stop),但**不发**
            // signature_delta。Kiro **合成**签名是 Kiro 专用、对真 Anthropic/Bedrock 验签非法,
            // (真签名自 2026-08-19 起原样透传、跨平台本就可验;此处风险只剩合成签名)
            // 多上游反代里跨通道漂移会被拒 THINKING_SIGNATURE_INVALID(见 converter::thinking_signature_enabled)。
            if self.emit_signature {
                let signature = match &self.reasoning_signature {
                    Some(s) => s.clone(),
                    None => {
                        crate::signature::synthesize_signature(&self.model, &self.thinking_text)
                    }
                };
                events.push(SseEvent::new(
                    "content_block_delta",
                    json!({"type":"content_block_delta","index":idx,
                           "delta":{"type":"signature_delta","signature":signature}}),
                ));
            }
            events.push(SseEvent::new(
                "content_block_stop",
                json!({"type":"content_block_stop","index":idx}),
            ));
        }
        self.reasoning_active = false;
        self.thinking_index = None;
        self.reasoning_signature = None;
        events
    }

    /// 开 text 块(若未开)+ 发 text_delta。开块前关掉任何开着的 reasoning/tool 块。
    fn push_text(&mut self, text: &str) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if self.text_index.is_none() {
            events.extend(self.close_active_block());
            let idx = self.next_index;
            self.next_index += 1;
            self.text_index = Some(idx);
            self.text_opened = true;
            events.push(SseEvent::new(
                "content_block_start",
                json!({"type":"content_block_start","index":idx,
                       "content_block":{"type":"text","text":""}}),
            ));
        }
        let idx = self.text_index.unwrap();
        events.push(SseEvent::new(
            "content_block_delta",
            json!({"type":"content_block_delta","index":idx,
                   "delta":{"type":"text_delta","text":text}}),
        ));
        events
    }

    /// 关闭开着的 text 块(若有)。tool_use 开块前与收尾共用:块不可交错,
    /// 开新块前必须先 stop 当前块;text_index 置 None,后续正文会另开新 text 块。
    fn close_text_if_open(&mut self) -> Vec<SseEvent> {
        match self.text_index.take() {
            Some(idx) => vec![SseEvent::new(
                "content_block_stop",
                json!({"type":"content_block_stop","index":idx}),
            )],
            None => Vec::new(),
        }
    }

    /// 处理 toolUseEvent:开/续 tool_use 块,input 增量透传为 input_json_delta。
    /// 🔵 对齐 kiro.rs stream.rs process_tool_use。普通工具名原样透传；仅超过上游
    /// 63 字节硬限制而缩短的名字，在发回客户端前按 `tool_name_map` 还原。
    ///
    /// **顺序流式假设**:Kiro 按 `stop` 字段分隔顺序流式工具(一个工具 stop=true 后才下一个),
    /// 与参考实现 kiro.rs 一致。Anthropic SSE 不允许块交错,故若上游异常交错(t1→t2→t1),
    /// 开 t2 时会强关 t1 并 tombstone(stopped_tools),迟到的 t1 续帧被忽略——保证 SSE 合法,
    /// 代价是该极端情形下 t1 的 JSON 被截断。真正支持交错需缓冲各工具 input 到 stop 再顺序吐出,
    /// 属未发生场景的复杂度,按 [[subtract-before-you-add]] 暂不实现。
    fn on_tool_use(
        &mut self,
        name: &str,
        tool_use_id: &str,
        input: &str,
        stop: bool,
    ) -> Vec<SseEvent> {
        let mut events = Vec::new();
        // 已 stop 的 tool id:忽略迟到/重复帧,避免向已关闭块再发 delta/stop(非法 SSE)。
        if self.stopped_tools.contains(tool_use_id) {
            tracing::warn!("toolUseEvent 命中已结束的 tool id {tool_use_id},忽略迟到帧");
            return events;
        }
        // 是否为当前开着工具的增量续帧(同 id)。续帧只带 input 增量,复用块,不重开。
        let is_continuation =
            matches!(&self.open_tool, Some((_, open_id)) if open_id == tool_use_id);
        if !is_continuation {
            // 新工具调用。首帧必须带 name(agentic 客户端按工具名路由);缺 name = 上游畸形帧,
            // 丢弃而非产出空名块(空名块客户端无法路由,却会以 stop_reason=tool_use 假成功收尾)。
            if name.is_empty() {
                tracing::warn!("新 toolUseEvent(id {tool_use_id})缺 name,丢弃畸形帧");
                return events;
            }
            // 正文/思考必须在 tool_use 之前:先冲洗 inline thinking 缓冲(否则缓冲内容会被
            // 推到 finish() 在 tool_use 之后才吐出,块顺序倒置)。🔵 对齐 kiro.rs process_tool_use。
            if self.thinking_enabled && !self.native_reasoning_seen {
                let segs = self.inline.flush();
                events.extend(self.apply_inline(segs));
            }
            // 关闭当前开着的块(reasoning/text/其它 tool),保证块不交错。
            events.extend(self.close_active_block());
        }
        self.has_tool_use = true;
        let idx = match &self.open_tool {
            Some((i, _)) => *i, // 续帧:复用开着的块索引
            None => {
                let i = self.next_index;
                self.next_index += 1;
                self.open_tool = Some((i, tool_use_id.to_string()));
                // 适配模式下所有工具统一走缓冲还原（包括无映射原生工具的告警与 JSON 安全回退）；
                // legacy 仍只在存在待修复字段时缓冲。
                let defer_start =
                    self.tool_restorer.is_adapted() || self.tool_restorer.contains_native(name);
                let fields = self
                    .tool_repair_fields
                    .get(name)
                    .cloned()
                    .unwrap_or_default();
                self.tool_buf = (defer_start || !fields.is_empty()).then(|| ToolInputBuffer {
                    buf: String::new(),
                    fields,
                    native_name: name.to_string(),
                    defer_start,
                });
                if !defer_start {
                    let client_name = self
                        .tool_name_map
                        .get(name)
                        .map(String::as_str)
                        .unwrap_or(name);
                    events.push(SseEvent::new(
                        "content_block_start",
                        json!({"type":"content_block_start","index":i,
                               "content_block":{"type":"tool_use","id":tool_use_id,"name":client_name,"input":{}}}),
                    ));
                }
                i
            }
        };
        if let Some(tb) = self.tool_buf.as_mut() {
            // 缓冲路径:累积 input,先不下发 delta;close_open_tool 在 stop 时解包修复后一次性下发。
            tb.buf.push_str(input);
        } else if !input.is_empty() {
            // 逐帧透传路径(无 array/object 字段的工具,零行为变更)。
            // tool input 计入 output。
            self.output.add(input);
            self.legacy_output_tokens += (input.len() as i64 + 3) / 4;
            events.push(SseEvent::new(
                "content_block_delta",
                json!({"type":"content_block_delta","index":idx,
                       "delta":{"type":"input_json_delta","partial_json":input}}),
            ));
        }
        if stop {
            // close_open_tool 统一收尾:冲洗缓冲(修复后)+ 发 content_block_stop + tombstone。
            events.extend(self.close_open_tool());
        }
        events
    }

    /// 本次响应是否产出过实质内容(正文 token / 工具调用 / 原生 reasoning / inline thinking)。
    /// 🔵 对齐 kiro.rs produced_any_content;再 OR 上 thinking_opened 覆盖 inline 路径。
    /// 用于检测"上游 200 但零事件"的空响应。
    fn produced_any_content(&self) -> bool {
        !self.output.is_empty()
            || self.has_tool_use
            || self.native_reasoning_seen
            || self.thinking_opened
    }

    /// 处理 assistantResponseEvent 正文。
    /// - 已见 native reasoning:正文是纯文本,直接发(先关 reasoning 块)。
    /// - thinking 启用但无 native:正文里可能含 inline `<thinking>` 标签,过 inline 解析器。
    /// - thinking 未启用:纯文本直发。
    fn on_text(&mut self, text: &str) -> Vec<SseEvent> {
        // output 计正文(对齐 kiro.rs process_assistant_response:在分流/标签解析前按
        // 原始 content 串累加,thinking 标签也计入 output——与 estimate_tokens 同点位)。
        if !text.is_empty() {
            self.output.add(text);
            self.legacy_output_tokens += crate::text_tokens::legacy_output_tokens(text);
        }
        // native 优先:见过原生 reasoning 后正文绕过 inline 解析。
        if self.native_reasoning_seen || !self.thinking_enabled {
            let mut events = self.close_reasoning_if_open();
            if !text.is_empty() {
                events.extend(self.push_text(text));
            }
            return events;
        }
        // inline 路径:喂解析器,翻译分段指令。
        let segments = self.inline.feed(text);
        self.apply_inline(segments)
    }

    /// 把 inline 解析器的分段指令翻译成 SSE 事件,复用块开闭/签名逻辑。
    fn apply_inline(
        &mut self,
        segments: Vec<crate::inline_thinking::InlineEvent>,
    ) -> Vec<SseEvent> {
        use crate::inline_thinking::InlineEvent;
        let mut events = Vec::new();
        for seg in segments {
            match seg {
                InlineEvent::Text(t) => events.extend(self.push_text(&t)),
                InlineEvent::ThinkingStart => events.extend(self.open_thinking_block_if_needed()),
                InlineEvent::ThinkingDelta(t) => {
                    self.thinking_text.push_str(&t);
                    events.extend(self.open_thinking_block_if_needed());
                    events.push(self.thinking_delta(&t));
                }
                InlineEvent::ThinkingEnd => events.extend(self.close_reasoning_if_open()),
            }
        }
        events
    }

    /// 收尾:冲洗 inline 残留,再关掉任何开着的块(reasoning 优先闭合,再关 text)。
    /// thinking-only 兜底在此判定:整流只产出 thinking 块 → 模型把 token 预算耗在
    /// 思考上,置 thinking_only_max_tokens 并补发一个空格 text 块(完整 start/delta/stop),
    /// 保证 content 数组含 text 块(🔵 kiro.rs stream.rs:1466-1475)。
    fn finish(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if self.thinking_enabled && !self.native_reasoning_seen {
            let tail = self.inline.finish();
            events.extend(self.apply_inline(tail));
        }
        events.extend(self.close_reasoning_if_open());
        // 关闭未收到 stop=true 的开着的 tool_use 块(否则 message_delta 前留半开块,违反时序)。
        events.extend(self.close_open_tool());
        if self.thinking_enabled && self.thinking_opened && !self.text_opened && !self.has_tool_use
        {
            self.thinking_only_max_tokens = true;
            events.extend(self.push_text(" "));
        }
        events.extend(self.close_text_if_open());
        events
    }
}

/// 上游内容安全分类器拒答的结构化信息(`metadataEvent.stopDetails.refusal`)。
#[derive(Debug, Clone, PartialEq)]
struct Refusal {
    category: String,
    explanation: String,
}

/// 从 `metadataEvent` 载荷识别分类器拒答。2026-09-29 真号实测形态:
///
/// ```json
/// {"stopDetails":{"refusal":{"category":"REASONING_EXTRACTION",
///   "explanation":"The selected model cannot continue this conversation. ..."}},
///  "stopReason":"CONTENT_FILTERED"}
/// ```
///
/// 有 `stopDetails.refusal` 即算拒答;只有 `stopReason=CONTENT_FILTERED` 没有详情时也算,
/// 类别记 `CONTENT_FILTERED`。其余 metadataEvent(正常 `end_turn` 等)返回 None。
fn parse_refusal(v: &serde_json::Value) -> Option<Refusal> {
    let str_at =
        |x: Option<&serde_json::Value>| x.and_then(|s| s.as_str()).unwrap_or_default().to_string();
    if let Some(r) = v.pointer("/stopDetails/refusal").filter(|r| r.is_object()) {
        let category = str_at(r.get("category"));
        return Some(Refusal {
            category: if category.is_empty() {
                "CONTENT_FILTERED".to_string()
            } else {
                category
            },
            explanation: str_at(r.get("explanation")),
        });
    }
    (v.get("stopReason").and_then(|s| s.as_str()) == Some("CONTENT_FILTERED")).then(|| Refusal {
        category: "CONTENT_FILTERED".to_string(),
        explanation: String::new(),
    })
}

/// 拒答说明是不是「该号对这个模型的访问被暂时限制」(2026-11-29 Kiro 新政策:反复违规
/// → 暂时禁用该模型、屡犯删号)。实测文案(经客户端翻译):「由于内容拒绝过多,您对该模型的
/// 访问已被暂时限制。」—— 外壳仍是 `stopReason=CONTENT_FILTERED`,但它说的是**号**的状态,
/// 不是本次请求内容:当成普通拒答会把无辜请求记成违规(会话级拦截、拒答暂停都会冤枉人),
/// 号也会被继续派单。识别出来改按 ModelNotAvailable:标记 (号,模型) 不可用、换号。
fn is_model_restriction(explanation: &str) -> bool {
    let e = explanation.to_ascii_lowercase();
    explanation.contains("暂时限制")
        || explanation.contains("拒绝过多")
        || e.contains("temporarily restricted")
        || e.contains("access to this model is restricted")
        || e.contains("temporarily limited")
        || e.contains("temporarily suspended")
        || (e.contains("too many") && e.contains("refus"))
}

/// 用 async-stream 风格手写状态机(不引入 async-stream crate:用 channel + task)。
#[cfg(test)]
fn async_stream_like(
    events: crate::stream::EventStream,
    model: String,
    thinking_enabled: bool,
    billing: BillingCtx,
    tool_repair_fields: HashMap<String, HashSet<String>>,
    tool_name_map: HashMap<String, String>,
) -> impl futures::Stream<Item = Result<StreamItem, UpstreamError>> + Send {
    async_stream_like_with_restorer(
        events,
        model,
        thinking_enabled,
        billing,
        tool_repair_fields,
        tool_name_map,
        crate::client_adapter::ToolRestorer::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn async_stream_like_with_restorer(
    events: crate::stream::EventStream,
    model: String,
    thinking_enabled: bool,
    billing: BillingCtx,
    tool_repair_fields: HashMap<String, HashSet<String>>,
    tool_name_map: HashMap<String, String>,
    tool_restorer: crate::client_adapter::ToolRestorer,
) -> impl futures::Stream<Item = Result<StreamItem, UpstreamError>> + Send {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<StreamItem, UpstreamError>>(32);

    tokio::spawn(async move {
        let msg_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
        // 模拟器总量作 message_start 的 input_tokens 上估(对齐 kiro.rs:message_start 先给
        // 本地估算,message_delta 末尾再发权威拆分)。
        let sim_total = billing.sim.total_tokens.min(i32::MAX as u32) as i32;
        // --- message_start ---
        // input_tokens 用 sim_total(本轮上下文总 token 估算);output 先占 1(对齐 kiro.rs)。
        // 权威计费拆分(uncached/cache_read/cache_creation)在收尾的 message_delta 下发,
        // NewAPI 以 message_delta 为准——故此处仅作首包 UI 估算,不影响计费。
        let start = SseEvent::new(
            "message_start",
            json!({
                "type": "message_start",
                "message": {
                    "id": msg_id, "type": "message", "role": "assistant",
                    "model": model, "content": [],
                    "stop_reason": null, "stop_sequence": null,
                    "usage": {"input_tokens": sim_total.max(0), "output_tokens": 1}
                }
            }),
        );
        if tx.send(Ok(StreamItem::Sse(start))).await.is_err() {
            return;
        }

        let mut tracker = BlockTracker::new(model.clone(), thinking_enabled);
        tracker.set_tool_repair_fields(tool_repair_fields);
        tracker.set_tool_name_map(tool_name_map);
        tracker.set_tool_restorer(tool_restorer);
        // 多上游反代:据热开关决定是否给 thinking 块附签名(默认开;关掉防 Kiro 合成签名漂到
        // 真 Anthropic/Bedrock 通道被拒)。每请求读一次,设置面板改后下个请求即生效。
        tracker.set_emit_signature(crate::converter::thinking_signature_enabled());
        // 本响应内已抓样的 redacted 帧序号(对抗评审 r2 #5:样本要能回答"顺序与共存")。
        let mut reasoning_seq: u32 = 0;
        // 显式 stop_reason(model_context_window_exceeded / max_tokens)。None = 收尾按
        // tool_use > end_turn 优先级推导(🔵 kiro.rs stream.rs get_stop_reason)。
        let mut stop_reason: Option<String> = None;

        // 上游计量信号(tokenUsage / contextUsage / metering),收尾交给 billing::finalize。
        let mut signals = UsageSignals::default();
        // upstream_cut 检测(封号前兆软信号,StreamItem::UpstreamCut 的发射条件):
        // - saw_upstream_payload:见过**真实上游事件帧**(不含我方合成的 message_start;
        //   合成首帧在读上游字节前就发出,拿它当"上游已接受"会把空响应误判成掐流,
        //   codex 对抗评审#3)。
        // - saw_terminal:见过正常终止信号 = metadataEvent(带 stopReason,Kiro 正常
        //   收尾帧)/ meteringEvent(流末尾的原生计费帧)/ 上游显式 stop 条件
        //   (ContentLengthExceeded、context 超限 → stop_reason 置位)。
        // EOF 时 saw_upstream_payload && !saw_terminal → 流是被上游**静默掐断**的。
        let mut saw_upstream_payload = false;
        let mut saw_terminal = false;
        // 上游内容安全分类器拒答(metadataEvent.stopDetails.refusal),收尾时决定形态。
        let mut refusal: Option<Refusal> = None;
        // 开头正文扣留:识别「号被限制使用模型」的正文形态提示(见 crate::restriction_text)。
        let mut opening = crate::restriction_text::OpeningHold::new();
        // 流中错误(读流失败 / 异常帧 / 错误帧):先跳出循环,收尾时统一处理 —— 已收到
        // CONTENT_FILTERED 时按拒答报错(不被后续网络错误盖掉),否则先交出扣住的开头文字再报错。
        let mut stream_err: Option<UpstreamError> = None;
        let window = crate::converter::get_context_window_size(&model);
        futures::pin_mut!(events);

        // 两种传输(eventstream 二进制帧 / Responses SSE)已在 crate::stream 归一成同一种事件帧;
        // Err = 读流失败 / 缓冲溢出 / 上游在流里报错(已分类),原样转给客户端并结束。
        while let Some(item) = events.next().await {
            let frame = match item {
                Ok(frame) => frame,
                Err(e) => {
                    stream_err = Some(e);
                    break;
                }
            };
            // 异常/错误帧按 :message-type 识别——异常帧常无 :event-type,
            // 只有 :message-type=exception + :exception-type,按 event_type
            // 匹配会漏进 `_ => {}` 被静默吞掉(🔵 kiro.rs events/base.rs 同路由)。
            match frame.message_type().unwrap_or("event") {
                "exception" => {
                    let ex = frame.exception_type().unwrap_or("unknown");
                    if ex == "ContentLengthExceededException" {
                        // 正常 max_tokens 截断:模型已产出内容到上限,非失败,
                        // 继续收尾(🔵 kiro.rs stream.rs:856-874)。
                        stop_reason = Some("max_tokens".to_string());
                    } else {
                        stream_err = Some(UpstreamError::new(
                            UpstreamErrorKind::ServerError,
                            format!("上游异常 {ex}: {}", frame.payload_as_str()),
                        ));
                        break;
                    }
                    continue;
                }
                "error" => {
                    let code = frame.error_code().unwrap_or("unknown");
                    stream_err = Some(UpstreamError::new(
                        UpstreamErrorKind::ServerError,
                        format!("上游错误 {code}: {}", frame.payload_as_str()),
                    ));
                    break;
                }
                _ => {}
            }
            // 上游保活:不是内容,也不算「见过上游真实数据」(否则只收过保活就 EOF 会被误报成
            // 掐流);只告诉 worker 上游还活着,刷新它的上游空闲计时(2026-11-24)。
            if frame.event_type() == Some(crate::stream::KEEPALIVE_EVENT) {
                if tx.send(Ok(StreamItem::UpstreamKeepAlive)).await.is_err() {
                    return;
                }
                continue;
            }
            // 走到这里 = 真实解出的上游事件帧(exception/error 帧已在上面
            // 提前 return/continue;ContentLengthExceeded 虽 continue 跳过本行,
            // 但它会置 stop_reason,按终止信号处理,不影响判定)。
            saw_upstream_payload = true;
            let evt = frame.event_type().map(|s| s.to_string());
            // 已收到拒答信号:之后再来的内容帧一律丢弃(不能把扣住的拒答原话冲出去,
            // 也不能在报错前又下发一段回答)。终止/计量类帧照常处理。
            if refusal.is_some()
                && matches!(
                    evt.as_deref(),
                    Some("assistantResponseEvent" | "reasoningContentEvent" | "toolUseEvent")
                )
            {
                continue;
            }
            match evt.as_deref() {
                Some("assistantResponseEvent") => {
                    if let Ok(v) = frame.payload_as_json::<serde_json::Value>() {
                        if let Some(text) = v.get("content").and_then(|c| c.as_str()) {
                            if let Some(out) = opening.push(text) {
                                for ev in tracker.on_text(&out) {
                                    if tx.send(Ok(StreamItem::Sse(ev))).await.is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }
                Some("reasoningContentEvent") => {
                    // 推理不是正文:还没扣住文字时继续等正文开头(拒答原话常跟在推理后面)。
                    let held = opening.on_reasoning();
                    if !held.is_empty() {
                        for ev in tracker.on_text(&held) {
                            if tx.send(Ok(StreamItem::Sse(ev))).await.is_err() {
                                return;
                            }
                        }
                    }
                    if let Ok(v) = frame.payload_as_json::<serde_json::Value>() {
                        let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("");
                        let sig = v.get("signature").and_then(|s| s.as_str());
                        // 抓样(2026-08-20,对抗评审 #1 + 用户决策"先监视不处理"):
                        // `redactedContent` 是 `ReasoningContent` union 的一支,
                        // **搭在本事件 payload 里**、不需要独立事件类型 —— 拆包
                        // 1.0.369 的客户端确实从响应读 `reasoningRedactedContent`
                        // (见 `oe12` / `withReasoningContent` 第 4 参)。
                        // 我方**尚未实现该支下行**(Anthropic 文档只给非流式块形状,
                        // 未描述 SSE 形状,猜错=发畸形流),所以这里只存证不处理:
                        // 本段推理仍会被下方 `on_reasoning` 在 text 为空处丢弃。
                        // 详见 crate::redacted_probe 的模块文档。
                        let has_redacted = crate::redacted_probe::payload_has_redacted(&v);
                        if has_redacted {
                            crate::redacted_probe::capture(
                                &v,
                                &model,
                                reasoning_seq,
                                tracker.reasoning_block_open(),
                            );
                            reasoning_seq += 1;
                        }
                        // 【对抗评审 r2 #1 High】redacted 帧的 `signature` **绝不能**
                        // 进 tracker。`on_reasoning` 在 `text.is_empty()` **之前**就捕获
                        // 签名,所以序列
                        //   thinking A → signature A → redacted R + signature R
                        // 会让 R 的签名覆盖 A,收尾下发「thinking A + signature R」——
                        // 这不是丢一段推理,是**制造错误的密文归属**:客户端把它写进历史,
                        // 下一轮上行验签失败 → 400 THINKING_SIGNATURE_INVALID → 剥全部
                        // 历史 reasoning 重试。比缺失严重得多。
                        // 「只观测不处理」必须**真的**零副作用:text 照常透传(若有),
                        // 但签名按 None 处理。
                        let sig = if has_redacted { None } else { sig };
                        for ev in tracker.on_reasoning(text, sig) {
                            if tx.send(Ok(StreamItem::Sse(ev))).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                Some("toolUseEvent") => {
                    let held = opening.release();
                    if !held.is_empty() {
                        for ev in tracker.on_text(&held) {
                            if tx.send(Ok(StreamItem::Sse(ev))).await.is_err() {
                                return;
                            }
                        }
                    }
                    // 上游 payload(camelCase):{name, toolUseId,
                    // input(String,默认"",可增量部分 JSON), stop(bool,默认 false)}。
                    if let Ok(v) = frame.payload_as_json::<serde_json::Value>() {
                        let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("");
                        let id = v.get("toolUseId").and_then(|x| x.as_str()).unwrap_or("");
                        let input = v.get("input").and_then(|x| x.as_str()).unwrap_or("");
                        let stop = v.get("stop").and_then(|x| x.as_bool()).unwrap_or(false);
                        if id.is_empty() {
                            tracing::warn!("toolUseEvent 缺 toolUseId,已丢弃");
                        } else {
                            for ev in tracker.on_tool_use(name, id, input, stop) {
                                if tx.send(Ok(StreamItem::Sse(ev))).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
                Some("tokenUsageEvent") => {
                    // Kiro 精确 token 计量(含 thinking)。🔵 对齐 kiro.rs stream.rs:822——
                    // 总输入真值 = uncached+cacheRead,覆盖 contextUsage 推算。
                    // cacheWrite 不取:v53 统一模型不单列 cache_creation(见收尾),取了
                    // 反而会被 build_usage_json 从 uncached 再减一遍 → 过度计费。
                    if let Ok(v) = frame.payload_as_json::<serde_json::Value>() {
                        let uncached = v
                            .get("uncachedInputTokens")
                            .and_then(|x| x.as_i64())
                            .unwrap_or(0);
                        let cr = v
                            .get("cacheReadInputTokens")
                            .and_then(|x| x.as_i64())
                            .unwrap_or(0);
                        signals.record_token_usage(uncached, cr);
                    }
                }
                Some("contextUsageEvent") => {
                    // 据上下文占比推算 input token(tokenUsage 缺席时的回退基准)。
                    // 🔵 对齐 kiro.rs stream.rs:803——pct×窗口;100% 触发上下文超限。
                    if let Ok(v) = frame.payload_as_json::<serde_json::Value>() {
                        let pct = v
                            .get("contextUsagePercentage")
                            .and_then(|x| x.as_f64())
                            .unwrap_or(0.0);
                        // 真值优先:tokenUsage 出现即覆盖估算;用 contextUsage 时收尾减本轮输出(见 UsageSignals::billed_input)。
                        signals.record_context_usage((pct * window as f64 / 100.0) as i32);
                        if pct >= 100.0 {
                            stop_reason = Some("model_context_window_exceeded".to_string());
                        }
                    }
                }
                Some("meteringEvent") => {
                    // Kiro 原生计费(真号本次真实积分消耗,单位通常 "credit"),落请求日志
                    // 的"credit"列。流末尾帧:见过它 = 上游完整跑完了本次计费,视作正常终止信号。
                    saw_terminal = true;
                    if let Ok(v) = frame.payload_as_json::<serde_json::Value>() {
                        if let Some(u) = v.get("usage").and_then(|x| x.as_f64()) {
                            signals.record_metering(u);
                        }
                    }
                }
                Some("metadataEvent") => {
                    // Kiro 正常收尾帧(带 stopReason):**正常终止信号**。
                    // 它的缺席正是「静默掐流」的判据(见收尾处 UpstreamCut 发射)。
                    // MAX_TOKENS 映射为客户端 max_tokens；CONTENT_FILTERED 走拒答分类，
                    // 其余 stopReason 仍按既有优先级推导。
                    saw_terminal = true;
                    if let Ok(v) = frame.payload_as_json::<serde_json::Value>() {
                        crate::upstream_watch::observe_metadata(&v);
                        if v.get("stopReason").and_then(|reason| reason.as_str())
                            == Some("MAX_TOKENS")
                        {
                            stop_reason = Some("max_tokens".to_string());
                        }
                        if let Some(r) = parse_refusal(&v) {
                            refusal = Some(r);
                        }
                    }
                }
                // event-type 异常名兜底(:message-type=event 但 event-type 是异常名
                // 的奇异帧;常规异常帧已在上方按 :message-type 路由)。
                // ContentLengthExceeded 同样按 max_tokens 正常收尾,其余报错终止,
                // 不再补发 message_delta/message_stop/Usage:避免「error 后又正常
                // 收尾计费」的自相矛盾序列(🔵 对齐 kiro.rs stream.rs:1394 注释)。
                Some(other) if other.contains("xception") || other.contains("rror") => {
                    if other.contains("ContentLengthExceeded") {
                        stop_reason = Some("max_tokens".to_string());
                    } else {
                        stream_err = Some(UpstreamError::new(
                            UpstreamErrorKind::ServerError,
                            format!("上游异常事件 {other}: {}", frame.payload_as_str()),
                        ));
                        break;
                    }
                }
                Some(other) => crate::upstream_watch::observe_event(other, &frame.payload_as_str()),
                None => {}
            }
        }

        // 流中错误:已收到 CONTENT_FILTERED → 落到下面的拒答收尾(拒答优先,见 ④');
        // 否则交出扣住的开头文字(不能吞掉正文)后原样报错并结束。
        if let Some(e) = stream_err {
            if refusal.is_none() {
                let held = opening.release();
                if !held.is_empty() {
                    for ev in tracker.on_text(&held) {
                        if tx.send(Ok(StreamItem::Sse(ev))).await.is_err() {
                            return;
                        }
                    }
                }
                let _ = tx.send(Err(e)).await;
                return;
            }
            tracing::warn!(model = %model, "拒答信号之后上游流又报错,按拒答处理: {e}");
        }

        // --- upstream_cut 发射(封号前兆软信号,only-EOF 路径)---
        // 判定:见过真实上游事件帧,但直到底层 EOF 都没见到任何正常终止信号
        // (metadataEvent / meteringEvent / 显式 stop 条件)→ 流是被上游静默掐断的,
        // 而非正常收尾。实测这种流之后 4-20 分钟账号吃 TEMPORARILY_SUSPENDED。
        // worker 收到后只记录 + 软冷却,不转发客户端;下方 finish 合成收尾照常发出
        // (客户端仍拿到完整形态的消息,掐流事实由 error_kind=upstream_cut 落库)。
        // 只发一次;正常 finish 路径(有终止信号)不发。
        // 传输错误(读流 Err)不发:那条路已有 Err → report_failure 的既有口径兜底,
        // 再发会让同一次故障进两套体系(codex 对抗评审#2:隔离原则)。
        if saw_upstream_payload && !saw_terminal && stop_reason.is_none() {
            tracing::warn!(model = %model,
                "上游静默掐流:见过 payload 但无终止事件就 EOF,上报 upstream_cut");
            let _ = tx.send(Ok(StreamItem::UpstreamCut)).await;
        }

        // 扣住的开头就是「号被限制使用模型」提示:不下发,按模型不可用处理(标记号+模型、换号),
        // 不当成功计费、不记违规。必须在 answered / finish 之前判。
        if opening.is_restriction() {
            tracing::warn!(model = %model, held = %opening.held_preview(),
                "上游以正文返回「号被限制使用此模型」,按模型不可用处理(换号,不下发)");
            let _ = tx
                .send(Err(UpstreamError::new(
                    UpstreamErrorKind::ModelNotAvailable,
                    "kiro 号被限制使用此模型(上游正文提示 access to this model is restricted)",
                )
                .with_status(400)
                .as_model_restriction()))
                .await;
            return;
        }
        // 上游给了 CONTENT_FILTERED:扣住的文字一律不下发(扣着的只可能是提示的开头);是拒答原话
        // (12-06 正文形态,全句或只到一部分)就作为拒答说明走下面的报错(上游这时多半不带 explanation)。
        let held_refusal = match &refusal {
            Some(_) => opening.refusal_text().map(str::to_owned),
            None => None,
        };
        let held = opening.release();
        if refusal.is_none() && !held.is_empty() {
            for ev in tracker.on_text(&held) {
                if tx.send(Ok(StreamItem::Sse(ev))).await.is_err() {
                    return;
                }
            }
        }

        // ④' 分类器拒答:**一律报错**(2026-12-06 用户定「被拒绝一定要报错给用户」)。以前已有
        // 正文/工具调用时按 `stop_reason=refusal` 正常收尾,客户拿到 200 + 半截回答(或一句拒答
        // 原话)且照常计费,看不出被拒。现在终态都是 Err(ContentFiltered):首包前 = 400,
        // 已开流 = SSE error(invalid_request_error,客户端不自动重试);不发 Usage、不计费。
        // 文案带上游类别与说明(说明缺席时用扣住的拒答原话)。账号不受罚、不换号(见
        // UpstreamErrorKind 注释);会话拦截 / 号级冷却按 error_kind 照常记账。
        // 必须排在空响应检测之前:否则零产出拒答又会落回笼统的 EmptyResponse。
        if let Some(r) = &refusal {
            let explanation = match (&r.explanation, &held_refusal) {
                (e, Some(text)) if e.is_empty() => text.clone(),
                (e, _) => e.clone(),
            };
            // 说明原文是上游给的(不是客户内容),记下来:11-29 追查时它是唯一线索、却没落日志。
            let shown: String = explanation.chars().take(300).collect();
            let answered = tracker.text_opened || tracker.has_tool_use;
            tracing::warn!(model = %model, category = %r.category, answered,
                text_form = held_refusal.is_some(), explanation = %shown, "上游分类器拒答");
            if is_model_restriction(&explanation) {
                tracing::warn!(model = %model, "上游:该号因拒答过多被暂时限制使用此模型,按模型不可用处理(换号,不记违规)");
                let _ = tx
                    .send(Err(UpstreamError::new(
                        UpstreamErrorKind::ModelNotAvailable,
                        format!(
                            "kiro 模型访问被暂时限制(拒答过多): {} {}",
                            r.category, shown
                        ),
                    )
                    .with_status(400)
                    .as_model_restriction()))
                    .await;
                return;
            }
            let _ = tx
                .send(Err(UpstreamError::content_filtered(
                    &r.category,
                    &explanation,
                )))
                .await;
            return;
        }

        // --- 收尾:关掉任何开着的块(thinking/text)+ thinking-only 兜底 ---
        let finish_events = tracker.finish();

        // ⑤ 空响应检测(v60 契约):到达此处 = 流无失败;零实质产出且无显式 stop_reason
        // (max_tokens/context 超限的零产出是合法退化,不算空)→ 终态 Err(EmptyResponse),
        // 跳过 message_delta/message_stop/Usage(message_start 已急发无妨,不构成非法序列)。
        // worker 的 Err 路径会 report_failure → scheduler v58 阈值冷却,并向客户端转发
        // 终态 SSE error,Anthropic 客户端自行重试。不做任何换 ID 重发(v60 已删,有害)。
        if !tracker.produced_any_content() && stop_reason.is_none() {
            tracing::warn!("检测到空响应:上游 200 但零内容产出");
            let _ = tx
                .send(Err(UpstreamError::new(
                    UpstreamErrorKind::EmptyResponse,
                    "上游空响应(零内容产出)",
                )))
                .await;
            return;
        }
        for ev in finish_events {
            let _ = tx.send(Ok(StreamItem::Sse(ev))).await;
        }
        // thinking-only:finish() 判定整流只有 thinking 块 → max_tokens(模型把预算耗在思考上)。
        // 仅在无显式 stop_reason 时填:context 超限(model_context_window_exceeded)等显式终态
        // 优先,不被 thinking-only 兜底覆盖(显式 stop_reason 优先契约)。
        if tracker.thinking_only_max_tokens && stop_reason.is_none() {
            stop_reason = Some("max_tokens".to_string());
        }
        // stop_reason 优先级:显式 > tool_use > end_turn(🔵 kiro.rs get_stop_reason)。
        let stop_reason = stop_reason.unwrap_or_else(|| {
            if tracker.has_tool_use {
                "tool_use".to_string()
            } else {
                "end_turn".to_string()
            }
        });

        // --- 计费收尾(见 crate::billing)---
        // 零产出保护:本轮没交付任何实质内容(正文/工具调用/思考)则不计缓存
        // (用户没拿到东西不该为缓存付费)。
        //
        // ⚠️ 判据必须是 `produced_any_content()` 而不是「输出 token 为 0」:
        // 裸工具调用(空参数 `{}` 的 tool_use)输出恰为 0,但用户实实在在
        // 收到了 tool_use 并据此执行 —— 旧判据会把整轮的缓存折扣误清。
        // (2026-08-24 生产实测:agentbridge 轮询循环里 get_messages({}) 每轮 327k
        // 输入被全价计费,panel 显示"无缓存命中",而上游明明有缓存。)
        // 真正的零事件空流自有 EmptyResponse 兜底(400,见零产出窥探)。
        let outcome = crate::billing::finalize(
            &signals,
            &billing,
            crate::billing::OutputCounts {
                tokenized: tracker
                    .output
                    .tokens(crate::converter::tokenizer_for_kiro_model(
                        &billing.kiro_model,
                    )),
                legacy: tracker.legacy_output_tokens,
            },
            tracker.produced_any_content(),
        );
        tracing::debug!(
            model = %model,
            context = ?signals.context_usage_est,
            input = outcome.input_total,
            output = outcome.output_tokens,
            cache_read = outcome.cache_read,
            credit = ?signals.metering_credit,
            decision = ?outcome.decision,
            "缓存计费收尾"
        );
        let usage_json = outcome.usage_json();
        let _ = tx
            .send(Ok(StreamItem::Sse(SseEvent::new(
                "message_delta",
                json!({"type":"message_delta",
                       "delta":{"stop_reason":stop_reason,"stop_sequence":null},
                       "usage": usage_json}),
            ))))
            .await;
        let _ = tx
            .send(Ok(StreamItem::Sse(SseEvent::new(
                "message_stop",
                json!({"type":"message_stop"}),
            ))))
            .await;
        // 结构化 usage(gw-app 路由到 UsageSink 入库):input_tokens 取计费输入总量(含缓存部分、
        // 不含本轮输出;与 SSE 的 uncached 拆分口径不同——SSE 给客户端看拆分,库记总账)。
        let _ = tx
            .send(Ok(StreamItem::Usage(outcome.chat_usage(&signals))))
            .await;
    });

    tokio_stream::wrappers::ReceiverStream::new(rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    // ===== 出站体积护栏 enforce_body_limit(🔵 kiro.rs v63 移植)=====
    mod body_limit {
        use super::super::enforce_body_limit;
        use crate::kiro_types::conversation::{
            ConversationState, CurrentMessage, HistoryUserMessage, KiroDocument, Message,
            UserInputMessage, UserMessage,
        };
        use crate::kiro_types::request::KiroRequest;
        use gw_core::error::UpstreamErrorKind;

        fn req_with_history_doc(b64_len: usize) -> KiroRequest {
            let mut hist = UserMessage::new("analyze this", "claude-opus-4.8");
            hist.documents
                .push(KiroDocument::from_base64("doc", "pdf", "A".repeat(b64_len)));
            let cs = ConversationState::new("conv")
                .with_current_message(CurrentMessage::new(UserInputMessage::new(
                    "hello",
                    "claude-opus-4.8",
                )))
                .with_history(vec![Message::User(HistoryUserMessage {
                    user_input_message: hist,
                })]);
            KiroRequest {
                conversation_state: cs,
                profile_arn: None,
                additional_model_request_fields: None,
                agent_mode: Some("vibe".into()),
                system_prompt: None,
            }
        }

        #[test]
        fn under_limit_passthrough_unchanged() {
            let mut req = req_with_history_doc(100);
            let body = serde_json::to_string(&req).unwrap();
            let original = body.clone();
            let out = enforce_body_limit(&mut req, body, 1_000_000).unwrap();
            assert_eq!(out, original, "未超限不应改动请求体");
            // 历史媒体应原样保留
            if let Message::User(u) = &req.conversation_state.history[0] {
                assert_eq!(u.user_input_message.documents.len(), 1);
            }
        }

        #[test]
        fn over_limit_sheds_history_media_and_passes() {
            let mut req = req_with_history_doc(50_000);
            let body = serde_json::to_string(&req).unwrap();
            assert!(body.len() > 10_000);
            let out = enforce_body_limit(&mut req, body, 10_000).unwrap();
            assert!(out.len() <= 10_000, "剔除后应低于上限,实际 {}", out.len());
            assert!(out.contains("attachment omitted"), "剔除回合应带占位说明");
            if let Message::User(u) = &req.conversation_state.history[0] {
                assert!(u.user_input_message.documents.is_empty());
            }
        }

        #[test]
        fn over_limit_no_sheddable_media_rejects_bad_request() {
            // 超大的是当前消息文本(history 无媒体可剔)→ BadRequest
            let mut hist = UserMessage::new("x".repeat(50_000), "claude-opus-4.8");
            hist.documents.clear();
            let cs = ConversationState::new("conv")
                .with_current_message(CurrentMessage::new(UserInputMessage::new(
                    "hi",
                    "claude-opus-4.8",
                )))
                .with_history(vec![Message::User(HistoryUserMessage {
                    user_input_message: hist,
                })]);
            let mut req = KiroRequest {
                conversation_state: cs,
                profile_arn: None,
                additional_model_request_fields: None,
                agent_mode: Some("vibe".into()),
                system_prompt: None,
            };
            let body = serde_json::to_string(&req).unwrap();
            let err = enforce_body_limit(&mut req, body, 10_000).unwrap_err();
            assert_eq!(
                err.kind,
                UpstreamErrorKind::BadRequest,
                "无媒体可剔应 BadRequest"
            );
        }
    }

    // 收集事件的 (event名, delta类型 或 block类型) 便于断言时序。
    fn tag(ev: &SseEvent) -> String {
        let d = &ev.data;
        if let Some(t) = d
            .get("delta")
            .and_then(|x| x.get("type"))
            .and_then(|x| x.as_str())
        {
            format!("{}:{}", ev.event, t)
        } else if let Some(t) = d
            .get("content_block")
            .and_then(|x| x.get("type"))
            .and_then(|x| x.as_str())
        {
            format!("{}:{}", ev.event, t)
        } else {
            ev.event.clone()
        }
    }

    fn tags(evs: &[SseEvent]) -> Vec<String> {
        evs.iter().map(tag).collect()
    }

    #[test]
    fn reasoning_then_text_orders_thinking_before_text() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let mut all = Vec::new();
        all.extend(t.on_reasoning("思考片段", None));
        all.extend(t.on_text("正文")); // 应先关 thinking(带 signature_delta+stop)再开 text
        all.extend(t.finish());
        let seq = tags(&all);
        assert_eq!(
            seq,
            vec![
                "content_block_start:thinking",
                "content_block_delta:thinking_delta",
                "content_block_delta:signature_delta",
                "content_block_stop",
                "content_block_start:text",
                "content_block_delta:text_delta",
                "content_block_stop",
            ],
            "thinking 块必须在 text 块前并独立闭合(带 signature_delta)"
        );
    }

    #[test]
    fn thinking_index_zero_text_index_one() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let r = t.on_reasoning("x", None);
        // 首个 content_block_start 的 index=0 且为 thinking
        assert_eq!(r[0].data["index"], 0);
        assert_eq!(r[0].data["content_block"]["type"], "thinking");
        let tx = t.on_text("y");
        // text 块拿 index 1(close_reasoning 的事件在前)
        let start = tx
            .iter()
            .find(|e| e.event == "content_block_start")
            .unwrap();
        assert_eq!(start.data["index"], 1);
        assert_eq!(start.data["content_block"]["type"], "text");
    }

    #[test]
    fn 超长工具短名发回客户端前还原且普通名不动() {
        let original = "mcp__plugin_very_long_server_name__extremely_long_tool_name_exceeds_63";
        let short = "mcp__short_deadbeef";
        let mut tracker = BlockTracker::new("claude-sonnet-5.5".into(), false);
        tracker.set_tool_name_map(HashMap::from([(short.to_string(), original.to_string())]));
        let events = tracker.on_tool_use(short, "call-long", "{}", true);
        assert_eq!(events[0].data["content_block"]["name"], original);
        let plain = tracker.on_tool_use("read_file", "call-plain", "{}", true);
        assert_eq!(plain[0].data["content_block"]["name"], "read_file");
    }

    #[test]
    fn text_only_uses_index_zero() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let evs = t.on_text("hello");
        assert_eq!(evs[0].data["index"], 0);
        assert_eq!(evs[0].data["content_block"]["type"], "text");
    }

    /// 【对抗评审 r2 #1 High】redacted 帧的签名**绝不能**覆盖合法 thinking 的签名。
    ///
    /// 真实序列:`thinking A → signature A → redacted R + signature R`。
    /// `on_reasoning` 在 `text.is_empty()` **之前**捕获签名,所以若把 R 的签名喂进来,
    /// 收尾会下发「thinking A + signature R」—— 制造错误的密文归属,客户端写进历史后
    /// 下一轮上行验签失败 → 400 → 剥全历史 reasoning 重试。比丢一段推理严重得多。
    /// 调用点(`async_stream_like` 的 reasoningContentEvent 分支)据 `payload_has_redacted`
    /// 把该帧的 sig 置 None,本测试锁住"置 None 后归属正确"。
    #[test]
    fn redacted_frame_signature_must_not_overwrite_thinking_signature() {
        const SIG_A: &str = "Ev4BCmMIDhABGAIqQDLCxOcAxIGpEWzaBVN/7Rhnn7KPNqmlN3pQgWXeogdRhOlKAvxTylSWauMzkhf1NcylYW38yAUC463X+Bvj1YMyDWNsYXVkZS1xdWluY2U4AEIIdGhpbmtpbmcSDJZPrLrFRh2MFQgTIRoMLunMMbV2gAt9AB3FIjAfpHy8DkJKmF8LaQs9OEJhpMGgRwQvd6qHoPV5Rz2jXdeuhTBoQnCIMS44GqTamasqSZscuKHM930rQ31rcriqFj3AzLv8RnxlyFiu/fdDdt9YiFKtO38Cy4iqw35ZEKQr9J0/Mkru/S451tutqRClvGDgnIrJ2N0D3dcYAQ==";
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        t.on_reasoning("thinking A", None); // 开块 + 发 delta
        t.on_reasoning("", Some(SIG_A)); // 签名帧(无 text)
        // redacted 帧:调用点已把 sig 置 None,text 仍照常透传(此例为空)。
        t.on_reasoning("", None);
        let close = t.close_reasoning_if_open();
        let sig = close
            .iter()
            .find(|e| tag(e) == "content_block_delta:signature_delta")
            .expect("应有 signature_delta")
            .data["delta"]["signature"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(sig, SIG_A, "必须仍是 thinking A 自己的签名");
    }

    /// 反证:证明上面那条抑制是**承重**的 —— 若把 redacted 帧的签名喂进 tracker,
    /// 归属确实会被污染。这条测试存在的意义是:有人日后"简化"掉调用点的
    /// `let sig = if has_redacted { None } else { sig };` 时,能立刻看到代价。
    #[test]
    fn unsuppressed_redacted_signature_would_corrupt_attribution() {
        const SIG_A: &str = "Ev4BCmMIDhABGAIqQDLCxOcAxIGpEWzaBVN/7Rhnn7KPNqmlN3pQgWXeogdRhOlKAvxTylSWauMzkhf1NcylYW38yAUC463X+Bvj1YMyDWNsYXVkZS1xdWluY2U4AEIIdGhpbmtpbmcSDJZPrLrFRh2MFQgTIRoMLunMMbV2gAt9AB3FIjAfpHy8DkJKmF8LaQs9OEJhpMGgRwQvd6qHoPV5Rz2jXdeuhTBoQnCIMS44GqTamasqSZscuKHM930rQ31rcriqFj3AzLv8RnxlyFiu/fdDdt9YiFKtO38Cy4iqw35ZEKQr9J0/Mkru/S451tutqRClvGDgnIrJ2N0D3dcYAQ==";
        const SIG_R: &str = "cmVkYWN0ZWQtc2lnbmF0dXJlLW5vdC1vdXJz";
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        t.on_reasoning("thinking A", None);
        t.on_reasoning("", Some(SIG_A));
        t.on_reasoning("", Some(SIG_R)); // ← 未抑制:模拟 bug
        let close = t.close_reasoning_if_open();
        let sig = close
            .iter()
            .find(|e| tag(e) == "content_block_delta:signature_delta")
            .expect("应有 signature_delta")
            .data["delta"]["signature"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(sig, SIG_R, "未抑制时确实会被覆盖 —— 这就是必须抑制的理由");
        assert_ne!(sig, SIG_A);
    }

    #[test]
    fn real_signature_passed_through_untouched() {
        // 上游给真签名 → 关闭块时**原样透传**(2026-08-19 起不再改写 f6 代号:
        // 签名要随历史回传上行验签,改写过的会吃 400 THINKING_SIGNATURE_INVALID)。
        const REAL_SIG: &str = "Ev4BCmMIDhABGAIqQDLCxOcAxIGpEWzaBVN/7Rhnn7KPNqmlN3pQgWXeogdRhOlKAvxTylSWauMzkhf1NcylYW38yAUC463X+Bvj1YMyDWNsYXVkZS1xdWluY2U4AEIIdGhpbmtpbmcSDJZPrLrFRh2MFQgTIRoMLunMMbV2gAt9AB3FIjAfpHy8DkJKmF8LaQs9OEJhpMGgRwQvd6qHoPV5Rz2jXdeuhTBoQnCIMS44GqTamasqSZscuKHM930rQ31rcriqFj3AzLv8RnxlyFiu/fdDdt9YiFKtO38Cy4iqw35ZEKQr9J0/Mkru/S451tutqRClvGDgnIrJ2N0D3dcYAQ==";
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        t.on_reasoning("think", Some(REAL_SIG));
        let close = t.close_reasoning_if_open();
        let sig_ev = close
            .iter()
            .find(|e| tag(e) == "content_block_delta:signature_delta")
            .expect("应有 signature_delta");
        let sig = sig_ev.data["delta"]["signature"].as_str().unwrap();
        assert_eq!(sig, REAL_SIG, "真签名必须逐字节透传,不得改写");
    }

    #[test]
    fn no_signature_synthesizes_one() {
        // 上游无签名 → 合成一个(含官方名)。
        let mut t = BlockTracker::new("claude-opus-4-6".to_string(), false);
        t.on_reasoning("reasoning text here", None);
        let close = t.close_reasoning_if_open();
        let sig_ev = close
            .iter()
            .find(|e| tag(e) == "content_block_delta:signature_delta")
            .expect("应有 signature_delta");
        let sig = sig_ev.data["delta"]["signature"].as_str().unwrap();
        assert!(!sig.is_empty(), "无上游签名时应合成非空签名");
        let raw = base64::engine::general_purpose::STANDARD
            .decode(sig)
            .unwrap();
        assert!(String::from_utf8_lossy(&raw).contains("claude-opus-4-6"));
    }

    #[test]
    fn signature_suppressed_when_emit_disabled_even_with_real_upstream_sig() {
        // emit_signature=false:即便上游给了真签名,关闭 thinking 块时也**不发** signature_delta,
        // 但仍发 content_block_stop(块照常闭合)。多上游反代:不向会话注入跨通道非法签名。
        const REAL_SIG: &str = "Ev4BCmMIDhABGAIqQDLCxOcAxIGpEWzaBVN/7Rhnn7KPNqmlN3pQgWXeogdRhOlKAvxTylSWauMzkhf1NcylYW38yAUC463X+Bvj1YMyDWNsYXVkZS1xdWluY2U4AEIIdGhpbmtpbmcSDJZPrLrFRh2MFQgTIRoMLunMMbV2gAt9AB3FIjAfpHy8DkJKmF8LaQs9OEJhpMGgRwQvd6qHoPV5Rz2jXdeuhTBoQnCIMS44GqTamasqSZscuKHM930rQ31rcriqFj3AzLv8RnxlyFiu/fdDdt9YiFKtO38Cy4iqw35ZEKQr9J0/Mkru/S451tutqRClvGDgnIrJ2N0D3dcYAQ==";
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        t.set_emit_signature(false);
        t.on_reasoning("think", Some(REAL_SIG));
        let close = t.close_reasoning_if_open();
        assert!(
            !close
                .iter()
                .any(|e| e.data["delta"]["type"] == "signature_delta"),
            "关签名时不应发 signature_delta"
        );
        assert!(
            close.iter().any(|e| e.data["type"] == "content_block_stop"),
            "thinking 块仍须正常闭合(content_block_stop)"
        );
    }

    #[test]
    fn history_has_reasoning_detects_client_thinking() {
        use crate::kiro_types::conversation::{
            AssistantMessage, ConversationState, HistoryAssistantMessage, HistoryUserMessage,
            Message, ReasoningContent, ReasoningText,
        };
        let mut req = KiroRequest {
            conversation_state: ConversationState::new("conv-sig"),
            profile_arn: None,
            additional_model_request_fields: None,
            agent_mode: None,
            system_prompt: None,
        };
        assert!(!history_has_reasoning(&req, false), "空历史");
        req.conversation_state
            .history
            .push(Message::User(HistoryUserMessage::new(
                "问",
                "claude-opus-4.8",
            )));
        req.conversation_state
            .history
            .push(Message::Assistant(HistoryAssistantMessage::new("纯文本")));
        assert!(!history_has_reasoning(&req, false), "无思考的历史");
        let with_reasoning =
            AssistantMessage::new("答").with_reasoning_content(ReasoningContent::ReasoningText {
                reasoning_text: ReasoningText {
                    text: "推".into(),
                    signature: "sig".into(),
                },
            });
        req.conversation_state
            .history
            .push(Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: with_reasoning,
            }));
        assert!(history_has_reasoning(&req, false), "带思考的历史");
        assert!(
            history_has_reasoning(&req, true),
            "新协议:文本与签名都非空,会发出去"
        );
        // 新协议会丢掉空签名的思考:这时历史等于没带思考,不能算伪造签名。
        let empty_sig =
            AssistantMessage::new("答").with_reasoning_content(ReasoningContent::ReasoningText {
                reasoning_text: ReasoningText {
                    text: "推".into(),
                    signature: String::new(),
                },
            });
        req.conversation_state.history.pop();
        req.conversation_state
            .history
            .push(Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: empty_sig,
            }));
        assert!(
            history_has_reasoning(&req, false),
            "老协议照发 reasoningContent"
        );
        assert!(!history_has_reasoning(&req, true), "新协议不发空签名的思考");
    }

    /// 12-06 用户定:验签失败不再剥离重试,直接报伪造签名错误(不换号、不惩罚账号)。
    #[test]
    fn signature_invalid_becomes_non_switching_error() {
        let legacy = r#"{"message":"Invalid signature","reason":"THINKING_SIGNATURE_INVALID"}"#;
        let responses = r#"{"error":{"code":"thinking_signature_invalid","message":"bad"}}"#;
        for body in [legacy, responses] {
            let e = signature_rejection(400, body, true).expect("应判为伪造签名");
            assert_eq!(e.kind, UpstreamErrorKind::SignatureInvalid, "{body}");
            assert!(!e.kind.worth_switching_account(), "不换号");
            assert!(e.kind.spares_account_health(), "不惩罚账号");
            assert!(
                e.client_message().contains("签名"),
                "{}",
                e.client_message()
            );
        }
        assert!(
            signature_rejection(400, legacy, false).is_none(),
            "历史没带思考:走普通分类"
        );
        assert!(
            signature_rejection(500, legacy, true).is_none(),
            "非 400 不算"
        );
        assert!(signature_rejection(400, "Improperly formed request.", true).is_none());
    }

    #[test]
    fn signature_suppressed_when_emit_disabled_no_upstream_sig() {
        // emit_signature=false 且上游无签名:不合成、不发 signature_delta,仍闭合块。
        let mut t = BlockTracker::new("claude-opus-4-6".to_string(), false);
        t.set_emit_signature(false);
        t.on_reasoning("reasoning text here", None);
        let close = t.close_reasoning_if_open();
        assert!(
            !close
                .iter()
                .any(|e| e.data["delta"]["type"] == "signature_delta"),
            "关签名且无上游签名时也不应合成/发 signature_delta"
        );
        assert!(
            close.iter().any(|e| e.data["type"] == "content_block_stop"),
            "thinking 块仍须正常闭合(content_block_stop)"
        );
    }

    #[test]
    fn signature_emitted_by_default_when_enabled() {
        // 默认 emit_signature=true:行为与改动前一致,仍发 signature_delta(回归保护)。
        let mut t = BlockTracker::new("claude-opus-4-6".to_string(), false);
        t.on_reasoning("reasoning text here", None);
        let close = t.close_reasoning_if_open();
        assert!(
            close
                .iter()
                .any(|e| e.data["delta"]["type"] == "signature_delta"),
            "默认应发 signature_delta(保留现状)"
        );
    }

    #[test]
    fn late_reasoning_after_text_is_dropped() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        t.on_text("正文先到");
        let late = t.on_reasoning("迟到的推理", None);
        assert!(late.is_empty(), "text 已开后迟到的 reasoning 应被丢弃");
    }

    #[test]
    fn output_accumulates_text_and_reasoning() {
        // output 应同时计 thinking(reasoning)与正文。
        use crate::text_tokens::Tokenizer;
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        assert!(t.output.is_empty());
        t.on_reasoning("some reasoning text", None);
        let after_reasoning = t.output.tokens(Tokenizer::Current);
        assert!(after_reasoning > 0, "reasoning 文本应计入 output");
        t.on_text("the actual answer");
        assert!(
            t.output.tokens(Tokenizer::Current) > after_reasoning,
            "正文应在 reasoning 基础上继续累加 output"
        );
    }

    #[test]
    fn empty_text_does_not_add_output() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        t.on_text("");
        assert!(t.output.is_empty(), "空正文不应增加 output");
    }

    // ---- ①B tool_use 响应路径 ----

    #[test]
    fn tool_use_after_reasoning_closes_thinking_first() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let mut all = Vec::new();
        all.extend(t.on_reasoning("思考", None));
        all.extend(t.on_tool_use("get_weather", "tooluse_1", r#"{"city":"sf"}"#, true));
        let seq = tags(&all);
        assert_eq!(
            seq,
            vec![
                "content_block_start:thinking",
                "content_block_delta:thinking_delta",
                "content_block_delta:signature_delta",
                "content_block_stop",
                "content_block_start:tool_use",
                "content_block_delta:input_json_delta",
                "content_block_stop",
            ],
            "reasoning 后直接 tool_use 应先闭 thinking 块"
        );
        assert!(t.has_tool_use);
    }

    #[test]
    fn tool_use_block_carries_id_name_and_empty_input() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let evs = t.on_tool_use("get_weather", "tooluse_1", "", false);
        let start = evs
            .iter()
            .find(|e| e.event == "content_block_start")
            .unwrap();
        assert_eq!(start.data["content_block"]["type"], "tool_use");
        assert_eq!(start.data["content_block"]["id"], "tooluse_1");
        assert_eq!(start.data["content_block"]["name"], "get_weather");
        assert_eq!(start.data["content_block"]["input"], serde_json::json!({}));
        assert_eq!(evs.len(), 1, "空 input 且未 stop 时只应有 start");
    }

    fn repair_tracker(tool: &str, field: &str) -> BlockTracker {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let mut fields = HashSet::new();
        fields.insert(field.to_string());
        let mut map = HashMap::new();
        map.insert(tool.to_string(), fields);
        t.set_tool_repair_fields(map);
        t
    }

    #[test]
    fn tool_input_repair_unwraps_double_encoded_questions() {
        // 复刻线上 bug:questions 被模型双重编码成 JSON 字符串。
        let mut t = repair_tracker("AskUserQuestion", "questions");
        let evs = t.on_tool_use(
            "AskUserQuestion",
            "tq",
            r#"{"questions":"[{\"header\":\"H\"}]"}"#,
            true,
        );
        let delta = evs
            .iter()
            .find(|e| e.event == "content_block_delta")
            .expect("应有 input_json_delta");
        let pj = delta.data["delta"]["partial_json"].as_str().unwrap();
        let v: serde_json::Value = serde_json::from_str(pj).unwrap();
        assert!(v["questions"].is_array(), "questions 应被解包成数组: {pj}");
        assert_eq!(v["questions"][0]["header"], "H");
        assert!(evs.iter().any(|e| e.event == "content_block_stop"));
    }

    #[test]
    fn tool_input_repair_across_fragmented_frames() {
        // 分帧:首帧带 name 无 stop,中间续 input,末帧 stop=true;缓冲路径只在 stop 发一次 delta。
        let mut t = repair_tracker("AskUserQuestion", "questions");
        let mut all = Vec::new();
        all.extend(t.on_tool_use("AskUserQuestion", "t1", r#"{"questions":"[{\"hea"#, false));
        all.extend(t.on_tool_use("AskUserQuestion", "t1", r#"der\":\"H\"}]"}"#, false));
        all.extend(t.on_tool_use("AskUserQuestion", "t1", "", true));
        let deltas: Vec<_> = all
            .iter()
            .filter(|e| e.event == "content_block_delta")
            .collect();
        assert_eq!(deltas.len(), 1, "缓冲路径应只在 stop 时发一次 delta");
        let pj = deltas[0].data["delta"]["partial_json"].as_str().unwrap();
        let v: serde_json::Value = serde_json::from_str(pj).unwrap();
        assert!(v["questions"].is_array());
        assert_eq!(v["questions"][0]["header"], "H");
    }

    #[test]
    fn non_repair_tool_streams_verbatim() {
        // 未注册 repair 字段的工具 → 逐帧透传,partial_json 原样。
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let raw = r#"{"command":"ls"}"#;
        let evs = t.on_tool_use("Bash", "b1", raw, true);
        let delta = evs
            .iter()
            .find(|e| e.event == "content_block_delta")
            .unwrap();
        assert_eq!(
            delta.data["delta"]["partial_json"].as_str().unwrap(),
            raw,
            "透传路径应逐字保留 partial_json"
        );
    }

    #[test]
    fn tool_input_repair_flushes_on_finish_without_stop() {
        // 边界:缓冲工具未收到 stop,流结束 finish() 收尾应冲洗(修复后)再关块。
        let mut t = repair_tracker("AskUserQuestion", "questions");
        let mut all = Vec::new();
        all.extend(t.on_tool_use(
            "AskUserQuestion",
            "t1",
            r#"{"questions":"[{\"header\":\"H\"}]"}"#,
            false,
        ));
        all.extend(t.finish());
        let delta = all
            .iter()
            .find(|e| {
                e.event == "content_block_delta" && e.data["delta"]["type"] == "input_json_delta"
            })
            .expect("finish 应冲洗缓冲的 tool input");
        let pj = delta.data["delta"]["partial_json"].as_str().unwrap();
        let v: serde_json::Value = serde_json::from_str(pj).unwrap();
        assert!(v["questions"].is_array());
        assert!(all.iter().any(|e| e.event == "content_block_stop"));
    }

    #[test]
    fn tool_use_closes_open_text_block_first() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let mut all = Vec::new();
        all.extend(t.on_text("先有正文"));
        all.extend(t.on_tool_use("f", "t1", "{}", true));
        let seq = tags(&all);
        assert_eq!(
            seq,
            vec![
                "content_block_start:text",
                "content_block_delta:text_delta",
                "content_block_stop",
                "content_block_start:tool_use",
                "content_block_delta:input_json_delta",
                "content_block_stop",
            ],
            "开新 tool_use 块前必须先关开着的 text 块"
        );
        let tool_start = all
            .iter()
            .find(|e| {
                e.event == "content_block_start" && e.data["content_block"]["type"] == "tool_use"
            })
            .unwrap();
        assert_eq!(tool_start.data["index"], 1);
    }

    #[test]
    fn tool_use_incremental_frames_share_one_block() {
        // 同一 toolUseId 增量多帧:仅一次 start,多次 input_json_delta,stop=true 才 stop。
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let mut all = Vec::new();
        all.extend(t.on_tool_use("f", "t1", r#"{"a":"#, false));
        all.extend(t.on_tool_use("f", "t1", "1}", true));
        let starts = all
            .iter()
            .filter(|e| e.event == "content_block_start")
            .count();
        let deltas = all
            .iter()
            .filter(|e| tag(e) == "content_block_delta:input_json_delta")
            .count();
        let stops = all
            .iter()
            .filter(|e| e.event == "content_block_stop")
            .count();
        assert_eq!((starts, deltas, stops), (1, 2, 1));
        let parts: Vec<&str> = all
            .iter()
            .filter(|e| tag(e) == "content_block_delta:input_json_delta")
            .map(|e| e.data["delta"]["partial_json"].as_str().unwrap())
            .collect();
        assert_eq!(parts.join(""), r#"{"a":1}"#, "partial_json 应原样增量透传");
    }

    #[test]
    fn tool_use_input_counts_into_output_tokens() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        t.on_tool_use("f", "t1", "12345678", true); // 8 × 0.39 = 3.12 → 3
        assert_eq!(t.output.tokens(crate::text_tokens::Tokenizer::Current), 3);
    }

    #[test]
    fn unstopped_tool_block_is_closed_at_finish() {
        // tool_use 没收到 stop=true 就流结束 → finish() 必须补 content_block_stop,
        // 否则 message_delta 前留半开块,违反 SSE 时序。
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let mut all = Vec::new();
        all.extend(t.on_tool_use("f", "t1", "{}", false)); // stop=false
        all.extend(t.finish());
        let stops = all
            .iter()
            .filter(|e| e.event == "content_block_stop")
            .count();
        let starts = all
            .iter()
            .filter(|e| e.event == "content_block_start")
            .count();
        assert_eq!(starts, 1, "应只有一个 tool_use start");
        assert_eq!(stops, 1, "finish 必须关闭未 stop 的 tool_use 块");
        assert_eq!(all.last().unwrap().event, "content_block_stop");
    }

    #[test]
    fn two_concurrent_tools_do_not_interleave() {
        // t1(stop=false) 后 t2(stop=false):开 t2 前必须先关 t1,块不可交错。
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let mut all = Vec::new();
        all.extend(t.on_tool_use("f1", "t1", "{}", false));
        all.extend(t.on_tool_use("f2", "t2", "{}", false));
        let seq = tags(&all);
        // 期望:t1 start, t1 delta, t1 stop(因 t2 到来被迫关闭), t2 start, t2 delta
        assert_eq!(
            seq,
            vec![
                "content_block_start:tool_use",
                "content_block_delta:input_json_delta",
                "content_block_stop",
                "content_block_start:tool_use",
                "content_block_delta:input_json_delta",
            ],
            "并发工具帧不得交错:开 t2 前必须 stop t1"
        );
        // t1 与 t2 用不同块索引
        let starts: Vec<i64> = all
            .iter()
            .filter(|e| e.event == "content_block_start")
            .map(|e| e.data["index"].as_i64().unwrap())
            .collect();
        assert_eq!(starts, vec![0, 1]);
    }

    #[test]
    fn stopped_tool_id_ignores_later_frames() {
        // 同一 toolUseId 在 stop 后再来帧 → 忽略,不向已关闭块再发 delta/stop。
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let mut first = t.on_tool_use("f", "t1", "{}", true);
        let stops_first = first
            .iter()
            .filter(|e| e.event == "content_block_stop")
            .count();
        assert_eq!(stops_first, 1);
        first.clear();
        let late = t.on_tool_use("f", "t1", "more", true);
        assert!(
            late.is_empty(),
            "已 stop 的 tool id 再来帧应被忽略,得到: {:?}",
            tags(&late)
        );
    }

    #[test]
    fn new_tool_missing_name_is_dropped() {
        // 新 tool id 首帧缺 name(agentic 客户端按名路由)→ 丢弃畸形帧,不产出空名块。
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let evs = t.on_tool_use("", "t1", "{}", true);
        assert!(evs.is_empty(), "缺 name 的新 tool 帧应被丢弃");
        assert!(!t.has_tool_use, "丢弃的 tool 不应置 has_tool_use");
        assert!(!t.produced_any_content());
    }

    #[test]
    fn late_reasoning_after_text_then_tool_is_dropped() {
        // 回归:tool 关闭 text 后 text_index 置 None;迟到 native reasoning 不得借此重开
        // thinking 块(违反 thinking 在前)。drop-guard 必须用单调的 text_opened/has_tool_use。
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        t.on_text("正文");
        t.on_tool_use("f", "t1", "{}", true); // 关闭 text(text_index→None)+ 输出并 stop tool
        let late = t.on_reasoning("迟到思考", None);
        assert!(
            late.is_empty(),
            "text/tool 之后迟到的 reasoning 应丢弃,不得重开 thinking 块: {:?}",
            tags(&late)
        );
    }

    #[test]
    fn interleaved_tool_frames_stay_valid_sse_but_truncate() {
        // Kiro 实际按 stop 分隔顺序流式工具。若上游异常交错 t1→t2→t1,我方保证 SSE 合法
        // (开 t2 前强关 t1),代价=被强关的 t1 续帧丢弃(JSON 截断)。锁定此取舍。
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let mut all = Vec::new();
        all.extend(t.on_tool_use("f1", "t1", "{\"a\":", false));
        all.extend(t.on_tool_use("f2", "t2", "{}", false)); // 强关 t1
        let late = t.on_tool_use("f1", "t1", "1}", true); // t1 已被强关 → 忽略
        assert!(late.is_empty(), "被强关的 t1 续帧应忽略,保持 SSE 合法");
        let seq = tags(&all);
        assert_eq!(
            seq,
            vec![
                "content_block_start:tool_use", // t1
                "content_block_delta:input_json_delta",
                "content_block_stop",           // t1 因 t2 到来被强关
                "content_block_start:tool_use", // t2
                "content_block_delta:input_json_delta",
            ],
            "交错工具帧不得产生交错块"
        );
    }

    #[test]
    fn inline_thinking_end_tag_before_tool_no_tag_leak() {
        // M-1:</thinking> 无 \n\n 收尾即遇 tool_use,flush 必须识别结束标签,
        // 不能把 </thinking> 当 thinking 内容泄漏。
        let mut t = BlockTracker::new("claude-sonnet-4-5".to_string(), true);
        let mut all = Vec::new();
        all.extend(t.on_text("<thinking>\nabc</thinking>"));
        all.extend(t.on_tool_use("f", "t1", "{}", true));
        let thinking: String = all
            .iter()
            .filter(|e| tag(e) == "content_block_delta:thinking_delta")
            .map(|e| e.data["delta"]["thinking"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            thinking, "abc",
            "thinking 内容不应含泄漏的 </thinking> 标签"
        );
        let seq = tags(&all);
        let th = seq.iter().position(|s| s == "content_block_start:thinking");
        let tl = seq.iter().position(|s| s == "content_block_start:tool_use");
        assert!(
            th.is_some() && tl.is_some() && th < tl,
            "thinking 块应在 tool 块前: {seq:?}"
        );
    }

    #[test]
    fn inline_pending_text_flushed_before_tool_use() {
        // 非 Opus + thinking:inline 解析器缓冲的正文必须在 tool_use 块之前吐出,
        // 不能等到 finish() 才补在 tool_use 之后(块顺序倒置)。
        let mut t = BlockTracker::new("claude-sonnet-4-5".to_string(), true);
        let mut all = Vec::new();
        all.extend(t.on_text("答案")); // 短于 <thinking> 窗口 → 全缓冲,无事件
        assert!(all.is_empty(), "短正文应被 inline 解析器缓冲");
        all.extend(t.on_tool_use("f", "t1", "{}", true));
        let seq = tags(&all);
        let text_start = seq.iter().position(|s| s == "content_block_start:text");
        let tool_start = seq.iter().position(|s| s == "content_block_start:tool_use");
        assert!(
            text_start.is_some() && tool_start.is_some() && text_start < tool_start,
            "缓冲正文应在 tool_use 块前: {seq:?}"
        );
    }

    // ---- ⑤D 空响应判定 ----

    #[test]
    fn produced_any_content_false_for_untouched_tracker() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        let _ = t.finish();
        assert!(!t.produced_any_content());
    }

    #[test]
    fn produced_any_content_true_after_tool_use_only() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), false);
        t.on_tool_use("f", "t1", "", false);
        assert!(t.produced_any_content());
    }

    // ---- E thinking-only → max_tokens 兜底 ----

    #[test]
    fn thinking_only_stream_appends_space_text_and_forces_max_tokens() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), true);
        let mut all = Vec::new();
        all.extend(t.on_reasoning("只想不说", None));
        all.extend(t.finish());
        assert!(
            t.thinking_only_max_tokens,
            "纯 thinking 流应强制 max_tokens"
        );
        let seq = tags(&all);
        assert_eq!(
            seq,
            vec![
                "content_block_start:thinking",
                "content_block_delta:thinking_delta",
                "content_block_delta:signature_delta",
                "content_block_stop",
                "content_block_start:text",
                "content_block_delta:text_delta",
                "content_block_stop",
            ],
            "thinking-only 应补一个完整的空格 text 块"
        );
        let text_delta = all
            .iter()
            .find(|e| tag(e) == "content_block_delta:text_delta")
            .unwrap();
        assert_eq!(text_delta.data["delta"]["text"], " ");
    }

    #[test]
    fn text_present_does_not_force_max_tokens() {
        let mut t = BlockTracker::new("claude-opus-4-8".to_string(), true);
        t.on_reasoning("思考", None);
        t.on_text("回答");
        let _ = t.finish();
        assert!(!t.thinking_only_max_tokens);
    }

    // ---- 流级测试:eventstream 字节流 → SSE 全链 ----

    /// 构造一个 CRC 正确的 AWS eventstream 帧(string 类型 header)。
    fn es_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
        use crate::parser::crc::crc32;
        let mut headers_raw = Vec::new();
        for (name, val) in headers {
            headers_raw.push(name.len() as u8);
            headers_raw.extend_from_slice(name.as_bytes());
            headers_raw.push(7u8); // String
            headers_raw.extend_from_slice(&(val.len() as u16).to_be_bytes());
            headers_raw.extend_from_slice(val.as_bytes());
        }
        let header_len = headers_raw.len() as u32;
        let total_len = (12 + headers_raw.len() + payload.len() + 4) as u32;
        let mut prelude8 = Vec::new();
        prelude8.extend_from_slice(&total_len.to_be_bytes());
        prelude8.extend_from_slice(&header_len.to_be_bytes());
        let prelude_crc = crc32(&prelude8);
        let mut msg = Vec::new();
        msg.extend_from_slice(&prelude8);
        msg.extend_from_slice(&prelude_crc.to_be_bytes());
        msg.extend_from_slice(&headers_raw);
        msg.extend_from_slice(payload);
        let msg_crc = crc32(&msg);
        msg.extend_from_slice(&msg_crc.to_be_bytes());
        msg
    }

    /// 把若干帧字节作为上游流跑完整 async_stream_like,收集所有产物。
    async fn run_stream(
        frames: Vec<Vec<u8>>,
        thinking: bool,
    ) -> Vec<Result<StreamItem, UpstreamError>> {
        run_stream_with_policy(frames, thinking, CachePolicy::default()).await
    }

    async fn run_stream_with_policy(
        frames: Vec<Vec<u8>>,
        thinking: bool,
        policy: CachePolicy,
    ) -> Vec<Result<StreamItem, UpstreamError>> {
        let chunks: Vec<Result<bytes::Bytes, reqwest::Error>> = frames
            .into_iter()
            .map(|f| Ok(bytes::Bytes::from(f)))
            .collect();
        let byte_stream = futures::stream::iter(chunks);
        let s = async_stream_like(
            crate::stream::aws_events(byte_stream),
            "claude-opus-4-8".to_string(),
            thinking,
            BillingCtx {
                cache_profile: None,
                cache_managed: false,
                sim: SimResult {
                    cache_read_tokens: 0,
                    total_tokens: 100,
                },
                policy,
                kiro_model: "claude-opus-4.8".into(),
                enterprise: false,
            },
            HashMap::new(),
            HashMap::new(),
        );
        futures::StreamExt::collect::<Vec<_>>(s).await
    }

    /// 把一段 `/v1/responses` SSE 原文(按 17 字节切块)跑完整条状态机。
    async fn run_responses_stream(raw: &str) -> Vec<Result<StreamItem, UpstreamError>> {
        let chunks: Vec<Result<bytes::Bytes, reqwest::Error>> = raw
            .as_bytes()
            .chunks(17)
            .map(|c| Ok(bytes::Bytes::copy_from_slice(c)))
            .collect();
        let s = async_stream_like(
            crate::stream::responses_events(futures::stream::iter(chunks)),
            "claude-opus-5-5".to_string(),
            false,
            BillingCtx {
                cache_profile: None,
                cache_managed: false,
                sim: SimResult {
                    cache_read_tokens: 0,
                    total_tokens: 100,
                },
                policy: CachePolicy::default(),
                kiro_model: "claude-opus-5.5".into(),
                enterprise: false,
            },
            HashMap::new(),
            HashMap::new(),
        );
        futures::StreamExt::collect::<Vec<_>>(s).await
    }

    #[tokio::test]
    async fn responses_max_output_tokens只产生max_tokens收尾() {
        let items = run_responses_stream(concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
            "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n",
        ))
        .await;
        let delta = items.iter().find_map(|item| match item {
            Ok(StreamItem::Sse(event)) if event.event == "message_delta" => Some(event),
            _ => None,
        });
        assert_eq!(delta.unwrap().data["delta"]["stop_reason"], "max_tokens");
        assert!(items.iter().all(Result::is_ok));
    }

    /// 2026-11-24:`kiro:keep_alive` 不再当噪声丢掉,而是变成 `UpstreamKeepAlive` 告诉 worker
    /// 上游还活着;它不产生任何客户端可见的 SSE,也不影响正文/收尾。
    #[tokio::test]
    async fn responses_keep_alive_becomes_upstream_keepalive_signal_only() {
        let items = run_responses_stream(concat!(
            "data: {\"type\":\"response.created\"}\n\n",
            "data: {\"type\":\"kiro:keep_alive\"}\n\n",
            "data: {\"type\":\"kiro:keep_alive\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"OK\"}\n\n",
            "data: {\"type\":\"kiro:keep_alive\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{}}}\n\n",
        ))
        .await;
        assert!(items.iter().all(Result::is_ok), "{items:?}");
        let kas = items
            .iter()
            .filter(|i| matches!(i, Ok(StreamItem::UpstreamKeepAlive)))
            .count();
        assert_eq!(kas, 3, "每个上游保活都要报给 worker");
        let evs = sse_events(&items);
        let text: String = evs
            .iter()
            .filter(|e| e.event == "content_block_delta")
            .filter_map(|e| e.data["delta"]["text"].as_str())
            .collect();
        assert_eq!(text, "OK", "保活不能混进正文");
        assert!(evs.iter().any(|e| e.event == "message_stop"));
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, Ok(StreamItem::UpstreamCut)))
        );
    }

    /// 只收过保活就 EOF:保活不算「见过上游真实数据」,不能被误报成静默掐流。
    #[tokio::test]
    async fn responses_keep_alive_only_then_eof_is_not_upstream_cut() {
        let items = run_responses_stream(concat!(
            "data: {\"type\":\"kiro:keep_alive\"}\n\n",
            "data: {\"type\":\"kiro:keep_alive\"}\n\n",
        ))
        .await;
        assert!(
            items
                .iter()
                .any(|i| matches!(i, Ok(StreamItem::UpstreamKeepAlive)))
        );
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, Ok(StreamItem::UpstreamCut))),
            "{items:?}"
        );
    }

    #[tokio::test]
    async fn responses_text_turn_reaches_anthropic_finale_with_credits() {
        let items = run_responses_stream(concat!(
            "data: {\"type\":\"response.created\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"KIRO_\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"OK\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"kiro:credits\":{\"value\":0.25,\"unit\":\"credit\"},\"kiro:context_usage_percentage\":2.5}}}\n\n",
        ))
        .await;
        assert!(items.iter().all(Result::is_ok), "{items:?}");
        let evs = sse_events(&items);
        let text: String = evs
            .iter()
            .filter(|e| e.event == "content_block_delta")
            .filter_map(|e| e.data["delta"]["text"].as_str())
            .collect();
        assert_eq!(text, "KIRO_OK");
        let delta = evs.iter().find(|e| e.event == "message_delta").unwrap();
        assert_eq!(delta.data["delta"]["stop_reason"], "end_turn");
        let usage = items.iter().find_map(|i| match i {
            Ok(StreamItem::Usage(u)) => Some(u),
            _ => None,
        });
        assert_eq!(usage.unwrap().metering_credit, 0.25);
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, Ok(StreamItem::UpstreamCut)))
        );
    }

    #[tokio::test]
    async fn responses_function_call_reaches_tool_use_finale() {
        let items = run_responses_stream(concat!(
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"call_id\":\"call1\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\\\"path\\\":\"}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"\\\"a.rs\\\"}\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"call1\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\",\"status\":\"completed\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        ))
        .await;
        assert!(items.iter().all(Result::is_ok), "{items:?}");
        let evs = sse_events(&items);
        assert!(evs.iter().any(|e| e.event == "content_block_start"
            && e.data["content_block"]["type"] == "tool_use"
            && e.data["content_block"]["name"] == "read_file"));
        let args: String = evs
            .iter()
            .filter(|e| e.event == "content_block_delta")
            .filter_map(|e| e.data["delta"]["partial_json"].as_str())
            .collect();
        assert_eq!(args, "{\"path\":\"a.rs\"}");
        let delta = evs.iter().find(|e| e.event == "message_delta").unwrap();
        assert_eq!(delta.data["delta"]["stop_reason"], "tool_use");
    }

    #[tokio::test]
    async fn responses_content_filter_without_answer_is_content_filtered_error() {
        let items = run_responses_stream(
            "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"content_filter\"}}}\n\n",
        )
        .await;
        let err = items
            .iter()
            .find_map(|i| i.as_ref().err())
            .expect("应以拒答错误结束");
        assert_eq!(err.kind, UpstreamErrorKind::ContentFiltered);
    }

    #[tokio::test]
    async fn responses_mid_stream_error_is_classified_not_generic() {
        let items = run_responses_stream(concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"type\":\"insufficient_quota\",\"code\":\"credit_balance_exhausted\",\"message\":\"empty\"}}}\n\n",
        ))
        .await;
        let err = items.iter().find_map(|i| i.as_ref().err()).unwrap();
        assert_eq!(err.kind, UpstreamErrorKind::QuotaExhausted);
    }

    fn sse_events(items: &[Result<StreamItem, UpstreamError>]) -> Vec<SseEvent> {
        items
            .iter()
            .filter_map(|i| match i {
                Ok(StreamItem::Sse(e)) => Some(e.clone()),
                _ => None,
            })
            .collect()
    }

    // ---- 上游分类器拒答(metadataEvent.stopDetails.refusal,2026-09-29 真号实测形态)----

    const REFUSAL_META: &str = r#"{"stopDetails":{"refusal":{"category":"REASONING_EXTRACTION","explanation":"The selected model cannot continue this conversation. Please select a different model, or start a new conversation, or rewind the current conversation to an earlier point and try a different approach."}},"stopReason":"CONTENT_FILTERED"}"#;

    /// 第二个识别入口:限制提示写在拒答说明里(11-29 形态)。要报模型不可用并带限制标志;
    /// 普通拒答(同样零产出)不带标志。
    #[tokio::test]
    async fn 拒答说明形态的模型限制_带限制标志_普通拒答不带() {
        let meta = r#"{"stopDetails":{"refusal":{"category":"CONTENT_FILTERED","explanation":"Your access to this model has been temporarily restricted due to too many content refusals."}},"stopReason":"CONTENT_FILTERED"}"#;
        let frame = |body: &str| {
            es_frame(
                &[(":message-type", "event"), (":event-type", "metadataEvent")],
                body.as_bytes(),
            )
        };
        let items = run_stream(vec![frame(meta)], false).await;
        let err = items.iter().find_map(|i| i.as_ref().err()).expect("应报错");
        assert_eq!(err.kind, UpstreamErrorKind::ModelNotAvailable);
        assert!(err.model_restriction, "号池熔断靠这个标志计数");

        let items = run_stream(vec![frame(REFUSAL_META)], false).await;
        let err = items.iter().find_map(|i| i.as_ref().err()).expect("应报错");
        assert_eq!(err.kind, UpstreamErrorKind::ContentFiltered);
        assert!(!err.model_restriction, "普通拒答不是号被限制");
    }

    #[tokio::test]
    async fn zero_output_refusal_yields_content_filtered_with_full_reason() {
        // 真号实测序列:只有 metadataEvent(拒答)+ contextUsageEvent,零正文。
        let f1 = es_frame(
            &[(":message-type", "event"), (":event-type", "metadataEvent")],
            REFUSAL_META.as_bytes(),
        );
        let f2 = es_frame(
            &[
                (":message-type", "event"),
                (":event-type", "contextUsageEvent"),
            ],
            br#"{"contextUsagePercentage":7.18}"#,
        );
        let items = run_stream(vec![f1, f2], false).await;
        let err = items
            .iter()
            .find_map(|i| i.as_ref().err())
            .expect("应有终态 Err");
        assert_eq!(
            err.kind,
            UpstreamErrorKind::ContentFiltered,
            "不能再落回笼统的 EmptyResponse"
        );
        let msg = err.client_message();
        assert!(msg.contains("REASONING_EXTRACTION"), "{msg}");
        assert!(
            msg.contains("The selected model cannot continue this conversation."),
            "{msg}"
        );
        let evs = sse_events(&items);
        assert!(
            !evs.iter()
                .any(|e| e.event == "message_delta" || e.event == "message_stop")
        );
        assert!(!items.iter().any(|i| matches!(i, Ok(StreamItem::Usage(_)))));
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, Ok(StreamItem::UpstreamCut))),
            "拒答有终止帧,不算掐流"
        );
    }

    const RESTRICTED_TEXT: &str = "Your access to this model is restricted. You can continue using other available models. Contact support if you believe this is a mistake.";

    #[tokio::test]
    async fn 正文形态的号被限制提示_不下发_报模型不可用() {
        // 12-03 实测形态:提示作为正文分片流下来,随后 metadataEvent 带 CONTENT_FILTERED。
        for with_refusal_meta in [false, true] {
            let mut frames = vec![
                es_frame(
                    &[
                        (":message-type", "event"),
                        (":event-type", "assistantResponseEvent"),
                    ],
                    br#"{"content":"Your access to this model"}"#,
                ),
                es_frame(
                    &[
                        (":message-type", "event"),
                        (":event-type", "assistantResponseEvent"),
                    ],
                    format!(
                        r#"{{"content":"{}"}}"#,
                        &RESTRICTED_TEXT["Your access to this model".len()..]
                    )
                    .as_bytes(),
                ),
            ];
            if with_refusal_meta {
                frames.push(es_frame(
                    &[(":message-type", "event"), (":event-type", "metadataEvent")],
                    br#"{"stopReason":"CONTENT_FILTERED"}"#,
                ));
            }
            let items = run_stream(frames, false).await;
            let err = items.iter().find_map(|i| i.as_ref().err()).expect("应报错");
            assert_eq!(
                err.kind,
                UpstreamErrorKind::ModelNotAvailable,
                "meta={with_refusal_meta}"
            );
            assert!(
                err.model_restriction,
                "要带「号被限制」标志,号池熔断靠它计数"
            );
            let evs = sse_events(&items);
            assert!(
                !evs.iter()
                    .any(|e| e.event == "content_block_delta" || e.event == "content_block_start"),
                "提示原文不能下发给客户: {evs:?}"
            );
            assert!(
                !items.iter().any(|i| matches!(i, Ok(StreamItem::Usage(_)))),
                "不能计费"
            );
        }
    }

    #[tokio::test]
    async fn 以同一单词开头的正常回答_完整下发() {
        let f1 = es_frame(
            &[
                (":message-type", "event"),
                (":event-type", "assistantResponseEvent"),
            ],
            br#"{"content":"Your"}"#,
        );
        let f2 = es_frame(
            &[
                (":message-type", "event"),
                (":event-type", "assistantResponseEvent"),
            ],
            br#"{"content":" tests pass now."}"#,
        );
        let items = run_stream(vec![f1, f2], false).await;
        assert!(items.iter().all(|i| i.is_ok()));
        let text: String = sse_events(&items)
            .iter()
            .filter(|e| e.event == "content_block_delta")
            .filter_map(|e| e.data["delta"]["text"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(text, "Your tests pass now.");
    }

    fn text_frame(text: &str) -> Vec<u8> {
        es_frame(
            &[
                (":message-type", "event"),
                (":event-type", "assistantResponseEvent"),
            ],
            serde_json::json!({ "content": text })
                .to_string()
                .as_bytes(),
        )
    }

    fn meta_frame(body: &str) -> Vec<u8> {
        es_frame(
            &[(":message-type", "event"), (":event-type", "metadataEvent")],
            body.as_bytes(),
        )
    }

    fn streamed_text(items: &[Result<StreamItem, UpstreamError>]) -> String {
        sse_events(items)
            .iter()
            .filter(|e| e.event == "content_block_delta")
            .filter_map(|e| e.data["delta"]["text"].as_str().map(str::to_owned))
            .collect()
    }

    /// 12-06 用户定「被拒绝一定要报错」:答到一半被拒也报 ContentFiltered,不再正常收尾、不计费。
    #[tokio::test]
    async fn refusal_after_answer_is_an_error_not_a_normal_finish() {
        let items = run_stream(
            vec![text_frame("半截回答"), meta_frame(REFUSAL_META)],
            false,
        )
        .await;
        let err = items
            .iter()
            .find_map(|i| i.as_ref().err())
            .expect("已有正文也要报错");
        assert_eq!(err.kind, UpstreamErrorKind::ContentFiltered);
        assert!(
            err.client_message().contains("REASONING_EXTRACTION"),
            "{}",
            err.client_message()
        );
        let evs = sse_events(&items);
        assert!(
            !evs.iter()
                .any(|e| e.event == "message_delta" || e.event == "message_stop"),
            "不能正常收尾: {evs:?}"
        );
        assert!(
            !items.iter().any(|i| matches!(i, Ok(StreamItem::Usage(_)))),
            "不能计费"
        );
    }

    /// 12-06 实测形态:拒答原话当正文流下来 + 只带 stopReason 的 metadataEvent。原话不下发,
    /// 作为说明出现在错误文案里;推理在前也一样。
    #[tokio::test]
    async fn 正文形态的拒答原话_不下发_报拒答错误() {
        const SENTENCE: &str = "The selected model cannot continue this conversation. Please select a different model, or start a new conversation, or rewind the current conversation to an earlier point and try a different approach.";
        for reasoning_first in [false, true] {
            let mut frames = Vec::new();
            if reasoning_first {
                frames.push(es_frame(
                    &[
                        (":message-type", "event"),
                        (":event-type", "reasoningContentEvent"),
                    ],
                    "{\"text\":\"想一想\"}".as_bytes(),
                ));
            }
            frames.push(text_frame("The selected model"));
            frames.push(text_frame(&SENTENCE["The selected model".len()..]));
            frames.push(meta_frame(r#"{"stopReason":"CONTENT_FILTERED"}"#));
            let items = run_stream(frames, false).await;
            let err = items
                .iter()
                .find_map(|i| i.as_ref().err())
                .unwrap_or_else(|| panic!("reasoning_first={reasoning_first}: 应报错"));
            assert_eq!(
                err.kind,
                UpstreamErrorKind::ContentFiltered,
                "reasoning_first={reasoning_first}"
            );
            assert!(!err.model_restriction);
            assert!(
                err.client_message().contains(SENTENCE),
                "原话要进错误文案: {}",
                err.client_message()
            );
            assert_eq!(
                streamed_text(&items),
                "",
                "reasoning_first={reasoning_first}: 原话不能当正文下发"
            );
            assert!(
                !items.iter().any(|i| matches!(i, Ok(StreamItem::Usage(_)))),
                "不能计费"
            );
        }
    }

    fn exception_frame() -> Vec<u8> {
        es_frame(
            &[
                (":message-type", "exception"),
                (":exception-type", "InternalServerException"),
            ],
            br#"{"message":"boom"}"#,
        )
    }

    /// 审查阻断项:拒答信号之后流又出错,仍按拒答报错(会话拦截 / 号级冷却靠 ContentFiltered 记账)。
    #[tokio::test]
    async fn 拒答信号之后流出错_仍报拒答() {
        let items = run_stream(
            vec![
                text_frame("The selected model cannot continue this conversation."),
                meta_frame(r#"{"stopReason":"CONTENT_FILTERED"}"#),
                exception_frame(),
            ],
            false,
        )
        .await;
        let errs: Vec<_> = items.iter().filter_map(|i| i.as_ref().err()).collect();
        assert_eq!(errs.len(), 1, "只报一个错: {errs:?}");
        assert_eq!(errs[0].kind, UpstreamErrorKind::ContentFiltered);
        assert_eq!(streamed_text(&items), "");
    }

    /// 审查应修项:扣住的开头文字遇到流错误要先交出来,不能吞掉。
    #[tokio::test]
    async fn 扣住开头时流出错_先交出文字再报错() {
        let items = run_stream(vec![text_frame("The"), exception_frame()], false).await;
        assert_eq!(streamed_text(&items), "The");
        let err = items.iter().find_map(|i| i.as_ref().err()).expect("应报错");
        assert_eq!(err.kind, UpstreamErrorKind::ServerError);
        let first_err = items.iter().position(|i| i.is_err()).unwrap();
        let last_text = items
            .iter()
            .rposition(|i| matches!(i, Ok(StreamItem::Sse(e)) if e.event == "content_block_delta"))
            .unwrap();
        assert!(last_text < first_err, "文字要在错误之前");
    }

    /// 审查二轮阻断项:拒答信号到达时原话只到一部分,也不能下发;之后的迟到内容帧也不下发。
    #[tokio::test]
    async fn 拒答原话只到一部分或拒答后还有内容帧_都不下发() {
        let tool = es_frame(
            &[(":message-type", "event"), (":event-type", "toolUseEvent")],
            br#"{"name":"Bash","toolUseId":"t1","input":"{}","stop":true}"#,
        );
        for tail in [vec![], vec![tool.clone()], vec![text_frame(" more text")]] {
            let mut frames = vec![
                text_frame("The selected model can"),
                meta_frame(r#"{"stopReason":"CONTENT_FILTERED"}"#),
            ];
            frames.extend(tail);
            let items = run_stream(frames, false).await;
            let err = items.iter().find_map(|i| i.as_ref().err()).expect("应报错");
            assert_eq!(err.kind, UpstreamErrorKind::ContentFiltered);
            assert!(
                err.client_message().contains("The selected model can"),
                "{}",
                err.client_message()
            );
            let evs = sse_events(&items);
            assert!(
                !evs.iter()
                    .any(|e| e.event == "content_block_start" || e.event == "content_block_delta"),
                "{evs:?}"
            );
        }
    }

    /// 上游没给 CONTENT_FILTERED 时,同样开头的文字是普通回答,完整下发。
    #[tokio::test]
    async fn 拒答原话样的文字_没有拒答信号_照常下发() {
        let text =
            "The selected model cannot continue this conversation. 这是用户让我复述的一句话。";
        let items = run_stream(
            vec![text_frame(text), meta_frame(r#"{"stopReason":"end_turn"}"#)],
            false,
        )
        .await;
        assert!(items.iter().all(|i| i.is_ok()));
        assert_eq!(streamed_text(&items), text);
    }

    /// 限制提示的第二种说法以正文形态出现 → 模型不可用(带限制标志)。
    #[tokio::test]
    async fn 正文形态的暂时限制说法_报模型不可用() {
        let items = run_stream(
            vec![
                text_frame("Your access to this model has been temporarily restricted due to too many content refusals."),
                meta_frame(r#"{"stopReason":"CONTENT_FILTERED"}"#),
            ],
            false,
        )
        .await;
        let err = items.iter().find_map(|i| i.as_ref().err()).expect("应报错");
        assert_eq!(err.kind, UpstreamErrorKind::ModelNotAvailable);
        assert!(err.model_restriction);
        assert_eq!(streamed_text(&items), "");
    }

    #[tokio::test]
    async fn refusal_after_reasoning_only_still_reports_reason() {
        // 只有推理、没有正文就被拒:推理会计入 output_tokens,thinking-only 兜底还会补空格正文,
        // 两者都不能被当成"已回答" —— 客户需要的是拒答原因(对抗评审 Minimalist#1)。
        for thinking in [false, true] {
            let f1 = es_frame(
                &[
                    (":message-type", "event"),
                    (":event-type", "reasoningContentEvent"),
                ],
                "{\"text\":\"先想一想\"}".as_bytes(),
            );
            let f2 = es_frame(
                &[(":message-type", "event"), (":event-type", "metadataEvent")],
                REFUSAL_META.as_bytes(),
            );
            let items = run_stream(vec![f1, f2], thinking).await;
            let err = items
                .iter()
                .find_map(|i| i.as_ref().err())
                .unwrap_or_else(|| {
                    panic!("thinking={thinking}: 应报 ContentFiltered 而非空的成功回复")
                });
            assert_eq!(
                err.kind,
                UpstreamErrorKind::ContentFiltered,
                "thinking={thinking}"
            );
            assert!(!sse_events(&items).iter().any(|e| e.event == "message_stop"));
        }
    }

    #[test]
    fn parse_refusal_shapes() {
        let v: serde_json::Value = serde_json::from_str(REFUSAL_META).unwrap();
        let r = parse_refusal(&v).expect("完整形态");
        assert_eq!(r.category, "REASONING_EXTRACTION");
        assert!(r.explanation.starts_with("The selected model"));
        // 只有 stopReason 没有详情 → 类别兜底 CONTENT_FILTERED。
        let r = parse_refusal(&serde_json::json!({"stopReason":"CONTENT_FILTERED"})).unwrap();
        assert_eq!(
            r,
            Refusal {
                category: "CONTENT_FILTERED".into(),
                explanation: String::new()
            }
        );
        // 正常收尾帧不是拒答。
        assert!(parse_refusal(&serde_json::json!({"stopReason":"end_turn"})).is_none());
        assert!(parse_refusal(&serde_json::json!({})).is_none());
        assert!(parse_refusal(&serde_json::json!({"stopDetails":{"refusal":null}})).is_none());
    }

    #[test]
    fn model_restriction_wording() {
        assert!(is_model_restriction(
            "由于内容拒绝过多,您对该模型的访问已被暂时限制。"
        ));
        assert!(is_model_restriction(
            "Your access to this model has been temporarily restricted due to too many content refusals."
        ));
        assert!(is_model_restriction("Too many refusals"));
        assert!(is_model_restriction(
            "Your access to this model is restricted. You can continue using other available models."
        ));
        assert!(!is_model_restriction(
            "The selected model cannot continue this conversation."
        ));
        assert!(!is_model_restriction(""));
    }

    #[tokio::test]
    async fn empty_upstream_yields_empty_response_error_without_normal_finale() {
        let items = run_stream(vec![], false).await;
        let evs = sse_events(&items);
        assert!(evs.iter().any(|e| e.event == "message_start"));
        assert!(
            !evs.iter().any(|e| e.event == "message_delta"),
            "空响应不应发 message_delta"
        );
        assert!(
            !evs.iter().any(|e| e.event == "message_stop"),
            "空响应不应发 message_stop"
        );
        assert!(
            !items.iter().any(|i| matches!(i, Ok(StreamItem::Usage(_)))),
            "空响应不应发 Usage"
        );
        let err = items
            .iter()
            .find_map(|i| i.as_ref().err())
            .expect("应有终态 Err");
        assert_eq!(err.kind, UpstreamErrorKind::EmptyResponse);
    }

    #[tokio::test]
    async fn content_length_exceeded_finishes_as_max_tokens_not_error() {
        let f1 = es_frame(
            &[
                (":message-type", "event"),
                (":event-type", "assistantResponseEvent"),
            ],
            br#"{"content":"partial output"}"#,
        );
        // 异常帧:无 :event-type,只有 :message-type=exception + :exception-type。
        let f2 = es_frame(
            &[
                (":message-type", "exception"),
                (":exception-type", "ContentLengthExceededException"),
            ],
            br#"{"message":"Input is too long"}"#,
        );
        let items = run_stream(vec![f1, f2], false).await;
        assert!(
            items.iter().all(|i| i.is_ok()),
            "ContentLengthExceeded 是正常 max_tokens 截断,不应作为流错误 abort"
        );
        let evs = sse_events(&items);
        let delta = evs
            .iter()
            .find(|e| e.event == "message_delta")
            .expect("应正常收尾");
        assert_eq!(delta.data["delta"]["stop_reason"], "max_tokens");
        assert!(evs.iter().any(|e| e.event == "message_stop"));
    }

    #[tokio::test]
    async fn other_exception_still_aborts_as_error() {
        let f = es_frame(
            &[
                (":message-type", "exception"),
                (":exception-type", "InternalServerException"),
            ],
            br#"{"message":"boom"}"#,
        );
        let items = run_stream(vec![f], false).await;
        let err = items
            .iter()
            .find_map(|i| i.as_ref().err())
            .expect("非 ContentLength 异常应 abort");
        assert_eq!(err.kind, UpstreamErrorKind::ServerError);
        let evs = sse_events(&items);
        assert!(!evs.iter().any(|e| e.event == "message_stop"));
    }

    #[tokio::test]
    async fn thinking_only_with_context_exceeded_keeps_context_stop_reason() {
        // 纯 thinking 且 contextUsage 100%:显式 model_context_window_exceeded 优先,
        // thinking-only 兜底不得把它覆盖成 max_tokens(显式 stop_reason 优先契约)。
        let f1 = es_frame(
            &[
                (":message-type", "event"),
                (":event-type", "reasoningContentEvent"),
            ],
            "{\"text\":\"只在思考\"}".as_bytes(),
        );
        let f2 = es_frame(
            &[
                (":message-type", "event"),
                (":event-type", "contextUsageEvent"),
            ],
            br#"{"contextUsagePercentage":100.0}"#,
        );
        let items = run_stream(vec![f1, f2], true).await;
        let evs = sse_events(&items);
        let delta = evs
            .iter()
            .find(|e| e.event == "message_delta")
            .expect("应正常收尾");
        assert_eq!(
            delta.data["delta"]["stop_reason"], "model_context_window_exceeded",
            "context 超限的显式 stop_reason 不应被 thinking-only 兜底覆盖"
        );
    }

    #[tokio::test]
    async fn open_block_then_other_exception_emits_no_normal_finale() {
        // #6 契约锁定:thinking 块开着时遇非 ContentLength 异常 → 终态 Err,
        // 不补 message_delta/message_stop/Usage(clean-error,不把失败流伪装成完整消息)。
        let f1 = es_frame(
            &[
                (":message-type", "event"),
                (":event-type", "reasoningContentEvent"),
            ],
            "{\"text\":\"思考中\"}".as_bytes(),
        );
        let f2 = es_frame(
            &[
                (":message-type", "exception"),
                (":exception-type", "InternalServerException"),
            ],
            br#"{"message":"boom"}"#,
        );
        let items = run_stream(vec![f1, f2], true).await;
        let evs = sse_events(&items);
        assert!(
            !evs.iter().any(|e| e.event == "message_delta"),
            "异常后不应补 message_delta"
        );
        assert!(
            !evs.iter().any(|e| e.event == "message_stop"),
            "异常后不应补 message_stop"
        );
        assert!(
            !items.iter().any(|i| matches!(i, Ok(StreamItem::Usage(_)))),
            "异常后不应补 Usage"
        );
        let err = items
            .iter()
            .find_map(|i| i.as_ref().err())
            .expect("应有终态 Err");
        assert_eq!(err.kind, UpstreamErrorKind::ServerError);
    }

    #[tokio::test]
    async fn tool_use_event_end_to_end_sets_stop_reason_tool_use() {
        let f = es_frame(
            &[(":message-type", "event"), (":event-type", "toolUseEvent")],
            br#"{"name":"get_weather","toolUseId":"t1","input":"{\"city\":\"sf\"}","stop":true}"#,
        );
        let items = run_stream(vec![f], false).await;
        let evs = sse_events(&items);
        assert!(
            evs.iter().any(|e| e.event == "content_block_start"
                && e.data["content_block"]["type"] == "tool_use"),
            "toolUseEvent 应转成 tool_use 块"
        );
        let delta = evs.iter().find(|e| e.event == "message_delta").unwrap();
        assert_eq!(delta.data["delta"]["stop_reason"], "tool_use");
        assert!(items.iter().any(|i| matches!(i, Ok(StreamItem::Usage(_)))));
    }

    // ---- upstream_cut(静默掐流前兆)发射条件 ----

    #[tokio::test]
    async fn silent_cut_after_payload_emits_upstream_cut_once() {
        // 掐流形态:见过真实上游 payload,但无终止事件就 EOF。
        let f = es_frame(
            &[
                (":message-type", "event"),
                (":event-type", "assistantResponseEvent"),
            ],
            r#"{"content":"半截回答"}"#.as_bytes(),
        );
        let items = run_stream(vec![f], false).await;
        let cuts = items
            .iter()
            .filter(|i| matches!(i, Ok(StreamItem::UpstreamCut)))
            .count();
        assert_eq!(cuts, 1, "掐流应恰好上报一次 UpstreamCut");
        // UpstreamCut 在合成收尾之前发出;客户端侧 finale 仍完整(行为不变)。
        let pos_cut = items
            .iter()
            .position(|i| matches!(i, Ok(StreamItem::UpstreamCut)))
            .unwrap();
        let pos_stop = items
            .iter()
            .position(|i| matches!(i, Ok(StreamItem::Sse(e)) if e.event == "message_stop"))
            .expect("掐流后仍合成 message_stop 收尾");
        assert!(pos_cut < pos_stop, "UpstreamCut 必须先于合成收尾");
    }

    #[tokio::test]
    async fn normal_finale_with_metadata_event_emits_no_cut() {
        // 正常收尾:metadataEvent(带 stopReason)是终止信号,不算掐流。
        let f1 = es_frame(
            &[
                (":message-type", "event"),
                (":event-type", "assistantResponseEvent"),
            ],
            r#"{"content":"完整回答"}"#.as_bytes(),
        );
        let f2 = es_frame(
            &[(":message-type", "event"), (":event-type", "metadataEvent")],
            br#"{"stopReason":"end_turn"}"#,
        );
        let items = run_stream(vec![f1, f2], false).await;
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, Ok(StreamItem::UpstreamCut))),
            "有终止事件的正常收尾不得报 UpstreamCut"
        );
        let evs = sse_events(&items);
        assert!(evs.iter().any(|e| e.event == "message_stop"));
    }

    #[tokio::test]
    async fn metering_event_marks_terminal_no_cut() {
        // meteringEvent 是流末尾的原生计费帧:见过 = 上游完整跑完,不算掐流。
        let f1 = es_frame(
            &[
                (":message-type", "event"),
                (":event-type", "assistantResponseEvent"),
            ],
            r#"{"content":"完整回答"}"#.as_bytes(),
        );
        let f2 = es_frame(
            &[(":message-type", "event"), (":event-type", "meteringEvent")],
            br#"{"usage":1.5,"unit":"credit"}"#,
        );
        let items = run_stream(vec![f1, f2], false).await;
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, Ok(StreamItem::UpstreamCut))),
            "meteringEvent 已属终止信号"
        );
    }

    #[tokio::test]
    async fn usage_numbers_flow_from_frames_to_delta_and_usage_item() {
        // contextUsage 给基准(生成之后的上下文,含本轮输出)、meteringEvent 给积分;
        // run_stream 的模拟器全 miss → 按默认保底比例上报。
        let frames = || {
            vec![
                es_frame(
                    &[
                        (":message-type", "event"),
                        (":event-type", "assistantResponseEvent"),
                    ],
                    json!({"content": "你好，hello world"})
                        .to_string()
                        .as_bytes(),
                ),
                es_frame(
                    &[
                        (":message-type", "event"),
                        (":event-type", "contextUsageEvent"),
                    ],
                    br#"{"contextUsagePercentage":10.0}"#,
                ),
                es_frame(
                    &[(":message-type", "event"), (":event-type", "meteringEvent")],
                    br#"{"usage":0.75,"unit":"credit"}"#,
                ),
            ]
        };
        let context = (10.0 * crate::converter::get_context_window_size("claude-opus-4-8") as f64
            / 100.0) as i32;
        // 正文「你好，hello world」:旧口径 (2·2+2)/3 + (12+3)/4 = 2 + 3 = 5;
        // 新口径(opus-4.8 新分词器)2 汉字 ×1.2 + 1 全角逗号 ×1 + 11 ASCII ×0.39 = 7.69 → 8。
        for (io_correction, input, out) in [(false, context, 5), (true, context - 8, 8)] {
            let policy = CachePolicy {
                io_correction,
                ..CachePolicy::default()
            };
            let items = run_stream_with_policy(frames(), false, policy).await;
            let cache = (input as f64 * crate::usage::DEFAULT_CACHE_FLOOR_RATIO).round() as i64;
            let delta = sse_events(&items)
                .into_iter()
                .find(|e| e.event == "message_delta")
                .expect("应有 message_delta");
            let u = &delta.data["usage"];
            assert_eq!(
                u["cache_read_input_tokens"].as_i64(),
                Some(cache),
                "io_correction={io_correction}"
            );
            assert_eq!(
                u["input_tokens"].as_i64(),
                Some(input as i64 - cache),
                "io_correction={io_correction}"
            );
            assert_eq!(
                u["output_tokens"].as_i64(),
                Some(out),
                "io_correction={io_correction}"
            );
            let usage = items
                .iter()
                .find_map(|i| match i {
                    Ok(StreamItem::Usage(u)) => Some(u.clone()),
                    _ => None,
                })
                .expect("应有 Usage");
            assert_eq!(usage.input_tokens, input as u64, "落库口径记总量");
            assert_eq!(usage.cache_read_tokens, cache as u64);
            assert_eq!(usage.metering_credit, 0.75);
        }
    }

    #[tokio::test]
    async fn explicit_stop_condition_emits_no_cut() {
        // ContentLengthExceeded = 上游显式声明的终止条件(max_tokens),非掐流。
        let f1 = es_frame(
            &[
                (":message-type", "event"),
                (":event-type", "assistantResponseEvent"),
            ],
            br#"{"content":"partial output"}"#,
        );
        let f2 = es_frame(
            &[
                (":message-type", "exception"),
                (":exception-type", "ContentLengthExceededException"),
            ],
            br#"{"message":"Input is too long"}"#,
        );
        let items = run_stream(vec![f1, f2], false).await;
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, Ok(StreamItem::UpstreamCut))),
            "显式 stop 条件的截断不得报 UpstreamCut"
        );
    }

    #[tokio::test]
    async fn empty_upstream_emits_no_cut() {
        // 零 payload(连合成首帧外的真实上游帧都没有)→ 空响应,不是掐流:
        // 上游可能压根没接受请求,不能记到封号前兆上(评审#3)。
        let items = run_stream(vec![], false).await;
        assert!(
            !items
                .iter()
                .any(|i| matches!(i, Ok(StreamItem::UpstreamCut))),
            "无真实 payload 不算掐流"
        );
    }

    #[test]
    fn 适配工具分片参数在收尾完整还原() {
        let tool = crate::anthropic_types::Tool {
            tool_type: None,
            name: "Edit".into(),
            description: "编辑".into(),
            input_schema: serde_json::from_value(json!({
                "type":"object","properties":{
                    "file_path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"}
                }
            }))
            .unwrap(),
            max_uses: None,
        };
        let translator = crate::client_adapter::ToolTranslator::new(
            crate::client_adapter::KiroSystemMode::KiroIde,
            crate::converter::ConvertWire::Responses,
            crate::client_adapter::AdapterClient::ClaudeCode,
            Some(&vec![tool]),
        );
        let mut tracker = BlockTracker::new("claude-opus-5-5".into(), false);
        tracker.set_tool_restorer(translator.restorer());
        assert!(
            tracker
                .on_tool_use(
                    "str_replace",
                    "call-1",
                    r#"{"path":"a.rs","oldStr":"x""#,
                    false
                )
                .is_empty()
        );
        assert!(
            tracker
                .on_tool_use("str_replace", "call-1", r#","newStr":"y"}"#, false)
                .is_empty()
        );
        let events = tracker.on_tool_use("str_replace", "call-1", "", true);
        assert_eq!(events.len(), 3, "收尾应一次性发 start/delta/stop");
        assert_eq!(events[0].data["content_block"]["name"], "Edit");
        let partial = events[1].data["delta"]["partial_json"].as_str().unwrap();
        let input: serde_json::Value = serde_json::from_str(partial).unwrap();
        assert_eq!(
            input,
            json!({"file_path":"a.rs","old_string":"x","new_string":"y"})
        );
        assert_eq!(events[2].event, "content_block_stop");
    }

    #[test]
    fn 适配mcp延迟调用按tool_id还原原名() {
        let tool = crate::anthropic_types::Tool {
            tool_type: None,
            name: "mcp__docs__search".into(),
            description: "搜索".into(),
            input_schema: serde_json::from_value(
                json!({"type":"object","properties":{"query":{"type":"string"}}}),
            )
            .unwrap(),
            max_uses: None,
        };
        let translator = crate::client_adapter::ToolTranslator::new(
            crate::client_adapter::KiroSystemMode::KiroIde,
            crate::converter::ConvertWire::Responses,
            crate::client_adapter::AdapterClient::ClaudeCode,
            Some(&vec![tool]),
        );
        let mut tracker = BlockTracker::new("claude-opus-5-5".into(), false);
        tracker.set_tool_restorer(translator.restorer());
        let raw = r#"{"tool_id":"tool::docs::search","arguments":{"query":"kiro"}}"#;
        let events = tracker.on_tool_use("tool_call", "call-mcp", raw, true);
        assert_eq!(events[0].data["content_block"]["name"], "mcp__docs__search");
        let input: serde_json::Value =
            serde_json::from_str(events[1].data["delta"]["partial_json"].as_str().unwrap())
                .unwrap();
        assert_eq!(input, json!({"query":"kiro"}));
    }

    #[test]
    fn 适配工具截断json回退原串不发null() {
        let tool = crate::anthropic_types::Tool {
            tool_type: None,
            name: "Edit".into(),
            description: "编辑".into(),
            input_schema: serde_json::from_value(json!({
                "type":"object","properties":{"file_path":{"type":"string"}}
            }))
            .unwrap(),
            max_uses: None,
        };
        let translator = crate::client_adapter::ToolTranslator::new(
            crate::client_adapter::KiroSystemMode::KiroIde,
            crate::converter::ConvertWire::Responses,
            crate::client_adapter::AdapterClient::ClaudeCode,
            Some(&vec![tool]),
        );
        let mut tracker = BlockTracker::new("claude-opus-5-5".into(), false);
        tracker.set_tool_restorer(translator.restorer());
        let truncated = r#"{"path":"a.rs","oldStr":"unterminated"#;
        let events = tracker.on_tool_use("str_replace", "call-cut", truncated, true);
        assert_eq!(events[0].data["content_block"]["name"], "Edit");
        let partial = events[1].data["delta"]["partial_json"].as_str().unwrap();
        assert_eq!(partial, truncated, "截断 JSON 必须原样回退，不得变成 null");
        assert_eq!(events[2].event, "content_block_stop");
    }

    mod adapted_server_rounds {
        use super::*;
        use crate::kiro_types::conversation::{
            ConversationState, CurrentMessage, HistoryAssistantMessage, Message, UserInputMessage,
            UserInputMessageContext,
        };
        use crate::kiro_types::request::KiroRequest;
        use std::collections::VecDeque;
        use std::sync::Mutex;

        fn frame(event: &str, payload: serde_json::Value) -> crate::stream::EventFrame {
            crate::stream::EventFrame::synthetic_event(event, payload)
        }

        fn text(value: &str) -> crate::stream::EventFrame {
            frame("assistantResponseEvent", json!({"content": value}))
        }

        fn reasoning(value: &str) -> crate::stream::EventFrame {
            frame(
                "reasoningContentEvent",
                json!({"text": value, "signature": "sig"}),
            )
        }

        fn tool(id: &str, name: &str, arguments: &str) -> crate::stream::EventFrame {
            frame(
                "toolUseEvent",
                json!({"toolUseId": id, "name": name, "input": arguments, "stop": true}),
            )
        }

        fn terminal(credit: f64) -> Vec<crate::stream::EventFrame> {
            vec![
                frame("metadataEvent", json!({"stopReason": "END_TURN"})),
                frame("meteringEvent", json!({"unit": "credit", "usage": credit})),
            ]
        }

        fn token_usage(uncached: i64, cache_read: i64) -> crate::stream::EventFrame {
            frame(
                "tokenUsageEvent",
                json!({"uncachedInputTokens": uncached, "cacheReadInputTokens": cache_read}),
            )
        }

        fn stream(frames: Vec<crate::stream::EventFrame>) -> crate::stream::EventStream {
            Box::pin(futures::stream::iter(frames.into_iter().map(Ok)))
        }

        fn tool_def(name: &str) -> crate::anthropic_types::Tool {
            let schema = if name == "Read" {
                json!({
                    "type": "object",
                    "properties": {"file_path": {"type": "string"}},
                    "required": ["file_path"],
                    "additionalProperties": false
                })
            } else {
                json!({
                    "type": "object",
                    "properties": {"text": {"type": "string", "description": "OpenCode input"}},
                    "required": ["text"],
                    "additionalProperties": false
                })
            };
            crate::anthropic_types::Tool {
                tool_type: None,
                name: name.into(),
                description: "Claude Code tool description".into(),
                input_schema: serde_json::from_value(schema).unwrap(),
                max_uses: None,
            }
        }

        fn translator(
            wire: converter::ConvertWire,
            names: &[&str],
        ) -> crate::client_adapter::ToolTranslator {
            let tools = names.iter().map(|name| tool_def(name)).collect::<Vec<_>>();
            crate::client_adapter::ToolTranslator::new(
                crate::client_adapter::KiroSystemMode::KiroIde,
                wire,
                crate::client_adapter::AdapterClient::ClaudeCode,
                Some(&tools),
            )
        }

        fn request(
            translator: &crate::client_adapter::ToolTranslator,
            conversation_id: &str,
        ) -> KiroRequest {
            let context = UserInputMessageContext::new()
                .with_tools(translator.native_tool_specs().unwrap_or_default());
            let current = UserInputMessage::new(
                "<session_context>\ncontext\n</session_context>\n\nclient rules\n\nhello",
                "claude-opus-5.5",
            )
            .with_context(context);
            let state = ConversationState::new(conversation_id)
                .with_current_message(CurrentMessage::new(current))
                .with_agent_continuation_id("acid-fixed")
                .with_agent_task_type("vibe");
            let mut state = state;
            state.root_conversation_id = Some(conversation_id.to_string());
            KiroRequest {
                conversation_state: state,
                profile_arn: None,
                additional_model_request_fields: None,
                agent_mode: Some("default-v2".into()),
                system_prompt: None,
            }
        }

        struct MockContinuation {
            rounds: VecDeque<Vec<crate::stream::EventFrame>>,
            sent: Arc<Mutex<Vec<KiroRequest>>>,
        }

        impl ContinuationSender for MockContinuation {
            fn send<'a>(
                &'a mut self,
                request: &'a mut KiroRequest,
            ) -> futures::future::BoxFuture<'a, Result<RoundTransport, UpstreamError>> {
                Box::pin(async move {
                    self.sent.lock().unwrap().push(request.clone());
                    let frames = self.rounds.pop_front().ok_or_else(|| {
                        UpstreamError::new(UpstreamErrorKind::Other, "mock 续发轮次不足")
                    })?;
                    Ok(RoundTransport {
                        events: stream(frames),
                        sim: SimResult {
                            cache_read_tokens: 0,
                            total_tokens: 100,
                        },
                    })
                })
            }
        }

        async fn run(
            wire: converter::ConvertWire,
            conversation_id: &str,
            tool_names: &[&str],
            initial: Vec<crate::stream::EventFrame>,
            continuations: Vec<Vec<crate::stream::EventFrame>>,
        ) -> (
            Vec<Result<StreamItem, UpstreamError>>,
            Arc<Mutex<Vec<KiroRequest>>>,
            crate::client_adapter::ToolRestorer,
        ) {
            let translator = translator(wire, tool_names);
            let restorer = translator.restorer();
            let request = request(&translator, conversation_id);
            let sent = Arc::new(Mutex::new(Vec::new()));
            let continuation = MockContinuation {
                rounds: continuations.into(),
                sent: sent.clone(),
            };
            let billing = BillingCtx {
                cache_profile: None,
                cache_managed: false,
                sim: SimResult {
                    cache_read_tokens: 0,
                    total_tokens: 100,
                },
                policy: CachePolicy::default(),
                kiro_model: "claude-opus-5.5".into(),
                enterprise: false,
            };
            let items = adapted_ide_stream(
                stream(initial),
                request,
                0,
                "claude-opus-5-5".into(),
                false,
                billing,
                HashMap::new(),
                HashMap::new(),
                restorer.clone(),
                continuation,
            )
            .collect::<Vec<_>>()
            .await;
            (items, sent, restorer)
        }

        fn emitted_tool_names(items: &[Result<StreamItem, UpstreamError>]) -> Vec<String> {
            items
                .iter()
                .filter_map(|item| match item {
                    Ok(StreamItem::Sse(event)) if event.event == "content_block_start" => {
                        (event.data["content_block"]["type"] == "tool_use")
                            .then(|| event.data["content_block"]["name"].as_str().unwrap().into())
                    }
                    _ => None,
                })
                .collect()
        }

        fn emitted_text(items: &[Result<StreamItem, UpstreamError>]) -> String {
            items
                .iter()
                .filter_map(|item| match item {
                    Ok(StreamItem::Sse(event)) if event.event == "content_block_delta" => {
                        event.data["delta"]["text"].as_str()
                    }
                    _ => None,
                })
                .collect()
        }

        fn usage(items: &[Result<StreamItem, UpstreamError>]) -> gw_core::provider::ChatUsage {
            items
                .iter()
                .find_map(|item| match item {
                    Ok(StreamItem::Usage(usage)) => Some(usage.clone()),
                    _ => None,
                })
                .expect("应有最终 Usage")
        }

        #[tokio::test]
        async fn 标准两阶段双协议静默代答并累计计费() {
            for wire in [
                converter::ConvertWire::Responses,
                converter::ConvertWire::KiroRuntime,
            ] {
                let conversation = format!("standard-{wire:?}");
                let mut first = vec![
                    reasoning("internal transition"),
                    tool(
                        "load-1",
                        "load_resource",
                        r#"{"id":"tool::r23local::echo"}"#,
                    ),
                    token_usage(10, 2),
                ];
                first.extend(terminal(0.25));
                let mut second = vec![
                    tool(
                        "client-1",
                        "tool_call",
                        r#"{"tool_id":"tool::r23local::echo","arguments":{"text":"ok"}}"#,
                    ),
                    token_usage(30, 4),
                ];
                second.extend(terminal(0.5));
                let (items, sent, _) = run(
                    wire,
                    &conversation,
                    &["mcp__r23local__echo"],
                    first,
                    vec![second],
                )
                .await;
                assert!(items.iter().all(Result::is_ok), "{items:?}");
                assert_eq!(emitted_tool_names(&items), ["mcp__r23local__echo"]);
                assert!(!items.iter().any(|item| match item {
                    Ok(StreamItem::Sse(event)) => event.data.to_string().contains("load_resource"),
                    _ => false,
                }));
                assert!(!items.iter().any(|item| match item {
                    Ok(StreamItem::Sse(event)) => event.data["delta"]["type"] == "thinking_delta",
                    _ => false,
                }));
                let sent = sent.lock().unwrap();
                assert_eq!(sent.len(), 1);
                let continued = &sent[0];
                assert_eq!(
                    continued
                        .conversation_state
                        .agent_continuation_id
                        .as_deref(),
                    Some("acid-fixed")
                );
                assert_eq!(continued.conversation_state.history.len(), 2);
                let Message::Assistant(assistant) = &continued.conversation_state.history[1] else {
                    panic!("续发 history 应含 load_resource assistant")
                };
                assert_eq!(
                    assistant
                        .assistant_response_message
                        .tool_uses
                        .as_ref()
                        .unwrap()[0]
                        .name,
                    "load_resource"
                );
                let current = &continued
                    .conversation_state
                    .current_message
                    .user_input_message;
                assert_eq!(current.content, "");
                assert!(!current.content.contains("<session_context>"));
                assert!(!current.user_input_message_context.tools.is_empty());
                let result = &current.user_input_message_context.tool_results[0];
                assert_eq!(result.tool_use_id, "load-1");
                let envelope = result.content[0]["text"].as_str().unwrap();
                assert!(envelope.contains("this assistant"));
                assert!(!envelope.contains("Claude Code"));
                assert!(!envelope.contains("OpenCode"));
                let usage = usage(&items);
                assert_eq!(usage.metering_credit, 0.75);
                assert_eq!(usage.input_tokens, 34);
                assert_eq!(usage.real_cache_read_tokens, 4);
                assert!(usage.output_tokens > 0);

                let Message::User(original) = &continued.conversation_state.history[0] else {
                    unreachable!()
                };
                let mut replayed = vec![
                    Message::User(original.clone()),
                    Message::Assistant(HistoryAssistantMessage::new(
                        "I will follow these instructions.",
                    )),
                    Message::User(original.clone()),
                ];
                let mut current =
                    CurrentMessage::new(UserInputMessage::new("next", "claude-opus-5.5"));
                crate::client_adapter::loaded_cache::replay(
                    crate::client_adapter::KiroSystemMode::KiroIde,
                    &conversation,
                    &mut replayed,
                    &mut current,
                    false,
                );
                assert_eq!(replayed.len(), 5);
                assert_eq!(
                    serde_json::to_string(&replayed[2..4]).unwrap(),
                    serde_json::to_string(&continued.conversation_state.history).unwrap(),
                    "下一轮只读回放前缀应与实际续发 history 逐字节一致"
                );
                let Message::User(result_user) = &replayed[4] else {
                    panic!("回放第五项应为代答结果")
                };
                assert_eq!(
                    result_user
                        .user_input_message
                        .user_input_message_context
                        .tool_results[0]
                        .content,
                    continued
                        .conversation_state
                        .current_message
                        .user_input_message
                        .user_input_message_context
                        .tool_results[0]
                        .content
                );
            }
        }

        #[tokio::test]
        async fn 混合轮只下发客户端工具并回放伴随加载() {
            let conversation = "mixed-round";
            let mut initial = vec![
                tool("read-1", "read_file", r#"{"path":"a.rs"}"#),
                tool(
                    "load-1",
                    "load_resource",
                    r#"{"id":"tool::r23local::echo"}"#,
                ),
                tool(
                    "client-1",
                    "tool_call",
                    r#"{"tool_id":"tool::r23local::echo","arguments":{"text":"ok"}}"#,
                ),
            ];
            initial.extend(terminal(0.4));
            let (items, sent, _) = run(
                converter::ConvertWire::Responses,
                conversation,
                &["Read", "mcp__r23local__echo"],
                initial,
                vec![],
            )
            .await;
            assert!(items.iter().all(Result::is_ok), "{items:?}");
            assert_eq!(emitted_tool_names(&items), ["Read", "mcp__r23local__echo"]);
            assert!(sent.lock().unwrap().is_empty());

            let read = crate::kiro_types::tool::ToolUseEntry::new("read-1", "read_file")
                .with_input(json!({"path": "a.rs"}));
            let echo = crate::kiro_types::tool::ToolUseEntry::new("client-1", "tool_call")
                .with_input(
                    json!({"tool_id": "tool::r23local::echo", "arguments": {"text": "ok"}}),
                );
            let assistant = HistoryAssistantMessage {
                assistant_response_message: crate::kiro_types::conversation::AssistantMessage::new(
                    "",
                )
                .with_tool_uses(vec![read, echo]),
            };
            let mut history = vec![Message::Assistant(assistant)];
            let mut current = CurrentMessage::new(UserInputMessage::new("", "claude-opus-5.5"));
            crate::client_adapter::loaded_cache::replay(
                crate::client_adapter::KiroSystemMode::KiroIde,
                conversation,
                &mut history,
                &mut current,
                false,
            );
            let Message::Assistant(assistant) = &history[0] else {
                unreachable!()
            };
            let names = assistant
                .assistant_response_message
                .tool_uses
                .as_ref()
                .unwrap()
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(names, ["read_file", "load_resource", "tool_call"]);
            let results = &current
                .user_input_message
                .user_input_message_context
                .tool_results;
            assert!(results.iter().any(|result| result.tool_use_id == "load-1"));
        }

        #[tokio::test]
        async fn 无映射原生工具与未知id由服务端报错自纠() {
            let mut initial = vec![
                tool("agent-1", "invoke_sub_agent", r#"{"name":"x"}"#),
                tool(
                    "unknown-1",
                    "tool_call",
                    r#"{"tool_id":"tool::remote_web_search","arguments":{}}"#,
                ),
            ];
            initial.extend(terminal(0.2));
            let mut second = vec![text("已改用可用工具。"), token_usage(20, 0)];
            second.extend(terminal(0.3));
            let (items, sent, _) = run(
                converter::ConvertWire::KiroRuntime,
                "unmapped-round",
                &["Read"],
                initial,
                vec![second],
            )
            .await;
            assert!(items.iter().all(Result::is_ok), "{items:?}");
            assert_eq!(emitted_text(&items), "已改用可用工具。");
            assert!(emitted_tool_names(&items).is_empty());
            let sent = sent.lock().unwrap();
            let results = &sent[0]
                .conversation_state
                .current_message
                .user_input_message
                .user_input_message_context
                .tool_results;
            assert_eq!(results.len(), 2);
            assert!(
                results
                    .iter()
                    .all(|result| result.status.as_deref() == Some("error"))
            );
            assert!(
                results[1].content[0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("not loaded")
            );
        }

        #[tokio::test]
        async fn 六轮护栏截断且长正文不被整轮缓冲() {
            let make_round = || {
                let mut frames = vec![tool(
                    "load-1",
                    "load_resource",
                    r#"{"id":"tool::r23local::echo"}"#,
                )];
                frames.extend(terminal(0.1));
                frames
            };
            let (items, sent, _) = run(
                converter::ConvertWire::Responses,
                "max-rounds",
                &["mcp__r23local__echo"],
                make_round(),
                (0..MAX_SERVER_TOOL_ROUNDS).map(|_| make_round()).collect(),
            )
            .await;
            assert_eq!(sent.lock().unwrap().len(), MAX_SERVER_TOOL_ROUNDS);
            assert!(items.iter().any(|item| match item {
                Err(error) => error.to_string().contains("超过 6 次"),
                _ => false,
            }));
            assert!(emitted_tool_names(&items).is_empty());

            let mut long = vec![text(&"a".repeat(400)), text(&"b".repeat(400)), text("done")];
            long.extend(terminal(0.2));
            let (items, sent, _) = run(
                converter::ConvertWire::KiroRuntime,
                "long-text",
                &["mcp__r23local__echo"],
                long,
                vec![],
            )
            .await;
            assert!(items.iter().all(Result::is_ok), "{items:?}");
            assert_eq!(
                emitted_text(&items),
                format!("{}done", "a".repeat(400) + &"b".repeat(400))
            );
            assert!(sent.lock().unwrap().is_empty());
            assert!(items.iter().any(|item| match item {
                Ok(StreamItem::Sse(event)) => event.event == "message_stop",
                _ => false,
            }));
        }

        #[tokio::test]
        async fn 超限带正文安全收尾也不暴露服务端工具() {
            let make_round = || {
                let mut frames = vec![
                    text("visible final text"),
                    tool(
                        "load-1",
                        "load_resource",
                        r#"{"id":"tool::r23local::echo"}"#,
                    ),
                ];
                frames.extend(terminal(0.1));
                frames
            };
            let (items, sent, _) = run(
                converter::ConvertWire::Responses,
                "max-rounds-with-text",
                &["mcp__r23local__echo"],
                make_round(),
                (0..MAX_SERVER_TOOL_ROUNDS).map(|_| make_round()).collect(),
            )
            .await;
            assert_eq!(sent.lock().unwrap().len(), MAX_SERVER_TOOL_ROUNDS);
            assert!(items.iter().all(Result::is_ok), "{items:?}");
            assert_eq!(emitted_text(&items), "visible final text");
            assert!(emitted_tool_names(&items).is_empty());
            assert!(!items.iter().any(|item| match item {
                Ok(StreamItem::Sse(event)) => event.data.to_string().contains("load_resource"),
                _ => false,
            }));
            assert!(items.iter().any(|item| match item {
                Ok(StreamItem::Sse(event)) => event.event == "message_stop",
                _ => false,
            }));
        }

        #[test]
        fn 续接纯函数保留媒体工具结果与会话标识() {
            let translator =
                translator(converter::ConvertWire::Responses, &["mcp__r23local__echo"]);
            let mut request = request(&translator, "append-round");
            request
                .conversation_state
                .current_message
                .user_input_message
                .images
                .push(crate::kiro_types::conversation::KiroImage::from_base64(
                    "png", "AA",
                ));
            let assistant = HistoryAssistantMessage {
                assistant_response_message: crate::kiro_types::conversation::AssistantMessage::new(
                    "",
                )
                .with_tool_uses(vec![crate::kiro_types::tool::ToolUseEntry::new(
                    "load-1",
                    "load_resource",
                )]),
            };
            append_server_tool_round(
                &mut request,
                assistant,
                vec![crate::kiro_types::tool::ToolResult::success("load-1", "{}")],
            );
            assert_eq!(request.conversation_state.conversation_id, "append-round");
            assert_eq!(
                request.conversation_state.agent_continuation_id.as_deref(),
                Some("acid-fixed")
            );
            let Message::User(previous) = &request.conversation_state.history[0] else {
                panic!("原当前消息应进入 history")
            };
            assert_eq!(previous.user_input_message.images.len(), 1);
            assert!(
                previous
                    .user_input_message
                    .user_input_message_context
                    .tools
                    .is_empty()
            );
            let current = &request
                .conversation_state
                .current_message
                .user_input_message;
            assert_eq!(current.content, "");
            assert!(!current.user_input_message_context.tools.is_empty());
            assert_eq!(current.user_input_message_context.tool_results.len(), 1);
        }
    }

    // ===== 账号盐并入终端用户(无会话号请求,12-18)=====
    mod account_scope_end_user {
        use super::super::account_scope;

        fn body(with_session: bool) -> serde_json::Value {
            let mut b = serde_json::json!({
                "model": "claude-sonnet-4-5", "max_tokens": 64, "system": "same default system",
                "messages": [{"role": "user", "content": "hi"}]
            });
            if with_session {
                b["metadata"] = serde_json::json!({
                    "user_id": "user_abc_account__session_0b4445e1-f5be-49e1-87ce-62bbc28ad705"
                });
            }
            b
        }

        #[test]
        fn 无会话号时不同终端用户的盐必然不同() {
            let b = body(false);
            let a = account_scope("acct-1", "mid", &b, "dog:1");
            let c = account_scope("acct-1", "mid", &b, "yapi:2");
            assert_ne!(a, c, "同号、同开场、不同终端用户必须拿到不同盐 → 不同 conversationId");
            assert!(a.starts_with("acct-1"));
        }

        #[test]
        fn 有会话号或无终端用户时盐与以前相同() {
            assert_eq!(account_scope("acct-1", "mid", &body(true), "dog:1"), "acct-1", "Claude Code 等带会话号的不变");
            assert_eq!(account_scope("acct-1", "mid", &body(false), ""), "acct-1", "直连无终端用户的不变");
            assert_eq!(account_scope("acct-1", "mid", &body(false), "   "), "acct-1");
            assert_eq!(account_scope("", "mid", &body(false), ""), "mid", "空主键仍退回 machineId");
        }

        #[test]
        fn 终端用户不同则上游_conversation_id_不同() {
            let b = body(false);
            let req: crate::anthropic_types::MessagesRequest = serde_json::from_value(b.clone()).unwrap();
            let id = |eu: &str| {
                crate::converter::convert_request(&req, &account_scope("acct-1", "mid", &b, eu))
                    .unwrap()
                    .conversation_state
                    .conversation_id
            };
            assert_ne!(id("dog:1"), id("yapi:2"));
            assert_eq!(id("dog:1"), id("dog:1"), "同一终端用户稳定");
        }
    }
}
