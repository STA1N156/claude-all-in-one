//! pi 端到端离线测试:提示词在顶层 system 时也认得出,换了提示词靠工具形状兜底。
//!
//! 工具的名字与参数名取自 2026-12-21 线上请求(客户端软件自带,不含用户内容):
//! 4 个内置工具 + 7 个扩展工具。

use gw_core::account::Account;
use gw_core::clients::{ClientSystemPolicy, UnknownClientPolicy};
use serde_json::{json, Value};

use super::*;
use crate::anthropic_types::MessagesRequest;
use crate::converter::ConvertWire;

/// pi 自带模板的开头 + 一段带标记的正文(标记用来确认 system 确实上行了)。
const PI_SYSTEM: &str = "You are an expert coding assistant operating inside pi, a coding agent harness. \
    You help users by reading files, executing commands, editing code, and writing new files.\n\n\
    Guidelines:\n- PI-GUIDE-MARK Use bash for file operations like ls, rg, find\n";
const CUSTOM_SYSTEM: &str =
    "Follow the user's instructions carefully and keep every answer short and concrete.";

fn tool(name: &str, params: &[&str]) -> Value {
    let properties: serde_json::Map<String, Value> =
        params.iter().map(|p| ((*p).to_string(), json!({"type": "string"}))).collect();
    json!({"name": name, "description": format!("{name} tool"), "input_schema": {"type": "object", "properties": properties}})
}

fn builtin_tools() -> Vec<Value> {
    vec![
        tool("read", &["path", "offset", "limit"]),
        tool("bash", &["command", "timeout"]),
        tool("edit", &["path", "edits"]),
        tool("write", &["path", "content"]),
    ]
}

/// 线上那个用户的工具面:内置 4 个 + 扩展 7 个。
fn tools_with_extensions() -> Vec<Value> {
    let mut tools = builtin_tools();
    tools.extend([
        tool("recall", &["id"]),
        tool("update_todo_list", &["todos"]),
        tool("plan_mode_question", &["questions"]),
        tool("plan_mode_complete", &["plan"]),
        tool("goal_complete", &["goal_id", "summary"]),
        tool("goal_blocked", &["evidence", "goal_id", "reason", "repeated_turns"]),
        tool("goal_wait", &["goal_id", "reason", "resume_after_ms"]),
    ]);
    tools
}

fn account() -> Account {
    Account {
        account_id: "acct-pi".into(),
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
    let body = json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 128000,
        "system": system,
        "messages": [{"role": "user", "content": "帮我看看这个报错"}],
        "tools": tools,
        "stream": true,
    });
    let req: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
    (body, req)
}

fn recognize(system: &str, tools: &[Value]) -> Result<AdapterContext, String> {
    let (body, req) = request_of(system, tools);
    AdapterContext::for_account_with_unknown_policy(&account(), &body, &req, UnknownClientPolicy::Reject)
}

#[test]
fn 提示词在顶层system时按身份句认出pi_带扩展工具也放行() {
    for (label, tools) in [("内置 4 个", builtin_tools()), ("带 7 个扩展", tools_with_extensions())] {
        let (body, req) = request_of(PI_SYSTEM, &tools);
        let account = account();
        let context = AdapterContext::for_account_with_unknown_policy(
            &account,
            &body,
            &req,
            UnknownClientPolicy::Reject,
        )
        .unwrap_or_else(|err| panic!("{label}: pi 用 Claude 模型应放行: {err}"));
        assert_eq!(context.client, AdapterClient::Pi, "{label}");
        assert_eq!(context.recognized_by, RecognizedBy::System, "{label}");

        let conversion = crate::converter::convert_request_for_upstream_adapted(
            &req,
            &account.account_id,
            ConvertWire::KiroRuntime,
            Some("claude-sonnet-5.5"),
            ClientSystemPolicy::DropUnknown,
            &context,
        )
        .expect("转换应成功");
        let upstream = serde_json::to_value(&conversion.conversation_state).unwrap().to_string();
        assert!(upstream.contains("PI-GUIDE-MARK"), "{label}: pi 的 system 正文应上行: {upstream}");
        assert!(
            !upstream.contains("inside pi, a coding agent harness"),
            "{label}: 身份句应去掉: {upstream}"
        );
    }
    // 另一句身份模板同样认。
    let other = "You are a coding assistant running inside pi, a coding agent harness.\n\nRules: …";
    assert_eq!(recognize(other, &builtin_tools()).expect("应放行").client, AdapterClient::Pi);
}

#[test]
fn 换了system靠四个内置工具的形状认出pi() {
    let context = recognize(CUSTOM_SYSTEM, &builtin_tools()).expect("应按工具形状放行");
    assert_eq!(context.client, AdapterClient::Pi);
    assert_eq!(context.recognized_by, RecognizedBy::ToolShape);
    // 去掉一个通用工具、留着 edit:命中 3、占比过半,仍认。
    let without_write: Vec<Value> =
        builtin_tools().into_iter().filter(|t| t["name"] != "write").collect();
    assert_eq!(recognize(CUSTOM_SYSTEM, &without_write).expect("应放行").client, AdapterClient::Pi);
}

/// 防批量口径:read / bash / write 三个通用工具谁都能写出来,没有 pi 独有的
/// `edit[edits,path]` 就不认(哪怕命中 3 个、占比 100%)。
#[test]
fn 只有三个通用工具没有edit时不认成pi() {
    let three: Vec<Value> =
        builtin_tools().into_iter().filter(|t| t["name"] != "edit").collect();
    let err = recognize(CUSTOM_SYSTEM, &three).expect_err("应拒");
    assert!(err.contains("无法识别来源客户端"), "{err}");
    // edit 名字在、但参数形状不是 pi 的(旧式单点替换):同样不认。
    let mut wrong_edit = three.clone();
    wrong_edit.push(tool("edit", &["path", "old_string", "new_string"]));
    assert!(recognize(CUSTOM_SYSTEM, &wrong_edit).is_err());
}

/// 公共口径没有为 pi 放松:换了 system 又装了一堆扩展,内置工具只占 4/11、强签名只有 1 个 → 不认。
#[test]
fn 换了system且扩展工具过半时不认() {
    let err = recognize(CUSTOM_SYSTEM, &tools_with_extensions()).expect_err("应拒");
    assert!(err.contains("无法识别来源客户端"), "{err}");
    // 只对上 read / write 两个(与 OpenCode 新一代撞签名)也不认。
    let two: Vec<Value> = builtin_tools()
        .into_iter()
        .filter(|t| ["read", "write"].contains(&t["name"].as_str().unwrap()))
        .collect();
    assert!(recognize(CUSTOM_SYSTEM, &two).is_err());
}

/// pi 的 `read` / `write` 签名与新一代 OpenCode 相同:OpenCode 的工具面不能被抢成 pi。
#[test]
fn opencode新一代的工具面仍认成opencode() {
    let tools = vec![
        tool("read", &["path", "offset", "limit"]),
        tool("write", &["path", "content"]),
        tool("edit", &["path", "oldString", "newString", "replaceAll"]),
        tool("glob", &["pattern", "path", "limit", "hidden"]),
        tool("shell", &["command", "timeout", "workdir", "background"]),
    ];
    let context = recognize(CUSTOM_SYSTEM, &tools).expect("应按工具形状放行");
    assert_eq!(family_of_client(context.client), AdapterClient::OpenCode);
    assert_eq!(context.recognized_by, RecognizedBy::ToolShape);
}

/// 自写的简易 agent(小写工具名 + Claude Code 风格参数名)只撞上 pi 的 `bash`,不认成 pi,照旧拒。
#[test]
fn 自写agent只撞一个签名不认成pi() {
    let tools = vec![
        tool("bash", &["command", "timeout"]),
        tool("read", &["file_path", "limit", "offset"]),
        tool("edit", &["file_path", "new_string", "old_string"]),
        tool("write", &["content", "file_path"]),
    ];
    let err = recognize("You are a helpful coding assistant with access to tools.", &tools)
        .expect_err("应拒");
    assert!(err.contains("无法识别来源客户端"), "{err}");
}

fn family_of_client(client: AdapterClient) -> AdapterClient {
    super::clients::family_of(client)
}

/// pi 压缩会话:system 换成摘要模板、不带工具。用 Claude 模型时模板在顶层 system,
/// 认不出的话会话到上限就压不了。
#[test]
fn 压缩请求按摘要模板开头加无工具认成pi() {
    const SUMMARY_SYSTEM: &str = "You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant, then produce a structured summary following the exact format specified.\n\nDo NOT continue the conversation. Do NOT respond to any questions in the conversation. ONLY output the structured summary.";
    let (body, req) = request_of(SUMMARY_SYSTEM, &[]);
    let account = account();
    let context = AdapterContext::for_account_with_unknown_policy(
        &account,
        &body,
        &req,
        UnknownClientPolicy::Reject,
    )
    .expect("pi 的压缩请求应放行");
    assert_eq!(context.client, AdapterClient::Pi);
    let conversion = crate::converter::convert_request_for_upstream_adapted(
        &req,
        &account.account_id,
        ConvertWire::KiroRuntime,
        Some("claude-sonnet-5.5"),
        ClientSystemPolicy::DropUnknown,
        &context,
    )
    .expect("转换应成功");
    let upstream = serde_json::to_value(&conversion.conversation_state).unwrap().to_string();
    assert!(upstream.contains("ONLY output the structured summary"), "摘要模板应上行: {upstream}");

    // 旧写法(AI coding assistant)同样认。
    let older = SUMMARY_SYSTEM.replace("an AI assistant", "an AI coding assistant");
    assert_eq!(recognize(&older, &[]).expect("应放行").client, AdapterClient::Pi);

    // 不放宽:带了工具、开头差一个词,照旧被拒。
    let extra_tool = [tool("run", &["cmd"])];
    for (label, system, tools) in [
        ("带了工具", SUMMARY_SYSTEM, &extra_tool[..]),
        ("开头差一个词", "You are a context summarization agent. Your task is to read a conversation between a user and an AI assistant.", &[][..]),
        ("模板不在开头", "Be brief. You are a context summarization assistant. Your task is to read a conversation between a user and an AI assistant.", &[][..]),
    ] {
        let err = recognize(system, tools).expect_err(label);
        assert!(err.contains("无法识别来源客户端"), "{label}: {err}");
    }
}
