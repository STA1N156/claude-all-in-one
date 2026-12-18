//! R23 脱敏首包 golden；动态 ID、工作区和延迟资源目录归一后逐项比较。

use gw_core::account::Account;
use gw_core::clients::ClientSystemPolicy;
use serde_json::{json, Value};

use super::{AdapterContext, IdeVersion, KiroSystemMode};
use crate::anthropic_types::MessagesRequest;
use crate::client_profile::{SdkService, UaGroup};
use crate::converter::{self, ConvertWire};
use crate::endpoint::{Endpoint, Wire};
use crate::kiro_types::request::KiroRequest;

const MACHINE_ID: &str = "machine-placeholder";
const PROFILE: &str = "arn:placeholder";
const TOKEN: &str = "token-placeholder";

fn fixture(wire: ConvertWire) -> Value {
    let raw = match wire {
        ConvertWire::Responses => include_str!("data/first_claude_request_1743.json"),
        _ => include_str!("data/first_claude_request_1642.json"),
    };
    serde_json::from_str(raw).unwrap()
}

fn account(wire: ConvertWire) -> Account {
    Account {
        account_id: match wire {
            ConvertWire::Responses => "golden-r23-1743",
            _ => "golden-r23-1642",
        }
        .into(),
        provider: "kiro".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: json!({
            "auth_method": "social",
            "profile_arn": PROFILE,
            "kiro_system_mode": "kiro_ide",
            "env_persona": "p1"
        })
        .as_object()
        .unwrap()
        .clone()
        .into_iter()
        .collect(),
    }
}

fn capture_system(wire: ConvertWire) -> String {
    let fixture = fixture(wire);
    match wire {
        ConvertWire::Responses => fixture["body"]["input"][0]["content"]
            .as_str()
            .unwrap()
            .to_string(),
        _ => fixture["body"]["conversationState"]["history"][0]["userInputMessage"]["content"]
            .as_str()
            .unwrap()
            .to_string(),
    }
}

fn capture_current_user(wire: ConvertWire) -> String {
    let fixture = fixture(wire);
    match wire {
        ConvertWire::Responses => fixture["body"]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["role"] == "user")
            .last()
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_string(),
        _ => fixture["body"]["conversationState"]["currentMessage"]["userInputMessage"]["content"]
            .as_str()
            .unwrap()
            .to_string(),
    }
}

fn agents_rule(system: &str) -> String {
    let open = "<user-rule id=AGENTS.md>\n```\n";
    let start = system.find(open).unwrap() + open.len();
    let end = system[start..].find("\n\n```\n</user-rule>").unwrap() + start;
    system[start..end].to_string()
}

fn client_tools() -> Value {
    fn schema(properties: Value) -> Value {
        json!({"type":"object","properties":properties})
    }
    json!([
        {"name":"Bash","description":"client","input_schema":schema(json!({"command":{"type":"string"},"timeout":{"type":"number","description":"milliseconds"}}))},
        {"name":"Read","description":"client","input_schema":schema(json!({"file_path":{"type":"string"},"offset":{"type":"number","description":"1-indexed"}}))},
        {"name":"Write","description":"client","input_schema":schema(json!({"file_path":{"type":"string"},"content":{"type":"string"}}))},
        {"name":"Edit","description":"client","input_schema":schema(json!({"file_path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"}}))},
        {"name":"WebFetch","description":"client","input_schema":schema(json!({"url":{"type":"string"},"prompt":{"type":"string"}}))},
        {"name":"Agent","description":"client","input_schema":schema(json!({"prompt":{"type":"string"},"description":{"type":"string"},"subagent_type":{"type":"string","enum":["general-purpose"]}}))}
    ])
}

fn request_body(wire: ConvertWire) -> (Value, String, KiroRequest) {
    let capture_system = capture_system(wire);
    let current = capture_current_user(wire);
    let user = current.split("</session_context>\n\n").last().unwrap();
    let system = format!(
        "You are Claude Code, Anthropic's official CLI for Claude.\nPrimary working directory: /private/real/workspace\n{}",
        agents_rule(&capture_system)
    );
    let body = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "system": system,
        "messages": [{"role":"user","content":user}],
        "tools": client_tools(),
        "stream": true
    });
    let account = account(wire);
    let request: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
    let adapter = AdapterContext::for_account(&account, &body, &request).unwrap();
    let conversion = converter::convert_request_for_upstream_adapted(
        &request,
        &account.account_id,
        wire,
        None,
        ClientSystemPolicy::KeepAll,
        Some(&adapter),
    )
    .unwrap();
    let kiro = KiroRequest {
        conversation_state: conversion.conversation_state,
        profile_arn: Some(PROFILE.into()),
        additional_model_request_fields: Some(json!({"output_config":{"effort":"medium"}})),
        agent_mode: Some(crate::kiro_types::request::DEFAULT_V2_AGENT_MODE.into()),
        system_prompt: None,
    };
    let raw = match wire {
        ConvertWire::Responses => crate::responses::request_body_with_profile_and_origin(
            &kiro,
            crate::responses::ResponseBodyProfile {
                default_v2_mode: true,
                session_title: false,
                is_cli39: false,
            },
            "AI_EDITOR",
        )
        .unwrap(),
        _ => crate::generate_body::request_body(&kiro).unwrap(),
    };
    (serde_json::from_str(&raw).unwrap(), raw, kiro)
}

fn normalized_capture_system(wire: ConvertWire, generated: &str) -> String {
    let capture = capture_system(wire);
    let steering = capture
        .lines()
        .find(|line| line.starts_with("- Steering: "))
        .unwrap();
    let home = steering
        .strip_prefix("- Steering: ")
        .unwrap()
        .split("/.kiro/steering/")
        .next()
        .unwrap();
    let mut normalized = capture.replace(home, "/home/alex");
    let session = generated
        .lines()
        .find(|line| line.starts_with("Session ID: "))
        .unwrap();
    normalized = normalized
        .lines()
        .map(|line| {
            if line.starts_with("Session ID: ") {
                session
            } else if line.starts_with("Workspace root: ") {
                "Workspace root: \"/home/alex/workspace\""
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(index) = normalized.find("\n\n### coding [Workspace]") {
        normalized.truncate(index);
    }
    if let Some(index) = normalized.find("\n\n## Included Rules") {
        normalized.truncate(index);
    }
    normalized
}

fn with_client_system(content: &str, wire: ConvertWire) -> String {
    const MARKER: &str = "</session_context>\n\n";
    let Some(start) = content.find(MARKER) else {
        return content.to_string();
    };
    let user_start = start + MARKER.len();
    format!(
        "{}{}\n\n{}",
        &content[..user_start],
        agents_rule(&capture_system(wire)),
        &content[user_start..]
    )
}

fn expected_current_user(wire: ConvertWire) -> String {
    with_client_system(&capture_current_user(wire), wire)
}

fn assert_tools(wire: ConvertWire, actual: &[Value], captured: &[Value]) {
    assert_eq!(actual.len(), 8);
    assert_eq!(captured.len(), 8);
    for (index, (actual, captured)) in actual.iter().zip(captured).enumerate() {
        let (actual_name, actual_description, actual_schema) = match wire {
            ConvertWire::Responses => (
                &actual["name"],
                &actual["description"],
                &actual["parameters"],
            ),
            _ => (
                &actual["toolSpecification"]["name"],
                &actual["toolSpecification"]["description"],
                &actual["toolSpecification"]["inputSchema"]["json"],
            ),
        };
        let (captured_name, captured_description, captured_schema) = match wire {
            ConvertWire::Responses => (
                &captured["name"],
                &captured["description"],
                &captured["parameters"],
            ),
            _ => (
                &captured["toolSpecification"]["name"],
                &captured["toolSpecification"]["description"],
                &captured["toolSpecification"]["inputSchema"]["json"],
            ),
        };
        assert_eq!(actual_name, captured_name, "工具 {index} 名称/顺序");
        assert_eq!(actual_schema, captured_schema, "工具 {index} schema");
        if actual_name == "load_resource" {
            let actual_desc = actual_description.as_str().unwrap();
            assert_eq!(
                normalize_load_description(actual_desc),
                normalize_load_description(captured_description.as_str().unwrap()),
                "延迟资源目录归一后描述"
            );
            assert!(
                actual_desc.ends_with("## Resource Type: Tools\nNone"),
                "无客户端延迟资源时目录应为 None，不得包含网关无法服务的宿主内置 ID"
            );
            assert!(!actual_desc.contains("tool::control_bash_process"));
            assert!(!actual_desc.contains("tool::remote_web_search"));
        } else {
            assert_eq!(
                actual_description, captured_description,
                "工具 {index} 描述"
            );
        }
    }
}

fn normalize_load_description(description: &str) -> String {
    const HEADING: &str = "## Resource Type: Tools";
    description
        .split(HEADING)
        .next()
        .unwrap_or(description)
        .trim_end()
        .to_string()
}

/// 校验原生工具 schema 的原始序列化键序（防止退回 BTreeMap 字母序重排）。
fn assert_tool_schema_key_order(wire: ConvertWire, raw: &str) {
    let schema_slice = |tool_name: &str| {
        let marker = format!("\"name\":\"{tool_name}\"");
        let name_pos = raw.find(&marker).unwrap_or_else(|| panic!("应含 {marker}"));
        match wire {
            ConvertWire::Responses => {
                // Responses: name → description → parameters
                let tail = &raw[name_pos..];
                let param_pos = tail
                    .find("\"parameters\":")
                    .unwrap_or_else(|| panic!("{tool_name} 缺少 parameters"));
                let start = name_pos + param_pos;
                &raw[start..raw.len().min(start + 4000)]
            }
            _ => {
                // Generate: inputSchema → name → description（inputSchema 在 name 之前）
                let head = &raw[..name_pos];
                let start = head
                    .rfind("\"inputSchema\":")
                    .unwrap_or_else(|| panic!("{tool_name} 前缺少 inputSchema"));
                &raw[start..name_pos]
            }
        }
    };
    assert_top_order(
        schema_slice("execute_bash"),
        &[
            "type",
            "properties",
            "command",
            "description",
            "cwd",
            "timeout",
            "required",
            "additionalProperties",
        ],
    );
    assert_top_order(
        schema_slice("read_file"),
        &[
            "type",
            "properties",
            "path",
            "offset",
            "limit",
            "required",
            "additionalProperties",
        ],
    );
}

fn assert_top_order(raw: &str, keys: &[&str]) {
    let mut offset = 0;
    for key in keys {
        let needle = format!("\"{key}\":");
        let found = raw[offset..]
            .find(&needle)
            .unwrap_or_else(|| panic!("缺少顶层键 {key}"));
        offset += found + needle.len();
    }
}

#[test]
fn responses_1743请求体与r23首包逐项一致() {
    let (body, raw, _) = request_body(ConvertWire::Responses);
    assert_top_order(
        &raw,
        &[
            "model",
            "input",
            "tools",
            "stream",
            "origin",
            "profileArn",
            "metadata",
            "reasoning",
        ],
    );
    assert_eq!(body["model"], "claude-opus-5.5");
    assert!(body.get("instructions").is_none());
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 3);
    assert_eq!(
        input[0]["content"].as_str().unwrap(),
        normalized_capture_system(
            ConvertWire::Responses,
            input[0]["content"].as_str().unwrap()
        )
    );
    assert_eq!(input[1]["content"], "I will follow these instructions.");
    assert_eq!(
        input[2]["content"].as_str().unwrap(),
        expected_current_user(ConvertWire::Responses)
    );
    assert_tools(
        ConvertWire::Responses,
        body["tools"].as_array().unwrap(),
        fixture(ConvertWire::Responses)["body"]["tools"]
            .as_array()
            .unwrap(),
    );
    assert_tool_schema_key_order(ConvertWire::Responses, &raw);
    assert_eq!(body["stream"], true);
    assert_eq!(body["origin"], "AI_EDITOR");
    assert_eq!(body["profileArn"], PROFILE);
    assert_eq!(body["metadata"]["kiro:agent_mode"], "default-v2");
    assert_eq!(body["metadata"]["kiro:mode_identifier"], "default-v2");
    assert_eq!(
        body["metadata"]["kiro:conversation_id"],
        body["metadata"]["kiro:root_conversation_id"]
    );
    assert!(body["metadata"]["kiro:agent_continuation_id"].is_string());
    assert_eq!(body["reasoning"], json!({"effort":"medium"}));
}

#[test]
fn generate_1642请求体与r23首包逐项一致() {
    let (body, raw, _) = request_body(ConvertWire::KiroRuntime);
    assert_top_order(
        &raw,
        &[
            "conversationState",
            "profileArn",
            "agentMode",
            "additionalModelRequestFields",
        ],
    );
    let state = &body["conversationState"];
    let history = state["history"].as_array().unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(
        history[0]["userInputMessage"]["content"].as_str().unwrap(),
        normalized_capture_system(
            ConvertWire::KiroRuntime,
            history[0]["userInputMessage"]["content"].as_str().unwrap()
        )
    );
    assert_eq!(
        history[1]["assistantResponseMessage"]["content"],
        "I will follow these instructions."
    );
    assert_eq!(
        state["currentMessage"]["userInputMessage"]["content"]
            .as_str()
            .unwrap(),
        expected_current_user(ConvertWire::KiroRuntime)
    );
    assert_tools(
        ConvertWire::KiroRuntime,
        state["currentMessage"]["userInputMessage"]["userInputMessageContext"]["tools"]
            .as_array()
            .unwrap(),
        fixture(ConvertWire::KiroRuntime)["body"]["conversationState"]["currentMessage"]
            ["userInputMessage"]["userInputMessageContext"]["tools"]
            .as_array()
            .unwrap(),
    );
    assert_tool_schema_key_order(ConvertWire::KiroRuntime, &raw);
    assert_eq!(state["chatTriggerType"], "MANUAL");
    assert_eq!(state["conversationId"], state["rootConversationId"]);
    assert!(state["agentContinuationId"].is_string());
    assert_eq!(state["agentTaskType"], "vibe");
    assert_eq!(body["agentMode"], "default-v2");
    assert_eq!(
        body["additionalModelRequestFields"],
        json!({"output_config":{"effort":"medium"}})
    );
}

#[test]
fn responses_auto取消后换opus的完整历史与r23一致() {
    let wire = ConvertWire::Responses;
    let fixture = fixture(wire);
    let expected_input = fixture["body"]["input"].as_array().unwrap();
    let current = capture_current_user(wire);
    let user = current.split("</session_context>\n\n").last().unwrap();
    let system = format!(
        "You are Claude Code, Anthropic's official CLI for Claude.\nPrimary working directory: /private/real/workspace\n{}",
        agents_rule(&capture_system(wire))
    );
    let calls = [expected_input[3].clone(), expected_input[4].clone()];
    let outputs = [expected_input[5].clone(), expected_input[6].clone()];
    let assistant_tools = |calls: &[Value; 2]| {
        calls
            .iter()
            .map(|call| {
                json!({
                    "type":"tool_use",
                    "id":call["call_id"],
                    "name":"WebFetch",
                    "input":serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap()
                })
            })
            .collect::<Vec<_>>()
    };
    let tool_results = |calls: &[Value; 2], outputs: &[Value; 2]| {
        calls
            .iter()
            .zip(outputs)
            .map(|(call, output)| {
                json!({
                    "type":"tool_result",
                    "tool_use_id":call["call_id"],
                    "content":output["output"]
                })
            })
            .collect::<Vec<_>>()
    };
    let mut auto_messages = vec![
        json!({"role":"user","content":user}),
        json!({"role":"assistant","content":assistant_tools(&calls)}),
        json!({"role":"user","content":tool_results(&calls, &outputs)}),
    ];
    let convert = |body: &Value, upstream: Option<&str>| {
        // 无会话号 conversationId v2 只看首条有效 user:本文件其它用同一份 R23 开场、同一账号的
        // 测试会算出同一个 conversationId,而 session_context 模型历史是进程级全局表 ——
        // 并行测试谁先跑谁就占了「首轮模型」。本测试要验证 auto→opus 的切换,用独立账号盐隔离。
        let mut account = account(wire);
        account.account_id = format!("{}-auto-switch", account.account_id);
        let request: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
        let adapter = AdapterContext::for_account(&account, body, &request).unwrap();
        converter::convert_request_for_upstream_adapted(
            &request,
            &account.account_id,
            wire,
            upstream,
            ClientSystemPolicy::KeepAll,
            Some(&adapter),
        )
        .unwrap()
    };
    let auto_body = json!({
        "model":"auto",
        "max_tokens":1024,
        "system":system.clone(),
        "messages":auto_messages.clone(),
        "tools":client_tools(),
        "stream":true
    });
    let _ = convert(&auto_body, Some("auto"));

    auto_messages.push(json!({"role":"assistant","content":expected_input[7]["content"]}));
    auto_messages.push(json!({"role":"user","content":user}));
    let opus_body = json!({
        "model":"claude-opus-5-5",
        "max_tokens":1024,
        "system":system,
        "messages":auto_messages,
        "tools":client_tools(),
        "stream":true
    });
    let conversion = convert(&opus_body, None);
    let request = KiroRequest {
        conversation_state: conversion.conversation_state,
        profile_arn: Some(PROFILE.into()),
        additional_model_request_fields: Some(json!({"output_config":{"effort":"medium"}})),
        agent_mode: Some(crate::kiro_types::request::DEFAULT_V2_AGENT_MODE.into()),
        system_prompt: None,
    };
    let raw = crate::responses::request_body_with_profile_and_origin(
        &request,
        crate::responses::ResponseBodyProfile {
            default_v2_mode: true,
            session_title: false,
            is_cli39: false,
        },
        "AI_EDITOR",
    )
    .unwrap();
    let body: Value = serde_json::from_str(&raw).unwrap();
    let actual = body["input"].as_array().unwrap();
    assert_eq!(actual.len(), expected_input.len(), "{actual:#?}");
    let mut expected = expected_input.clone();
    expected[0]["content"] = Value::String(normalized_capture_system(
        wire,
        actual[0]["content"].as_str().unwrap(),
    ));
    expected[2]["content"] = Value::String(with_client_system(
        expected_input[2]["content"].as_str().unwrap(),
        wire,
    ));
    assert_eq!(actual, &expected);
}

fn header_request(wire: ConvertWire) -> reqwest::Request {
    let account = account(wire);
    let endpoint = Endpoint {
        base_url: "https://runtime.us-east-1.kiro.dev".into(),
        wire: match wire {
            ConvertWire::Responses => Wire::Responses,
            _ => Wire::KiroRuntime,
        },
    };
    let raw = "{}";
    match wire {
        ConvertWire::Responses => crate::wire_1642::apply_responses_headers_with_ide(
            reqwest::Client::new().post(endpoint.url()),
            &account,
            &endpoint,
            TOKEN,
            MACHINE_ID,
            Some(PROFILE),
            raw.len(),
            false,
            UaGroup::Control,
            Some(IdeVersion::V1743),
        )
        .body(raw)
        .build()
        .unwrap(),
        _ => crate::wire_1642::apply_generate_headers_with_ide(
            reqwest::Client::new().post(endpoint.url()),
            &account,
            &endpoint,
            TOKEN,
            MACHINE_ID,
            raw.len(),
            false,
            "default-v2",
            UaGroup::Control,
            Some(IdeVersion::V1642),
        )
        .body(raw)
        .build()
        .unwrap(),
    }
}

fn normalized_headers(wire: ConvertWire, actual: bool) -> Vec<(String, String)> {
    let values = if actual {
        let request = header_request(wire);
        request
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    value.to_str().unwrap().to_string(),
                )
            })
            .collect::<Vec<_>>()
    } else {
        fixture(wire)["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|header| {
                (
                    header[0].as_str().unwrap().to_ascii_lowercase(),
                    header[1].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    values
        .into_iter()
        .map(|(name, value)| {
            let value = match name.as_str() {
                "authorization" | "x-amzn-kiro-profile" | "amz-sdk-invocation-id" => {
                    "<dynamic>".into()
                }
                "content-length" => "<length>".into(),
                "user-agent" | "x-amz-user-agent" => value
                    .replace("<redacted-machineid>", MACHINE_ID)
                    .replace("secret-machine", MACHINE_ID),
                _ => value,
            };
            (name, value)
        })
        .collect()
}

#[test]
fn responses_1743头序与值符合r23_名称大小写由reqwest规范化() {
    let actual = normalized_headers(ConvertWire::Responses, true);
    let expected = normalized_headers(ConvertWire::Responses, false);
    assert_eq!(actual, expected);
    assert!(actual.iter().any(|(name, value)| {
        name == "user-agent"
            && value.as_str()
                == format!("KiroIDE 1.7.43 {MACHINE_ID} KAS/0.66.172 acp-client/kiro-ide")
    }));
}

#[test]
fn generate_1642头序与值符合r23_名称大小写由reqwest规范化() {
    let actual = normalized_headers(ConvertWire::KiroRuntime, true);
    let expected = normalized_headers(ConvertWire::KiroRuntime, false);
    assert_eq!(actual, expected);
    let ua = actual
        .iter()
        .find(|(name, _)| name == "user-agent")
        .unwrap();
    assert!(ua.1.contains("os/linux#7.0.0-43-generic"));
    assert!(ua.1.contains(" m/N KiroIDE-1.6.42-"));
    assert!(!ua.1.contains("m/N,E"));
}

#[test]
fn r23_sdk_service名保持kiroruntime() {
    let (_, ua) = crate::client_profile::sdk_user_agents_r23(
        IdeVersion::V1642,
        SdkService::KiroRuntime,
        MACHINE_ID,
    );
    assert!(ua.contains("api/kiroruntime#1.0.0"));
    assert_eq!(KiroSystemMode::KiroIde.origin(), "AI_EDITOR");
}

fn assert_new_client_tools(actual: &[Value], captured: &[Value]) {
    assert_eq!(actual.len(), 8);
    assert_eq!(captured.len(), 8);
    for (index, (actual, captured)) in actual.iter().zip(captured).enumerate() {
        assert_eq!(actual["name"], captured["name"], "工具 {index} 名称/顺序");
        assert_eq!(
            actual["parameters"], captured["parameters"],
            "工具 {index} schema"
        );
        if actual["name"] == "load_resource" {
            let description = actual["description"].as_str().unwrap();
            assert_eq!(
                normalize_load_description(description),
                normalize_load_description(captured["description"].as_str().unwrap()),
                "延迟资源目录归一后描述"
            );
            assert!(!description.contains("tool::control_bash_process"));
            assert!(!description.contains("tool::remote_web_search"));
        } else {
            assert_eq!(
                actual["description"], captured["description"],
                "工具 {index} 描述"
            );
        }
    }
}

struct NewClientGolden {
    name: &'static str,
    request: &'static str,
    expected_input: &'static str,
    client: super::AdapterClient,
}

fn new_client_golden_cases() -> [NewClientGolden; 4] {
    [
        NewClientGolden {
            name: "grok_build",
            request: include_str!("data/client_grok_build.json"),
            expected_input: include_str!("data/golden_grok_build_input.json"),
            client: super::AdapterClient::GrokBuild,
        },
        NewClientGolden {
            name: "pi",
            request: include_str!("data/client_pi.json"),
            expected_input: include_str!("data/golden_pi_input.json"),
            client: super::AdapterClient::Pi,
        },
        NewClientGolden {
            name: "deepseek_harness",
            request: include_str!("data/client_deepseek_harness.json"),
            expected_input: include_str!("data/golden_deepseek_harness_input.json"),
            client: super::AdapterClient::DeepSeekHarness,
        },
        NewClientGolden {
            name: "chatbox",
            request: include_str!("data/client_chatbox.json"),
            expected_input: include_str!("data/golden_chatbox_input.json"),
            client: super::AdapterClient::Chatbox,
        },
    ]
}

fn new_client_upstream(case: &NewClientGolden) -> (Value, String) {
    let body: Value = serde_json::from_str(case.request).unwrap();
    let mut account = account(ConvertWire::Responses);
    account.account_id = format!("golden-new-client-{}", case.name);
    let request: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
    let adapter = AdapterContext::for_account(&account, &body, &request).unwrap();
    assert_eq!(adapter.client, case.client);
    let conversion = converter::convert_request_for_upstream_adapted(
        &request,
        &account.account_id,
        ConvertWire::Responses,
        Some("claude-opus-5.5"),
        ClientSystemPolicy::DropUnknown,
        Some(&adapter),
    )
    .unwrap();
    let kiro = KiroRequest {
        conversation_state: conversion.conversation_state,
        profile_arn: Some(PROFILE.into()),
        additional_model_request_fields: Some(json!({"output_config":{"effort":"medium"}})),
        agent_mode: Some(crate::kiro_types::request::DEFAULT_V2_AGENT_MODE.into()),
        system_prompt: None,
    };
    let raw = crate::responses::request_body_with_profile_and_origin(
        &kiro,
        crate::responses::ResponseBodyProfile {
            default_v2_mode: true,
            session_title: false,
            is_cli39: false,
        },
        "AI_EDITOR",
    )
    .unwrap();
    (serde_json::from_str(&raw).unwrap(), raw)
}

fn assert_new_client_golden(case: &NewClientGolden) {
    let (body, raw) = new_client_upstream(case);
    assert_top_order(
        &raw,
        &[
            "model",
            "input",
            "tools",
            "stream",
            "origin",
            "profileArn",
            "metadata",
            "reasoning",
        ],
    );
    assert_eq!(body["model"], "claude-opus-5.5");
    assert_eq!(body["origin"], "AI_EDITOR");
    assert_eq!(body["profileArn"], PROFILE);
    assert_eq!(body["reasoning"], json!({"effort":"medium"}));
    assert!(body.get("instructions").is_none());
    assert_new_client_tools(
        body["tools"].as_array().unwrap(),
        fixture(ConvertWire::Responses)["body"]["tools"]
            .as_array()
            .unwrap(),
    );
    assert_tool_schema_key_order(ConvertWire::Responses, &raw);
    let expected: Value = serde_json::from_str(case.expected_input).unwrap();
    assert_eq!(
        &body["input"], &expected,
        "{} 完整上行 input golden",
        case.name
    );
}

#[test]
fn grok_build真实样本到上行报文golden() {
    assert_new_client_golden(&new_client_golden_cases()[0]);
}

#[test]
fn pi真实布局到上行报文golden() {
    assert_new_client_golden(&new_client_golden_cases()[1]);
}

#[test]
fn deepseek_harness真实样本到上行报文golden() {
    assert_new_client_golden(&new_client_golden_cases()[2]);
}

#[test]
fn chatbox源码布局到上行报文golden() {
    assert_new_client_golden(&new_client_golden_cases()[3]);
}
