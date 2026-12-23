//! 工作区路径端到端离线测试:上行里的工作区必须是客户端自报的真实目录。
//!
//! 起因(2026-12-22 用真实 OpenCode 跑出来的):上行写的是「人设 home + 项目名」,客户端自己报的
//! 目录行又被删掉,模型拿不存在的 `/home/<人设>/<项目>` 去读文件,开头必失败一次。

use gw_core::account::Account;
use gw_core::clients::{ClientSystemPolicy, UnknownClientPolicy};
use serde_json::{json, Value};

use super::*;
use crate::anthropic_types::MessagesRequest;
use crate::converter::ConvertWire;

const REAL: &str = "/tmp/work/我的 proj/demo-app";

fn account() -> Account {
    Account {
        account_id: "acct-ws".into(),
        provider: "kiro".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: json!({"kiro_system_mode": "kiro_ide"}).as_object().unwrap().clone().into_iter().collect(),
    }
}

/// OpenCode 主对话的 system(身份句 + 环境块;环境块整段会被规则删掉)。
fn opencode_system(cwd: &str) -> String {
    format!(
        "You are OpenCode, the best coding agent on the planet.\n\n\
         Here is useful information about the environment you are running in:\n<env>\n\
         \x20 Working directory: {cwd}\n  Is directory a git repo: yes\n  Platform: linux\n</env>\n"
    )
}

fn upstream(system: &str, messages: Value) -> String {
    let body = json!({
        "model": "claude-opus-5-5", "max_tokens": 32000, "stream": true, "system": system, "messages": messages,
        "tools": [{"name": "read", "description": "read", "input_schema": {"type": "object",
            "properties": {"filePath": {"type": "string"}, "offset": {"type": "number"}, "limit": {"type": "number"}}}}],
    });
    let req: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
    let account = account();
    let context =
        AdapterContext::for_account_with_unknown_policy(&account, &body, &req, UnknownClientPolicy::Reject).unwrap();
    let conversion = crate::converter::convert_request_for_upstream_adapted(
        &req,
        &account.account_id,
        ConvertWire::KiroRuntime,
        Some("claude-opus-5.5"),
        ClientSystemPolicy::DropUnknown,
        &context,
    )
    .unwrap();
    serde_json::to_value(&conversion.conversation_state).unwrap().to_string()
}

fn workspace_of(upstream: &str) -> Option<String> {
    let at = upstream.find("Workspace root: ")? + "Workspace root: ".len();
    // 上行整体又被 JSON 转义过一层:`\"...\"`。
    let rest = upstream[at..].strip_prefix("\\\"")?;
    Some(rest[..rest.find("\\\"")?].to_string())
}

#[test]
fn opencode的工作区是真实目录() {
    let up = upstream(&opencode_system(REAL), json!([{"role": "user", "content": "看看 calc.py"}]));
    assert_eq!(workspace_of(&up).as_deref(), Some(REAL), "{up}");
    let persona = gw_core::envnorm::persona_for(&account()).git_user.split_whitespace().next().unwrap().to_lowercase();
    assert!(!up.contains(&format!("/home/{persona}/demo-app")), "不得再出现编出来的项目路径: {up}");
}

#[test]
fn claude_code的工作区是真实目录() {
    let system = format!(
        "You are Claude Code, Anthropic's official CLI for Claude.\n# Environment\nPrimary working directory: {REAL}\n"
    );
    let up = upstream(&system, json!([{"role": "user", "content": "hi there"}]));
    assert_eq!(workspace_of(&up).as_deref(), Some(REAL), "{up}");
}

/// 同一会话每一轮的工作区必须一致,否则前缀变化、缓存全失效。
#[test]
fn 同一会话各轮工作区不变() {
    let system = opencode_system(REAL);
    let first = json!({"role": "user", "content": "看看 calc.py"});
    let one = upstream(&system, json!([first.clone()]));
    let two = upstream(
        &system,
        json!([first, {"role": "assistant", "content": "好的"}, {"role": "user", "content": "继续"}]),
    );
    assert_eq!(workspace_of(&one), workspace_of(&two));
}

/// 取不到 POSIX 目录(没报 / Windows 路径)时整段省略,不编一个出来。
#[test]
fn 取不到目录时不编造工作区() {
    for system in [
        opencode_system("C:\\Users\\me\\demo-app"),
        "You are OpenCode, the best coding agent on the planet.".to_string(),
    ] {
        let up = upstream(&system, json!([{"role": "user", "content": "看看"}]));
        assert!(!up.contains("Workspace root"), "{up}");
        assert!(!up.contains("demo-app"), "{up}");
    }
}

/// 子代理块与 CLI 模板共用同一个工作区来源。
#[test]
fn 子代理块的工作区也是真实目录() {
    let body = json!({"system": opencode_system(REAL), "messages": []});
    let options = profile::ProfileOptions::for_account(&account(), &body, KiroSystemMode::KiroIde);
    let render = options.render("root", "claude-opus-5.5", "claude-opus-5-5", ConvertWire::KiroRuntime);
    assert!(render.subagent_system_block().contains(&format!("The workspace root is: {REAL}\n")));
}
