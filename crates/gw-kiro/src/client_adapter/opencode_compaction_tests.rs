//! OpenCode 1.x 压缩会话(compaction)端到端离线测试。
//!
//! 请求形态取自 2026-12-21 线上被误拒的请求(只取结构,不含用户内容):system 是 630 字的压缩模板
//! (与 OpenCode 源码里的 `compaction.txt` 逐字节一致),不带 tools,整段历史压平成 1 条 user。

use gw_core::account::Account;
use gw_core::clients::{ClientSystemPolicy, UnknownClientPolicy};
use serde_json::{json, Value};

use super::clients::opencode::OPENCODE_COMPACTION_PROMPT_PREFIXES;
use super::*;
use crate::anthropic_types::MessagesRequest;
use crate::converter::ConvertWire;

/// 第三代压缩模板全文(OpenCode 自带,对所有用户相同)。
const COMPACTION_SYSTEM: &str = "You are a context summarization agent. You are given a conversation between a user and an agent. Your goal is to produce a structured summary matching the format specified so another coding agent can continue the work.\n\nAlways follow the exact output structure requested by the user prompt. Keep every section, preserve exact file paths and identifiers when known, and prefer terse bullets over paragraphs.\n\nDo not continue the conversation. Do not respond to any questions in the conversation. Only output the structured summary in the exact format requested by the user prompt. Respond in the same language as the conversation.\n";
/// 压平后的历史 + 输出格式要求(占位内容,带一个标记用来确认正文上行)。
const FLATTENED: &str = "<conversation>\nUser: COMPACT-BODY-MARK 帮我改一下登录页\n\nAssistant: 已修改 src/login.tsx\n</conversation>\n\n## Objective\n## Work State\n## Next Move";

fn account() -> Account {
    Account {
        account_id: "acct-oc-compact".into(),
        provider: "kiro".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: json!({"kiro_system_mode": "kiro_ide"})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
    }
}

fn request_of(system: &str, tools: &[Value]) -> (Value, MessagesRequest) {
    let mut body = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 32000,
        "system": system,
        "messages": [{"role": "user", "content": FLATTENED}],
        "stream": true,
        "thinking": {"type": "adaptive"},
    });
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    let req: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
    (body, req)
}

fn recognize(system: &str, tools: &[Value]) -> Result<AdapterContext, String> {
    let (body, req) = request_of(system, tools);
    AdapterContext::for_account_with_unknown_policy(&account(), &body, &req, UnknownClientPolicy::Reject)
}

#[test]
fn 线上形态的压缩请求认成opencode并把模板和正文都上行() {
    let (body, req) = request_of(COMPACTION_SYSTEM, &[]);
    let account = account();
    let context = AdapterContext::for_account_with_unknown_policy(
        &account,
        &body,
        &req,
        UnknownClientPolicy::Reject,
    )
    .expect("OpenCode 的压缩请求应放行");
    assert_eq!(context.client, AdapterClient::OpenCode);
    assert_eq!(context.recognized_by, RecognizedBy::System);

    let conversion = crate::converter::convert_request_for_upstream_adapted(
        &req,
        &account.account_id,
        ConvertWire::KiroRuntime,
        Some("claude-opus-5.5"),
        ClientSystemPolicy::DropUnknown,
        &context,
    )
    .expect("转换应成功");
    let upstream = serde_json::to_value(&conversion.conversation_state).unwrap().to_string();
    assert!(upstream.contains("COMPACT-BODY-MARK"), "压平的历史应上行: {upstream}");
    assert!(
        upstream.contains("Only output the structured summary"),
        "压缩模板是给模型的指令,不能被当成未知客户端的 system 丢掉: {upstream}"
    );
}

#[test]
fn 两代压缩模板的开头都认_前导空白和空tools数组不影响() {
    for prefix in OPENCODE_COMPACTION_PROMPT_PREFIXES {
        let system = format!("{prefix}\n\nAlways follow the exact output structure requested.");
        let context = recognize(&system, &[]).unwrap_or_else(|err| panic!("{prefix}: {err}"));
        assert_eq!(context.client, AdapterClient::OpenCode, "{prefix}");
        // system 前面有空白 / 换行。
        let padded = format!("\n  {system}");
        assert_eq!(recognize(&padded, &[]).expect("前导空白应放行").client, AdapterClient::OpenCode);
    }
    // 显式带 `"tools": []` 与不带 tools 字段同样算无工具。
    let (mut body, _) = request_of(COMPACTION_SYSTEM, &[]);
    body["tools"] = json!([]);
    let req: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
    let context = AdapterContext::for_account_with_unknown_policy(
        &account(),
        &body,
        &req,
        UnknownClientPolicy::Reject,
    )
    .expect("空 tools 数组应放行");
    assert_eq!(context.client, AdapterClient::OpenCode);
}

/// 最早一代的开头是通用摘要提示词(老版 Claude Code 也用这一句),故意不收。
#[test]
fn 通用摘要开头不认_不带计费头的老式压缩请求照旧被拒() {
    let generic = "You are a helpful AI assistant tasked with summarizing conversations.\n\nWhen asked to summarize, provide a detailed but concise summary of the conversation.";
    let err = recognize(generic, &[]).expect_err("通用摘要开头不该放行");
    assert!(err.contains("无法识别来源客户端"), "{err}");
}

/// system 分成多块、压缩模板不在第一块:拼起来不是以模板开头,不认。
#[test]
fn 多块system里模板不在第一块时不认() {
    let (mut body, _) = request_of(COMPACTION_SYSTEM, &[]);
    body["system"] = json!([
        {"type": "text", "text": "Answer in one paragraph."},
        {"type": "text", "text": COMPACTION_SYSTEM},
    ]);
    let req: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
    let err = AdapterContext::for_account_with_unknown_policy(
        &account(),
        &body,
        &req,
        UnknownClientPolicy::Reject,
    )
    .expect_err("模板不在第一块不该放行");
    assert!(err.contains("无法识别来源客户端"), "{err}");
}

/// 防批量口径不放宽:只多认「压缩模板精确开头 + 无工具」这一种形态。
#[test]
fn 压缩判据不放宽其余形态仍被拒() {
    let tool = json!({"name": "run", "description": "run", "input_schema": {"type": "object", "properties": {"cmd": {"type": "string"}}}});
    let cases: [(&str, &str, Vec<Value>); 5] = [
        ("带了工具", COMPACTION_SYSTEM, vec![tool]),
        (
            "开头差一个词",
            "You are a context summarization assistant. You are given a conversation between a user and an agent.",
            vec![],
        ),
        (
            "模板不在开头",
            "Be brief.\nYou are a context summarization agent. You are given a conversation between a user and an agent.",
            vec![],
        ),
        ("只是提到压缩", "You are a helpful AI assistant. Summarize the conversation.", vec![]),
        ("大小写不同", "you are a context summarization agent. you are given a conversation between a user and an agent.", vec![]),
    ];
    for (label, system, tools) in cases {
        let err = recognize(system, &tools).expect_err(label);
        assert!(err.contains("无法识别来源客户端"), "{label}: {err}");
    }
}
