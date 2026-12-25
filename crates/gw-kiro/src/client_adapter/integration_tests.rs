//! 新模式端到端离线测试：原始请求 → 两种 Kiro 上行协议及日志副本，不发网络请求。

use gw_core::clients::ClientSystemPolicy;
use gw_core::provider::ChatRequest;
use serde_json::{json, Value};

use super::*;
use crate::anthropic_types::MessagesRequest;
use crate::converter::{self, ConvertWire};
use crate::kiro_types::request::KiroRequest;

fn account(mode: &str, endpoint: &str) -> Account {
    Account {
        account_id: "acct-adapter".into(),
        provider: "kiro".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: json!({
            "kiro_system_mode": mode,
            "kiro_endpoint": endpoint,
            "env_persona": "p1"
        })
        .as_object()
        .unwrap()
        .clone()
        .into_iter()
        .collect(),
    }
}

fn cc_system() -> &'static str {
    "You are Claude Code, Anthropic's official CLI for Claude.\nPrimary working directory: /private/real/project\n保持这条项目规则。"
}

fn body(messages: Value, tools: Value) -> Value {
    json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "system": cc_system(),
        "messages": messages,
        "tools": tools,
        "stream": true
    })
}

fn convert(body: &Value, mode: &str, wire: ConvertWire) -> converter::ConversionResult {
    let account = account(mode, "responses");
    let req: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
    let adapter = AdapterContext::for_account(&account, body, &req).unwrap();
    converter::convert_request_for_upstream_adapted(
        &req,
        &account.account_id,
        wire,
        None,
        ClientSystemPolicy::KeepAll,
        &adapter,
    )
    .unwrap()
}

fn kiro_request(conversion: converter::ConversionResult) -> KiroRequest {
    KiroRequest {
        conversation_state: conversion.conversation_state,
        profile_arn: None,
        additional_model_request_fields: None,
        agent_mode: Some(crate::kiro_types::request::DEFAULT_V2_AGENT_MODE.into()),
        system_prompt: None,
    }
}

fn responses_body(conversion: converter::ConversionResult, mode: &str) -> Value {
    let origin = if mode == "kiro_cli" {
        "KIRO_CLI"
    } else {
        "AI_EDITOR"
    };
    serde_json::from_str(
        &crate::responses::request_body_with_profile_and_origin(
            &kiro_request(conversion),
            crate::responses::ResponseBodyProfile::default(),
            origin,
        )
        .unwrap(),
    )
    .unwrap()
}

fn first_real_user_content(conversion: &converter::ConversionResult) -> String {
    let state = &conversion.conversation_state;
    state
        .history
        .iter()
        .filter_map(|message| match message {
            crate::kiro_types::conversation::Message::User(user) => {
                Some(&user.user_input_message.content)
            }
            _ => None,
        })
        .nth(1)
        .cloned()
        .unwrap_or_else(|| state.current_message.user_input_message.content.clone())
}

#[test]
fn 第1_2_n轮前缀逐字节稳定且客户端规则进入首条用户消息() {
    let first = body(json!([{"role":"user","content":"hello"}]), json!([]));
    let first_result = convert(&first, "kiro_ide", ConvertWire::Responses);
    let first_content = first_real_user_content(&first_result);
    assert!(first_content.starts_with("<session_context>\n"));
    assert!(!first_content.contains("client_system_instructions"));
    assert!(first_content.contains("保持这条项目规则"));
    assert!(first_content.ends_with("保持这条项目规则。\n\nhello"));

    let second = body(
        json!([
            {"role":"user","content":"hello"},
            {"role":"assistant","content":"answer"},
            {"role":"user","content":"next"}
        ]),
        json!([]),
    );
    let second_result = convert(&second, "kiro_ide", ConvertWire::Responses);
    assert_eq!(first_real_user_content(&second_result), first_content);

    let third = body(
        json!([
            {"role":"user","content":"hello"},
            {"role":"assistant","content":"answer"},
            {"role":"user","content":"next"},
            {"role":"assistant","content":"answer 2"},
            {"role":"user","content":"third"}
        ]),
        json!([]),
    );
    let third_result = convert(&third, "kiro_ide", ConvertWire::Responses);
    assert_eq!(first_real_user_content(&third_result), first_content);

    let body = responses_body(first_result, "kiro_ide");
    let system = body["input"][0]["content"].as_str().unwrap();
    assert!(system.starts_with("# Kiro - System Prompt (contd.)"));
    assert!(system.contains("Operating System: Linux\nPlatform: linux\nShell: bash"));
    assert!(!system.contains("## Included Rules"));
    assert!(!system.contains("### AGENTS.md [Workspace]"));
    assert!(!system.contains("<user-rule"));
    assert!(!system.contains("保持这条项目规则"));
    assert!(!system.contains("Claude Code"));
    assert_eq!(
        body["input"][1]["content"],
        "I will follow these instructions."
    );
    assert_eq!(body["input"][2]["content"].as_str().unwrap(), first_content);
    assert!(body.get("instructions").is_none());
}

#[test]
fn 临时提醒清理不会改变注入前缀() {
    let first = body(
        json!([{"role":"user","content":"<system-reminder>临时</system-reminder>\nhello"}]),
        json!([]),
    );
    let first_content =
        first_real_user_content(&convert(&first, "kiro_ide", ConvertWire::Responses));
    assert!(
        first_content.contains("<system-reminder>临时</system-reminder>"),
        "当前轮提醒应保留"
    );
    let clean = body(json!([{"role":"user","content":"hello"}]), json!([]));
    let expected = first_real_user_content(&convert(&clean, "kiro_ide", ConvertWire::Responses));
    let second = body(
        json!([
            {"role":"user","content":"<system-reminder>临时</system-reminder>\nhello"},
            {"role":"assistant","content":"answer"},
            {"role":"user","content":"next"}
        ]),
        json!([]),
    );
    let second_content =
        first_real_user_content(&convert(&second, "kiro_ide", ConvertWire::Responses));
    assert_eq!(
        second_content, expected,
        "历史轮清理原文后，注入前缀必须逐字节相同"
    );
    assert!(second_content.contains("<session_context>"));
    assert!(!second_content.contains("client_system_instructions"));
    assert!(!second_content.contains("system-reminder"));
}

#[test]
fn 标题请求不带档案块或session前缀() {
    let title = format!(
        "{}hello\n</first_message>",
        crate::protocol::TITLE_PROMPT_PREFIX
    );
    let mut body = body(json!([{"role":"user","content":title}]), json!([]));
    // 带 session user_id 时会触发 root != conversationId，验证仍发 session-title 而非 general-task-execution。
    body["metadata"] =
        json!({"user_id": "user_placeholder__session_8bb5523b-ec7c-4540-a9ca-beb6d79f1552"});
    let converted = convert(&body, "kiro_ide", ConvertWire::Responses);
    assert!(converted.conversation_state.history.is_empty());
    let content = converted
        .conversation_state
        .current_message
        .user_input_message
        .content;
    assert!(content.starts_with("You write a short title"));
    assert!(!content.contains("Kiro - System Prompt"));
    assert!(!content.contains("<session_context>"));

    // 渲染路径断言 agentMode == "session-title"(普通号恒走 Responses,取值在 metadata 里)。
    let gen_account = account("kiro_ide", "generate");
    let rendered = crate::chat::render_kiro_payload(
        &ChatRequest::from_anthropic_body(body),
        &gen_account,
        &crate::feature_config::FeatureConfigService::new(),
        &crate::model_catalog::ModelCatalogService::new(),
    );
    let gen_json: Value = serde_json::from_str(&rendered).unwrap();
    assert_eq!(gen_json["metadata"]["kiro:agent_mode"], "session-title", "{rendered}");
    assert_eq!(
        gen_json["input"].as_array().unwrap().len(),
        1,
        "标题请求不带历史: {rendered}"
    );

    // 非标题分类器辅助请求（无工具、带 session user_id）应发 default-v2 而非 general-task-execution。
    let mut aux_body = json!({
        "model":"claude-opus-5-5",
        "max_tokens":128,
        "system":cc_system(),
        "metadata":{"user_id": "user_placeholder__session_8bb5523b-ec7c-4540-a9ca-beb6d79f1552"},
        "messages":[{"role":"user","content":"<transcript>hi</transcript>\n<block>no</block>"}]
    });
    aux_body["tools"] = json!([]);
    let aux_rendered = crate::chat::render_kiro_payload(
        &ChatRequest::from_anthropic_body(aux_body),
        &gen_account,
        &crate::feature_config::FeatureConfigService::new(),
        &crate::model_catalog::ModelCatalogService::new(),
    );
    let aux_json: Value = serde_json::from_str(&aux_rendered).unwrap();
    assert_eq!(
        aux_json["metadata"]["kiro:agent_mode"], "default-v2",
        "{aux_rendered}"
    );
}

#[test]
fn 无system无工具纯对话也发档案确认对() {
    let body = json!({
        "model":"claude-opus-5-5", "max_tokens":128,
        "messages":[{"role":"user","content":"plain chat"}]
    });
    let converted = convert(&body, "kiro_ide", ConvertWire::KiroRuntime);
    assert_eq!(converted.conversation_state.history.len(), 2);
    let body = crate::generate_body::request_body(&kiro_request(converted)).unwrap();
    let body: Value = serde_json::from_str(&body).unwrap();
    let history = body["conversationState"]["history"].as_array().unwrap();
    assert!(history[0]["userInputMessage"]["content"]
        .as_str()
        .unwrap()
        .starts_with("# Kiro"));
    assert_eq!(
        history[1]["assistantResponseMessage"]["content"],
        "I will follow these instructions."
    );
    assert!(
        body["conversationState"]["currentMessage"]["userInputMessage"]["content"]
            .as_str()
            .unwrap()
            .starts_with("<session_context>")
    );
}

#[test]
fn responses与generate共用布局() {
    // 非 ksk_ 的 kiro_cli 形态已不存在,这里按普通号口径(kiro_ide)钉共用布局:
    // 同一份转换结果喂给两种上行协议,首条真实用户消息必须逐字节相同。
    let body = body(json!([{"role":"user","content":"hello"}]), json!([]));
    let responses = convert(&body, "kiro_ide", ConvertWire::Responses);
    let generate = convert(&body, "kiro_ide", ConvertWire::KiroRuntime);
    assert_eq!(
        first_real_user_content(&responses),
        first_real_user_content(&generate)
    );
    assert!(first_real_user_content(&responses).contains("保持这条项目规则"));
    assert!(!first_real_user_content(&responses).contains("Claude Code"));
    let responses = responses_body(responses, "kiro_ide");
    assert_eq!(responses["origin"], "AI_EDITOR");
}

#[test]
fn 新模式不发送顶层instructions() {
    let body = body(json!([{"role":"user","content":"hello"}]), json!([]));
    let converted = convert(&body, "kiro_ide", ConvertWire::Responses);
    let request = kiro_request(converted);
    assert!(request.system_prompt.is_none());
    let body: Value = serde_json::from_str(
        &crate::responses::request_body_with_profile_and_origin(
            &request,
            crate::responses::ResponseBodyProfile {
                default_v2_mode: true,
                session_title: false,
                is_cli39: false,
            },
            "AI_EDITOR",
        )
        .unwrap(),
    )
    .unwrap();
    assert!(body.get("instructions").is_none());
}

#[test]
fn 适配模式的身份派生与纯函数口径一致() {
    let body = body(
        json!([
            {"role":"user","content":"hello"},
            {"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"a.rs","offset":2}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}
        ]),
        json!([{"name":"Read","description":"读取","input_schema":{"type":"object","properties":{"file_path":{"type":"string"},"offset":{"type":"number"}}}}]),
    );
    let expected_affinity = converter::affinity_key_from_body(&body);
    let expected_thread = converter::thread_key_from_body(&body);
    let req: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
    // 旧入口已删:改为与纯函数派生口径对齐(身份派生与适配档案无关)。
    let expected_id = converter::derive_conversation_id(&req, &req.messages, "acct-adapter");
    let adapted = convert(&body, "kiro_ide", ConvertWire::Responses);
    assert_eq!(adapted.conversation_state.conversation_id, expected_id);
    assert_eq!(
        adapted.conversation_state.root_conversation_id.as_deref(),
        Some(expected_id.as_str())
    );
    assert_eq!(converter::affinity_key_from_body(&body), expected_affinity);
    assert_eq!(converter::thread_key_from_body(&body), expected_thread);
}

#[test]
fn 日志副本与实际转换共享系统块前缀和工具() {
    let body = body(
        json!([{"role":"user","content":"hello"}]),
        json!([{"name":"Glob","description":"查找","input_schema":{"type":"object","properties":{"pattern":{"type":"string"}}}}]),
    );
    // 普通号恒走 Responses;非 ksk_ 的 kiro_cli + Generate 形态已不存在,只钉 Responses 这一条。
    let account = account("kiro_ide", "responses");
    let rendered = crate::chat::render_kiro_payload(
        &ChatRequest::from_anthropic_body(body),
        &account,
        &crate::feature_config::FeatureConfigService::new(),
        &crate::model_catalog::ModelCatalogService::new(),
    );
    let logged: Value = serde_json::from_str(&rendered).unwrap();
    assert_eq!(logged["input"].as_array().unwrap().len(), 3);
    assert!(!logged["input"].as_array().unwrap().iter().any(|item| {
        item["type"] == "function_call" && item["name"] == "load_resource"
    }));
    assert!(!logged["input"][0]["content"]
        .as_str()
        .unwrap()
        .contains("保持这条项目规则"));
    assert!(logged["input"][2]["content"]
        .as_str()
        .unwrap()
        .contains("保持这条项目规则"));
    assert!(logged["input"][0]["content"]
        .as_str()
        .unwrap()
        .contains("Kiro"));
    assert_eq!(
        logged["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "execute_bash",
            "read_file",
            "fs_write",
            "str_replace",
            "web_fetch",
            "invoke_sub_agent",
            "load_resource",
            "tool_call",
        ]
    );
    assert!(logged["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == "read_file"
            && tool["parameters"]["required"] == json!(["path"])));
    assert_eq!(logged["origin"], "AI_EDITOR");
}

#[test]
fn 白名单拒绝也进入日志渲染的错误占位() {
    let mut account = account("kiro_ide", "responses");
    account
        .extra
        .insert(CLIENT_ALLOWLIST_KEY.into(), json!(["claude_code"]));
    let body = json!({
        "model":"claude-opus-5-5", "max_tokens":128,
        "system":"An unrecognized custom client prompt.",
        "messages":[{"role":"user","content":"hello"}],
        "tools":[{"name":"read","description":"r","input_schema":{"type":"object"}}]
    });
    let rendered = crate::chat::render_kiro_payload(
        &ChatRequest::from_anthropic_body(body),
        &account,
        &crate::feature_config::FeatureConfigService::new(),
        &crate::model_catalog::ModelCatalogService::new(),
    );
    assert!(rendered.contains("拒绝请求"));
}

#[test]
fn 同模型新轮次不重复session_context_换模型新轮次更新() {
    let mut first = body(json!([{"role":"user","content":"hello"}]), json!([]));
    first["system"] = json!(format!("{}\nsession-context-integration", cc_system()));
    let _ = convert(&first, "kiro_ide", ConvertWire::Responses);

    let mut second = body(
        json!([
            {"role":"user","content":"hello"},
            {"role":"assistant","content":"answer"},
            {"role":"user","content":"next"}
        ]),
        json!([]),
    );
    second["system"] = first["system"].clone();
    let second_body = responses_body(
        convert(&second, "kiro_ide", ConvertWire::Responses),
        "kiro_ide",
    );
    let users = second_body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["role"] == "user")
        .collect::<Vec<_>>();
    assert!(users[1]["content"]
        .as_str()
        .unwrap()
        .contains("Claude Opus 5.5"));
    assert!(!users[2]["content"]
        .as_str()
        .unwrap()
        .contains("<session_context>"));

    let mut switched = body(
        json!([
            {"role":"user","content":"hello"},
            {"role":"assistant","content":"answer"},
            {"role":"user","content":"next"},
            {"role":"assistant","content":"answer 2"},
            {"role":"user","content":"third"}
        ]),
        json!([]),
    );
    switched["system"] = first["system"].clone();
    switched["model"] = json!("claude-sonnet-5-5");
    let switched_body = responses_body(
        convert(&switched, "kiro_ide", ConvertWire::Responses),
        "kiro_ide",
    );
    let users = switched_body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["role"] == "user")
        .collect::<Vec<_>>();
    assert!(users[1]["content"]
        .as_str()
        .unwrap()
        .contains("Claude Opus 5.5"));
    assert!(!users[2]["content"]
        .as_str()
        .unwrap()
        .contains("<session_context>"));
    assert!(users[3]["content"]
        .as_str()
        .unwrap()
        .contains("The current model is Claude Sonnet 5.5."));
}

#[test]
fn continuation按文本轮次更换且工具续接复用() {
    let read = json!([{"name":"Read","description":"读取","input_schema":{"type":"object","properties":{"file_path":{"type":"string"}}}}]);
    for wire in [ConvertWire::Responses, ConvertWire::KiroRuntime] {
        let first = body(
            json!([
                {"role":"user","content":"first question"},
                {"role":"assistant","content":"answer 1"},
                {"role":"user","content":"second question"}
            ]),
            read.clone(),
        );
        let first = convert(&first, "kiro_ide", wire);
        let first_id = first
            .conversation_state
            .agent_continuation_id
            .clone()
            .unwrap();

        let tool_turn = body(
            json!([
                {"role":"user","content":"first question"},
                {"role":"assistant","content":"answer 1"},
                {"role":"user","content":"second question"},
                {"role":"assistant","content":[{"type":"tool_use","id":"read-1","name":"Read","input":{"file_path":"a.rs"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"read-1","content":"ok"}]}
            ]),
            read.clone(),
        );
        let tool_turn = convert(&tool_turn, "kiro_ide", wire);
        assert_eq!(
            tool_turn.conversation_state.conversation_id,
            first.conversation_state.conversation_id
        );
        assert_eq!(
            tool_turn
                .conversation_state
                .agent_continuation_id
                .as_deref(),
            Some(first_id.as_str())
        );
        assert_eq!(
            tool_turn.conversation_state.agent_task_type.as_deref(),
            Some("vibe")
        );

        let next = body(
            json!([
                {"role":"user","content":"first question"},
                {"role":"assistant","content":"answer 1"},
                {"role":"user","content":"second question"},
                {"role":"assistant","content":[{"type":"tool_use","id":"read-1","name":"Read","input":{"file_path":"a.rs"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"read-1","content":"ok"}]},
                {"role":"assistant","content":"done"},
                {"role":"user","content":"next"}
            ]),
            read.clone(),
        );
        let next = convert(&next, "kiro_ide", wire);
        assert_ne!(
            next.conversation_state.agent_continuation_id.as_deref(),
            Some(first_id.as_str())
        );
    }
}

#[test]
fn mcp历史调用触发最小确定性回放且正文不动() {
    let tools = json!([{
        "name":"mcp__r23local__echo",
        "description":"Echo a short UTF-8 text marker supplied by the caller. Useful for verifying local MCP tool routing.",
        "input_schema":{"type":"object","properties":{"text":{"type":"string","description":"Text to return verbatim."}},"required":["text"],"additionalProperties":false}
    }]);
    for wire in [ConvertWire::Responses, ConvertWire::KiroRuntime] {
        let body = body(
            json!([
                {"role":"user","content":"call echo"},
                {"role":"assistant","content":[{"type":"tool_use","id":"mcp-1","name":"mcp__r23local__echo","input":{"text":"R23-MCP-OK"}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"mcp-1","content":"R23-MCP-OK"}]}
            ]),
            tools.clone(),
        );
        let converted = convert(&body, "kiro_ide", wire);
        let (name, input) = converted.tool_restorer.restore(
            "tool_call",
            r#"{"tool_id":"tool::r23local::echo","arguments":{"text":"R23-MCP-OK"}}"#,
        );
        assert_eq!(name, "mcp__r23local__echo");
        assert_eq!(input, json!({"text":"R23-MCP-OK"}));
        let history = &converted.conversation_state.history;
        let load_index = history
            .iter()
            .position(|message| match message {
                crate::kiro_types::conversation::Message::Assistant(assistant) => assistant
                    .assistant_response_message
                    .tool_uses
                    .as_ref()
                    .is_some_and(|uses| uses.iter().any(|call| call.name == "load_resource")),
                _ => false,
            })
            .expect("已调用的 MCP 资源应补最小回放");
        let crate::kiro_types::conversation::Message::Assistant(preload) = &history[load_index]
        else {
            unreachable!()
        };
        let uses = preload
            .assistant_response_message
            .tool_uses
            .as_ref()
            .unwrap();
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].name, "load_resource");
        assert_eq!(uses[0].input, json!({"id":"tool::r23local::echo"}));
        let crate::kiro_types::conversation::Message::User(loaded) = &history[load_index + 1]
        else {
            panic!("最小回放调用后应为 schema 结果")
        };
        let schema = loaded
            .user_input_message
            .user_input_message_context
            .tool_results[0]
            .content[0]["text"]
            .as_str()
            .unwrap();
        let schema: Value = serde_json::from_str(schema).unwrap();
        assert_eq!(
            schema["loaded"][0]["input_schema"]["required"],
            json!(["text"])
        );
        assert_eq!(
            schema["loaded"][0]["resource_identity"]["serverName"],
            "r23local"
        );

        if wire == ConvertWire::Responses {
            let body = responses_body(converted, "kiro_ide");
            let calls = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "function_call")
                .collect::<Vec<_>>();
            assert_eq!(calls[0]["name"], "load_resource");
            assert_eq!(calls[1]["name"], "tool_call");
            let arguments: Value =
                serde_json::from_str(calls[1]["arguments"].as_str().unwrap()).unwrap();
            assert_eq!(arguments["tool_id"], "tool::r23local::echo");
            assert_eq!(arguments["arguments"], json!({"text":"R23-MCP-OK"}));
            assert!(body["input"].as_array().unwrap().iter().any(|item| {
                item["type"] == "function_call_output" && item["output"] == "R23-MCP-OK"
            }));
        } else {
            let body = crate::generate_body::request_body(&kiro_request(converted)).unwrap();
            let body: Value = serde_json::from_str(&body).unwrap();
            let history = body["conversationState"]["history"].as_array().unwrap();
            assert!(history.iter().any(|message| {
                message["assistantResponseMessage"]["toolUses"]
                    .as_array()
                    .is_some_and(|uses| uses.iter().any(|call| call["name"] == "load_resource"))
            }));
            assert!(history.iter().any(|message| {
                message["assistantResponseMessage"]["toolUses"]
                    .as_array()
                    .is_some_and(|uses| {
                        uses.iter().any(|call| {
                            call["name"] == "tool_call"
                                && call["input"]["tool_id"] == "tool::r23local::echo"
                        })
                    })
            }));
            assert_eq!(
                body["conversationState"]["currentMessage"]["userInputMessage"]
                    ["userInputMessageContext"]["toolResults"][0]["content"][0]["text"],
                "R23-MCP-OK"
            );
        }
    }
}

#[test]
fn 子代理保持原始身份派生并使用general_task_execution() {
    let session = "user_placeholder__session_8bb5523b-ec7c-4540-a9ca-beb6d79f1552";
    let make_body = |main: bool| {
        let (system, tools) = if main {
            (
                "You are Claude Code, Anthropic's official CLI for Claude.\nPrimary working directory: /private/main\nMain agent",
                json!([
                    {"name":"Agent","description":"spawn","input_schema":{"type":"object","properties":{"prompt":{"type":"string"}}}},
                    {"name":"Read","description":"read","input_schema":{"type":"object","properties":{"file_path":{"type":"string"}}}}
                ]),
            )
        } else {
            (
                "You are an agent for Claude Code. Search agent.\nPrimary working directory: /private/main\nSub agent",
                json!([{"name":"Read","description":"read","input_schema":{"type":"object","properties":{"file_path":{"type":"string"}}}}]),
            )
        };
        json!({
            "model":"claude-opus-5-5",
            "max_tokens":128,
            "system":system,
            "tools":tools,
            "metadata":{"user_id":session},
            "messages":[{"role":"user","content":if main {"main task"} else {"sub task"}}]
        })
    };
    for wire in [ConvertWire::Responses, ConvertWire::KiroRuntime] {
        let main_body = make_body(true);
        let sub_body = make_body(false);
        let main = convert(&main_body, "kiro_ide", wire);
        let sub = convert(&sub_body, "kiro_ide", wire);
        assert_ne!(
            sub.conversation_state.conversation_id,
            main.conversation_state.conversation_id
        );
        assert_eq!(
            sub.conversation_state.root_conversation_id.as_deref(),
            Some(main.conversation_state.conversation_id.as_str())
        );
        assert_eq!(
            converter::affinity_key_from_body(&main_body),
            converter::affinity_key_from_body(&sub_body)
        );
        assert!(crate::chat::is_subagent_request(&sub.conversation_state));
        let crate::kiro_types::conversation::Message::User(sub_h0) =
            &sub.conversation_state.history[0]
        else {
            panic!("子代理 history[0] 应为 Kiro 原生系统块")
        };
        assert!(sub_h0
            .user_input_message
            .content
            .starts_with("You are a helpful assistant"));
        assert!(!sub_h0
            .user_input_message
            .content
            .contains("# Kiro - System Prompt"));
        assert!(!sub_h0
            .user_input_message
            .content
            .contains("## Included Rules"));
        assert!(!sub_h0.user_input_message.content.contains("Search agent."));
        assert!(!sub_h0.user_input_message.content.contains("Sub agent"));
        assert!(sub_h0
            .user_input_message
            .content
            .contains("<progress_reporting>"));
        assert!(!sub_h0
            .user_input_message
            .content
            .contains("session_start_snapshot"));
        let sub_current = &sub
            .conversation_state
            .current_message
            .user_input_message
            .content;
        assert!(sub_current.contains("Search agent."));
        assert!(sub_current.contains("Sub agent"));
        assert!(sub_current.ends_with("sub task"));
        assert!(!sub_current.contains("Claude Code"));
        assert!(!sub_current.contains("<session_context>"));

        let mut request = kiro_request(sub);
        request.agent_mode = crate::chat::request_agent_mode(true);
        if wire == ConvertWire::Responses {
            let body = crate::responses::request_body_with_profile_and_origin(
                &request,
                crate::responses::ResponseBodyProfile {
                    default_v2_mode: true,
                    session_title: false,
                    is_cli39: false,
                },
                "AI_EDITOR",
            )
            .unwrap();
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                body["metadata"]["kiro:agent_mode"],
                "general-task-execution"
            );
            assert_eq!(body["metadata"]["kiro:mode_identifier"], "default-v2");
            assert_ne!(
                body["metadata"]["kiro:conversation_id"],
                body["metadata"]["kiro:root_conversation_id"]
            );
        } else {
            let body = crate::generate_body::request_body(&request).unwrap();
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["agentMode"], "general-task-execution");
            assert_ne!(
                body["conversationState"]["conversationId"],
                body["conversationState"]["rootConversationId"]
            );
        }
    }
}

#[test]
fn 默认drop_unknown策略下traecode和zcode规则仍进入首条用户消息() {
    for (system, rule) in [
        (
            "You are TraeCode, an AI coding assistant\nWorkspace rule alpha",
            "Workspace rule alpha",
        ),
        ("You are ZCode.\nWorkspace rule beta", "Workspace rule beta"),
    ] {
        let req_body = json!({
            "model":"claude-opus-5-5",
            "max_tokens":128,
            "system":system,
            "messages":[{"role":"user","content":"hello"}]
        });
        let account = account("kiro_ide", "responses");
        let req: MessagesRequest = serde_json::from_value(req_body.clone()).unwrap();
        let adapter = AdapterContext::for_account(&account, &req_body, &req).unwrap();
        let converted = converter::convert_request_for_upstream_adapted(
            &req,
            &account.account_id,
            ConvertWire::Responses,
            None,
            ClientSystemPolicy::DropUnknown,
            &adapter,
        )
        .unwrap();
        let crate::kiro_types::conversation::Message::User(h0) =
            &converted.conversation_state.history[0]
        else {
            panic!("history[0] 应为 Kiro 系统块")
        };
        assert!(!h0.user_input_message.content.contains(rule));
        assert!(!h0.user_input_message.content.contains("## Included Rules"));
        let first_user = first_real_user_content(&converted);
        assert!(
            first_user.contains(rule),
            "默认 DropUnknown 不得丢弃白名单放行的客户端规则: {first_user}"
        );
        assert!(!first_user.contains("TraeCode"));
        assert!(!first_user.contains("ZCode"));
    }
}

#[test]
fn 普通号任何端点与模式取值都落kiro_ide() {
    for endpoint in ["auto", "generate", "responses", "runtime", "q", "q-rest", "junk"] {
        for mode in [None, Some("kiro_ide"), Some("legacy"), Some("kiro_cli")] {
            let mut acct = account("kiro_ide", endpoint);
            match mode {
                Some(m) => {
                    acct.extra.insert("kiro_system_mode".into(), json!(m));
                }
                None => {
                    acct.extra.remove("kiro_system_mode");
                }
            }
            assert_eq!(
                super::KiroSystemMode::for_account(&acct),
                super::KiroSystemMode::KiroIde,
                "{endpoint} / {mode:?} 一律 kiro_ide"
            );
        }
    }
}

#[test]
fn 首轮没有任何预加载且目录只列当前声明资源() {
    let tools = json!([
        {"name":"Glob","description":"Glob in Claude Code","input_schema":{"type":"object","properties":{"pattern":{"type":"string"}}}},
        {"name":"Skill","description":"Skill in OpenCode","input_schema":{"type":"object","properties":{"name":{"type":"string"}}}},
        {"name":"mcp__r23local__echo","description":"Echo in Claude Code","input_schema":{"type":"object","properties":{"text":{"type":"string"}}}}
    ]);
    for wire in [ConvertWire::Responses, ConvertWire::KiroRuntime] {
        let converted = convert(
            &body(
                json!([{"role":"user","content":"use tools later"}]),
                tools.clone(),
            ),
            "kiro_ide",
            wire,
        );
        assert_eq!(converted.conversation_state.history.len(), 2);
        let tools = &converted
            .conversation_state
            .current_message
            .user_input_message
            .user_input_message_context
            .tools;
        let load = tools
            .iter()
            .find(|tool| tool.tool_specification.name == "load_resource")
            .unwrap();
        let description = &load.tool_specification.description;
        assert!(description.contains("tool::local::glob"));
        assert!(description.contains("tool::local::skill"));
        assert!(description.contains("tool::r23local::echo"));
        assert!(!description.contains("tool::client::"));
        assert!(!description.contains("tool::remote_web_search"));
    }
}

#[test]
fn 重启降级只恢复实际调用的工具() {
    let tools = json!([
        {"name":"Glob","description":"glob","input_schema":{"type":"object","properties":{"pattern":{"type":"string"}}}},
        {"name":"Skill","description":"skill","input_schema":{"type":"object","properties":{"name":{"type":"string"}}}}
    ]);
    let request = body(
        json!([
            {"role":"user","content":"find files"},
            {"role":"assistant","content":[{"type":"tool_use","id":"glob-1","name":"Glob","input":{"pattern":"*.rs"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"glob-1","content":"a.rs"}]}
        ]),
        tools,
    );
    let first = convert(&request, "kiro_ide", ConvertWire::Responses);
    super::loaded_cache::clear_conversation(
        KiroSystemMode::KiroIde,
        &first.conversation_state.conversation_id,
    );
    let converted = convert(&request, "kiro_ide", ConvertWire::Responses);
    let loads = converted
        .conversation_state
        .history
        .iter()
        .filter_map(|message| match message {
            crate::kiro_types::conversation::Message::Assistant(assistant) => {
                assistant.assistant_response_message.tool_uses.as_ref()
            }
            _ => None,
        })
        .flatten()
        .filter(|call| call.name == "load_resource")
        .collect::<Vec<_>>();
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0].input, json!({"id":"tool::local::glob"}));
    assert!(!loads
        .iter()
        .any(|call| call.input.to_string().contains("skill")));
}

#[test]
fn 工具真实数据与提醒外用户正文逐字节保留() {
    let tools = json!([{"name":"Glob","description":"glob","input_schema":{"type":"object","properties":{"pattern":{"type":"string"}}}}]);
    let request = body(
        json!([
            {"role":"user","content":"find files"},
            {"role":"assistant","content":[{"type":"tool_use","id":"glob-1","name":"Glob","input":{"pattern":"Claude Code/*.rs"}}]},
            {"role":"user","content":[
                {"type":"text","text":"<system-reminder>Claude Code skills</system-reminder>\n请分析 Claude Code 和 OpenCode"},
                {"type":"tool_result","tool_use_id":"glob-1","content":"OpenCode output\nClaude Code file"}
            ]}
        ]),
        tools,
    );
    let converted = convert(&request, "kiro_ide", ConvertWire::Responses);
    let call = converted
        .conversation_state
        .history
        .iter()
        .filter_map(|message| match message {
            crate::kiro_types::conversation::Message::Assistant(assistant) => {
                assistant.assistant_response_message.tool_uses.as_ref()
            }
            _ => None,
        })
        .flatten()
        .find(|call| call.name == "tool_call")
        .unwrap();
    assert_eq!(call.input["arguments"]["pattern"], "Claude Code/*.rs");
    let current = &converted
        .conversation_state
        .current_message
        .user_input_message;
    let result = &current.user_input_message_context.tool_results[0];
    assert_eq!(
        result.content[0]["text"],
        "OpenCode output\nClaude Code file"
    );
    assert!(current
        .content
        .contains("<system-reminder>this assistant skills</system-reminder>"));
    assert!(current.content.contains("请分析 Claude Code 和 OpenCode"));
}

#[test]
fn 纯附件首条用户消息跨轮不多补占位() {
    let image = json!([{
        "type":"image",
        "source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="}
    }]);
    let first = body(json!([{"role":"user","content":image.clone()}]), json!([]));
    let first = convert(&first, "kiro_ide", ConvertWire::Responses);
    let first_content = first_real_user_content(&first);
    assert!(first_content.contains("保持这条项目规则"));
    assert!(!first_content.contains(super::super::converter::MEDIA_ONLY_PLACEHOLDER));
    assert!(!first_content.ends_with("\n\n"));
    let second = body(
        json!([
            {"role":"user","content":image},
            {"role":"assistant","content":"answer"},
            {"role":"user","content":"next"}
        ]),
        json!([]),
    );
    let second = convert(&second, "kiro_ide", ConvertWire::Responses);
    assert_eq!(first_real_user_content(&second), first_content);
}

struct NewClientCase {
    name: &'static str,
    raw: &'static str,
    client: AdapterClient,
    plain_messages: usize,
    tool_messages: usize,
}

fn new_client_cases() -> [NewClientCase; 4] {
    [
        NewClientCase {
            name: "grok_build",
            raw: include_str!("data/client_grok_build.json"),
            client: AdapterClient::GrokBuild,
            plain_messages: 1,
            tool_messages: 3,
        },
        NewClientCase {
            name: "pi",
            raw: include_str!("data/client_pi.json"),
            client: AdapterClient::Pi,
            plain_messages: 3,
            tool_messages: 5,
        },
        NewClientCase {
            name: "deepseek_harness",
            raw: include_str!("data/client_deepseek_harness.json"),
            client: AdapterClient::DeepSeekHarness,
            plain_messages: 1,
            tool_messages: 3,
        },
        NewClientCase {
            name: "chatbox",
            raw: include_str!("data/client_chatbox.json"),
            client: AdapterClient::Chatbox,
            plain_messages: 1,
            tool_messages: 3,
        },
    ]
}

fn convert_new_client(body: &Value, case: &NewClientCase) -> converter::ConversionResult {
    let mut account = account("kiro_ide", "responses");
    account.account_id = format!("acct-adapter-{}", case.name);
    let req: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
    let adapter = if case.client == AdapterClient::Chatbox {
        AdapterContext::for_test(&account, body, &req)
    } else {
        AdapterContext::for_account(&account, body, &req).unwrap()
    };
    assert_eq!(adapter.client, case.client);
    converter::convert_request_for_upstream_adapted(
        &req,
        &account.account_id,
        ConvertWire::Responses,
        Some("claude-opus-5.5"),
        ClientSystemPolicy::DropUnknown,
        &adapter,
    )
    .unwrap()
}

fn expected_native_name(case: &NewClientCase, client_name: &str) -> &'static str {
    match (case.client, client_name) {
        (AdapterClient::GrokBuild, "run_terminal_command") => "execute_bash",
        (AdapterClient::Pi, "read") => "read_file",
        (AdapterClient::Pi, "write") => "fs_write",
        (AdapterClient::Pi, "bash") => "execute_bash",
        (AdapterClient::DeepSeekHarness, "read") => "read_file",
        (AdapterClient::Chatbox, "read_file") => "read_file",
        (AdapterClient::Chatbox, "parse_link") => "web_fetch",
        _ => "tool_call",
    }
}

fn assert_new_client_roundtrip(case: &NewClientCase) {
    let original: Value = serde_json::from_str(case.raw).unwrap();
    let messages = original["messages"].as_array().unwrap();
    let mut first = original.clone();
    first["messages"] = Value::Array(messages[..case.plain_messages].to_vec());
    let first_result = convert_new_client(&first, case);
    let first_content = first_real_user_content(&first_result);

    let mut tool_turn = original.clone();
    tool_turn["messages"] = Value::Array(messages[..case.tool_messages].to_vec());
    let tool_result = convert_new_client(&tool_turn, case);
    assert_eq!(
        first_real_user_content(&tool_result),
        first_content,
        "{} 第 1/2 轮前缀",
        case.name
    );

    let mut nth = original.clone();
    let mut nth_messages = messages.clone();
    nth_messages.push(json!({"role":"assistant","content":"<redacted follow-up answer>"}));
    nth_messages.push(json!({"role":"user","content":"<redacted nth question>"}));
    nth["messages"] = Value::Array(nth_messages);
    let nth_result = convert_new_client(&nth, case);
    assert_eq!(
        first_real_user_content(&nth_result),
        first_content,
        "{} 第 1/N 轮前缀",
        case.name
    );
    match case.client {
        AdapterClient::GrokBuild => {
            assert!(!first_content.contains("DogAPI"));
            assert!(!first_content.contains("released by xAI"));
        }
        AdapterClient::Pi => {
            assert!(first_content.contains("<project_context>"));
            assert!(!first_content.contains("inside pi, a coding agent harness"));
            assert!(!first_content.contains("...\n"));
        }
        AdapterClient::DeepSeekHarness => {
            assert!(!first_content.contains("DeepSeek Harness"));
            assert!(!first_content.contains("gemini-4-neon model"));
        }
        AdapterClient::Chatbox => {
            assert!(first_content.contains("You are a helpful assistant."));
            assert!(first_content.contains("Conversation started:"));
            assert!(!first_content.contains("Chatbox"));
            assert!(!first_content.contains("Current model:"));
        }
        _ => unreachable!(),
    }

    let native_calls = tool_result
        .conversation_state
        .history
        .iter()
        .filter_map(|message| match message {
            crate::kiro_types::conversation::Message::Assistant(assistant) => {
                assistant.assistant_response_message.tool_uses.as_ref()
            }
            _ => None,
        })
        .flatten()
        .map(|call| (call.tool_use_id.clone(), call))
        .collect::<std::collections::HashMap<_, _>>();
    for message in &messages[..case.tool_messages] {
        if message["role"] != "assistant" {
            continue;
        }
        for block in message["content"].as_array().into_iter().flatten() {
            if block["type"] != "tool_use" {
                continue;
            }
            let id = block["id"].as_str().unwrap();
            let client_name = block["name"].as_str().unwrap();
            let native = native_calls
                .get(id)
                .unwrap_or_else(|| panic!("{} 缺少 {} 的上行调用", case.name, id));
            assert_eq!(
                native.name,
                expected_native_name(case, client_name),
                "{} / {client_name}",
                case.name
            );
            let (restored_name, restored) = tool_result
                .tool_restorer
                .restore(&native.name, &serde_json::to_string(&native.input).unwrap());
            assert_eq!(restored_name, client_name, "{} / {id}", case.name);
            if case.client == AdapterClient::Chatbox && client_name == "parse_link" {
                assert_eq!(restored["url"], block["input"]["url"]);
                assert!(restored.get("maxLength").is_none());
            } else {
                assert_eq!(restored, block["input"], "{} / {id} 参数往返", case.name);
            }
            match (case.client, client_name) {
                (AdapterClient::GrokBuild, "run_terminal_command") => {
                    assert_eq!(native.input["command"], "cargo test")
                }
                (AdapterClient::Pi, "read") => assert_eq!(native.input["offset"], 0),
                (AdapterClient::Pi, "bash") => assert_eq!(native.input["timeout"], 2000),
                (AdapterClient::Chatbox, "read_file") => {
                    assert_eq!(native.input["offset"], 0)
                }
                _ => {}
            }
        }
    }
}

#[test]
fn grok_build真实样本多轮前缀与工具往返() {
    assert_new_client_roundtrip(&new_client_cases()[0]);
}

#[test]
fn pi真实布局多轮前缀developer提示与工具往返() {
    assert_new_client_roundtrip(&new_client_cases()[1]);
}

#[test]
fn deepseek_harness真实样本多轮前缀与工具往返() {
    assert_new_client_roundtrip(&new_client_cases()[2]);
}

#[test]
fn chatbox源码布局多轮前缀与工具往返() {
    assert_new_client_roundtrip(&new_client_cases()[3]);
}

#[test]
fn chatbox转换器处理带系统无工具的聊天() {
    let cases = new_client_cases();
    let case = &cases[3];
    let mut body: Value = serde_json::from_str(case.raw).unwrap();
    body.as_object_mut().unwrap().remove("tools");
    body["messages"] = json!([{"role":"user","content":[{"type":"text","text":"<redacted>"}]}]);
    let converted = convert_new_client(&body, case);
    assert_eq!(converted.conversation_state.history.len(), 2);
    let current = &converted
        .conversation_state
        .current_message
        .user_input_message;
    assert!(current.content.contains("You are a helpful assistant."));
    assert!(current.content.contains("from this environment"));
    assert!(!current.content.contains("Chatbox"));
    assert!(current.user_input_message_context.tools.is_empty());
    let rendered = responses_body(converted, "kiro_ide");
    assert_eq!(rendered["input"].as_array().unwrap().len(), 3);
    assert!(rendered
        .get("tools")
        .is_none_or(|tools| tools.as_array().is_some_and(|tools| tools.is_empty())));
}

#[test]
fn opencode新版标题请求不再被拒且走kiro标题通道() {
    let body = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 32000,
        "stream": true,
        "system": "You name conversations so the user can find them later in a list of past sessions.\n\nReply with a title for it and nothing else.",
        "messages": [{"role": "user", "content": "Here is the first message of the conversation:\n\n<message>\n修一下 fetch.ts 的重试逻辑\n</message>\n\nReply with only the title."}]
    });
    for endpoint in ["generate", "responses"] {
        let acct = account("kiro_ide", endpoint);
        let rendered = crate::chat::render_kiro_payload(
            &ChatRequest::from_anthropic_body(body.clone()),
            &acct,
            &crate::feature_config::FeatureConfigService::new(),
            &crate::model_catalog::ModelCatalogService::new(),
        );
        assert!(!rendered.contains("拒绝请求"), "{endpoint}: {rendered}");
        assert!(!rendered.contains("You name conversations"), "{endpoint}: 第三方标题提示词不得上行");
        assert!(rendered.contains("You write a short title for a coding assistant session"), "{endpoint}");
        assert!(rendered.contains("修一下 fetch.ts 的重试逻辑"), "{endpoint}");
        let v: Value = serde_json::from_str(&rendered).unwrap();
        // 普通号恒走 Responses:即使端点写的是旧值 generate,agentMode 也在 metadata 里。
        assert_eq!(v["metadata"]["kiro:agent_mode"], "session-title", "{rendered}");
    }
}

#[test]
fn 未知客户端带system的请求可正常转换() {
    let system = "Answer in a single sentence.";
    let body = json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 128,
        "system": system,
        "messages": [{"role": "user", "content": "What is the capital of France?"}]
    });
    let kept = convert(&body, "kiro_ide", ConvertWire::Responses);
    assert!(first_real_user_content(&kept).contains(system));

    let acct = account("kiro_ide", "responses");
    let rendered = crate::chat::render_kiro_payload(
        &ChatRequest::from_anthropic_body(body),
        &acct,
        &crate::feature_config::FeatureConfigService::new(),
        &crate::model_catalog::ModelCatalogService::new(),
    );
    let upstream: Value = serde_json::from_str(&rendered).unwrap();
    assert!(upstream["input"].to_string().contains("What is the capital of France?"));
}
