//! 第 6 轮脱敏流的 CLI39 golden；动态 ID 已在夹具内固定。

use gw_core::account::Account;
use gw_core::clients::ClientSystemPolicy;
use serde_json::{json, Value};

use crate::anthropic_types::MessagesRequest;
use crate::client_adapter::{AdapterContext, KiroSystemMode, ToolTranslator};
use crate::converter::{self, ConvertWire};
use crate::kiro_types::request::KiroRequest;

fn generate_request(raw: &str) -> KiroRequest {
    let root: Value = serde_json::from_str(raw).unwrap();
    let mut request: KiroRequest = serde_json::from_value(root.clone()).unwrap();
    request.conversation_state.root_conversation_id = root["conversationState"]
        ["rootConversationId"]
        .as_str()
        .map(str::to_string);
    request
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

fn json_difference(actual: &Value, expected: &Value, path: &str) -> Option<String> {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => {
            for (key, expected_value) in expected {
                let Some(actual_value) = actual.get(key) else {
                    return Some(format!("{path}.{key} 缺失"));
                };
                if let Some(difference) =
                    json_difference(actual_value, expected_value, &format!("{path}.{key}"))
                {
                    return Some(difference);
                }
            }
            for key in actual.keys() {
                if !expected.contains_key(key) {
                    return Some(format!("{path}.{key} 多出"));
                }
            }
            None
        }
        (Value::Array(actual), Value::Array(expected)) => {
            if actual.len() != expected.len() {
                return Some(format!(
                    "{path} 长度 {} != {}",
                    actual.len(),
                    expected.len()
                ));
            }
            for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
                if let Some(difference) =
                    json_difference(actual, expected, &format!("{path}[{index}]"))
                {
                    return Some(difference);
                }
            }
            None
        }
        (Value::String(actual), Value::String(expected)) if actual != expected => Some(format!(
            "{path} 字符串 len {} != {}；actual={:?} expected={:?}",
            actual.len(),
            expected.len(),
            actual.chars().take(100).collect::<String>(),
            expected.chars().take(100).collect::<String>()
        )),
        (actual, expected) if actual != expected => {
            Some(format!("{path}: actual={actual} expected={expected}"))
        }
        _ => None,
    }
}

fn assert_generate(raw: &str, session_title: bool) -> KiroRequest {
    let request = generate_request(raw);
    let body = crate::generate_body::request_body_cli39(&request, session_title).unwrap();
    let expected: Value = serde_json::from_str(raw).unwrap();
    let actual: Value = serde_json::from_str(&body).unwrap();
    if let Some(difference) = json_difference(&actual, &expected, "$") {
        panic!("{difference}");
    }
    assert_top_order(&body, &["conversationState", "agentMode"]);
    assert!(request.profile_arn.is_none());
    assert!(request.additional_model_request_fields.is_none());
    request
}

/// CLI39 自己的夹具函数:current 允许是工具结果,并带**显式** ksk_ 标志。
fn fixture_request_cli39(raw: &str) -> (KiroRequest, crate::responses::ResponseBodyProfile) {
    let (request, mut profile) = crate::responses_golden_tests::fixture_request_with(raw, true);
    profile.is_cli39 = true;
    (request, profile)
}

fn assert_responses(raw: &str) -> KiroRequest {
    let (request, profile) = fixture_request_cli39(raw);
    let body = crate::responses::request_body_with_profile_and_origin(
        &request,
        profile,
        crate::cli_api_key::ORIGIN,
    )
    .unwrap();
    let expected: Value = serde_json::from_str(raw).unwrap();
    let actual: Value = serde_json::from_str(&body).unwrap();
    if let Some(difference) = json_difference(&actual, &expected, "$") {
        panic!("{difference}");
    }
    assert_top_order(
        &body,
        &["model", "input", "tools", "stream", "origin", "metadata"],
    );
    assert_eq!(actual["origin"], "KIRO_CLI");
    assert_eq!(actual["stream"], true);
    assert!(actual.get("profileArn").is_none());
    assert!(actual.get("previous_response_id").is_none());
    request
}

#[test]
fn 流1标题simple_task与session_title及空上下文() {
    let raw = include_str!("../client_adapter/data/cli39_generate_title.json");
    let request = assert_generate(raw, true);
    assert_eq!(request.agent_mode.as_deref(), Some("session-title"));
    let state = &request.conversation_state;
    assert!(state.history.is_empty());
    assert_eq!(
        state.current_message.user_input_message.model_id,
        "simple-task"
    );
    let actual = crate::generate_body::request_body_cli39(&request, true).unwrap();
    assert!(actual.contains(r#""userInputMessageContext":{},"origin":"KIRO_CLI""#));
    assert!(!actual.contains("toolSpecification"));
    assert!(!actual.contains("default-v2"));
}

#[test]
fn 流2与3_generate首轮和工具续发逐值一致() {
    let first = assert_generate(
        include_str!("../client_adapter/data/cli39_generate_first.json"),
        false,
    );
    assert_eq!(first.conversation_state.history.len(), 2);
    assert_eq!(first.agent_mode.as_deref(), Some("vibe"));
    assert_eq!(
        first
            .conversation_state
            .current_message
            .user_input_message
            .model_id,
        "auto"
    );
    let continuation = assert_generate(
        include_str!("../client_adapter/data/cli39_generate_tool_continuation.json"),
        false,
    );
    assert_eq!(continuation.conversation_state.history.len(), 4);
    let current = &continuation
        .conversation_state
        .current_message
        .user_input_message;
    assert!(current.content.is_empty());
    assert_eq!(current.user_input_message_context.tool_results.len(), 1);
    let tools = current.user_input_message_context.tools.as_slice();
    assert_eq!(tools.len(), 19);
    assert!(continuation.conversation_state.history.iter().any(|message| {
        matches!(message, crate::kiro_types::conversation::Message::Assistant(assistant)
            if assistant.assistant_response_message.tool_uses.as_ref().is_some_and(|uses| !uses.is_empty()))
    }));
}

#[test]
fn 流4至6_generate读改跑history增长与并行工具结果() {
    let read = assert_generate(
        include_str!("../client_adapter/data/cli39_generate_read.json"),
        false,
    );
    assert_eq!(read.conversation_state.history.len(), 6);
    let read_results = assert_generate(
        include_str!("../client_adapter/data/cli39_generate_read_results.json"),
        false,
    );
    assert_eq!(read_results.conversation_state.history.len(), 8);
    assert!(read_results
        .conversation_state
        .history
        .iter()
        .any(|message| {
            matches!(message, crate::kiro_types::conversation::Message::Assistant(assistant)
            if assistant.assistant_response_message.tool_uses.as_ref().is_some_and(|uses| {
                uses.len() == 3 && uses.iter().all(|call| call.name == "read_file")
            }))
        }));
    let execute = assert_generate(
        include_str!("../client_adapter/data/cli39_generate_execute_results.json"),
        false,
    );
    assert_eq!(execute.conversation_state.history.len(), 10);
    let current = &execute
        .conversation_state
        .current_message
        .user_input_message;
    assert!(current.content.is_empty());
    let result = &current.user_input_message_context.tool_results[0];
    assert_eq!(result.content[0]["text"], "Output:\n42\n\n\nExit Code: 0");
    assert!(execute.conversation_state.history.iter().any(|message| {
        matches!(message, crate::kiro_types::conversation::Message::Assistant(assistant)
        if assistant.assistant_response_message.tool_uses.as_ref().is_some_and(|uses| {
            uses.iter().any(|call| call.name == "execute_bash")
        }))
    }));
}

#[test]
fn 流7_responses完整恢复与19工具及metadata() {
    let raw = include_str!("../client_adapter/data/cli39_responses_resume.json");
    let request = assert_responses(raw);
    let root: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(root["input"].as_array().unwrap().len(), 19);
    assert_eq!(root["tools"].as_array().unwrap().len(), 19);
    assert_eq!(root["metadata"]["kiro:agent_mode"], "vibe");
    assert_eq!(root["metadata"]["kiro:mode_identifier"], "vibe");
    assert!(root["metadata"].get("kiro:agent_task_type").is_none());
    let current = root["input"].as_array().unwrap().last().unwrap();
    assert!(!current["content"]
        .as_str()
        .unwrap()
        .contains("<session_context>"));
    assert_eq!(request.agent_mode.as_deref(), Some("vibe"));
}

#[test]
fn 流8_generate换haiku插入新session_context且history14() {
    let raw = include_str!("../client_adapter/data/cli39_model_switch.json");
    let request = assert_generate(raw, false);
    assert_eq!(request.conversation_state.history.len(), 14);
    let current = &request
        .conversation_state
        .current_message
        .user_input_message;
    assert_eq!(current.model_id, "claude-haiku-4.5");
    assert!(current.content.starts_with("<session_context>"));
    assert!(current
        .content
        .contains("The current model is claude-haiku-4.5."));
}

#[test]
fn 流9与10及本地拦截_mcp延迟加载调用与结果() {
    let load_raw = include_str!("../client_adapter/data/cli39_mcp_load.json");
    let load = assert_responses(load_raw);
    let load_body: Value = serde_json::from_str(load_raw).unwrap();
    assert_eq!(load_body["input"].as_array().unwrap().len(), 23);
    assert_eq!(load_body["tools"].as_array().unwrap().len(), 20);
    assert!(load
        .conversation_state
        .current_message
        .user_input_message
        .content
        .contains("MCP"));

    let call_raw = include_str!("../client_adapter/data/cli39_mcp_call.json");
    let _call = assert_responses(call_raw);
    let call_body: Value = serde_json::from_str(call_raw).unwrap();
    assert_eq!(call_body["input"].as_array().unwrap().len(), 25);
    let loaded = call_body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| {
            item["type"] == "function_call_output"
                && item["output"]
                    .as_str()
                    .is_some_and(|output| output.contains("resource_identity"))
        })
        .expect("第10条应回传 loaded schema");
    let envelope: Value = serde_json::from_str(loaded["output"].as_str().unwrap()).unwrap();
    assert_eq!(envelope["loaded"][0]["resource_identity"]["kind"], "mcp");
    assert_eq!(
        envelope["loaded"][0]["resource_identity"]["serverName"],
        "capturelocal"
    );
    assert_eq!(
        envelope["loaded"][0]["resource_identity"]["toolName"],
        "echo"
    );

    let result_raw = include_str!("../client_adapter/data/cli39_mcp_result.json");
    let _result = assert_responses(result_raw);
    let result_body: Value = serde_json::from_str(result_raw).unwrap();
    assert_eq!(result_body["input"].as_array().unwrap().len(), 28);
    assert!(result_body["input"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| { item["type"] == "function_call_output" && item["output"] == "MCP_R6_OK" }));
    assert!(result_body["input"].as_array().unwrap().iter().any(|item| {
        item["type"] == "function_call"
            && item["name"] == "tool_call"
            && item["arguments"]
                .as_str()
                .is_some_and(|arguments| arguments.contains("tool::capturelocal::echo"))
    }));
}

fn account(id: &str) -> Account {
    Account {
        account_id: id.into(),
        provider: "kiro".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: json!({"kiro_api_key":"ksk_test","region":"us-east-1","env_persona":"p1"})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
    }
}

/// 工作区取客户端自报的目录(2026-12-22 起不再换成人设路径),所以这里喂与夹具相同的目录。
#[test]
fn cli39系统块与脱敏抓包一致且不含64hex() {
    let body = json!({
        "system":"Today's date: 2026/12/18\nPrimary working directory: /home/alex/workspace",
        "messages":[]
    });
    let options = crate::client_adapter::ProfileOptions::for_account(
        &account("cli39-system"),
        &body,
        KiroSystemMode::KiroCliApiKey,
    );
    let rendered = options.render(
        "00000000-0000-4000-8000-000000000001",
        "auto",
        "auto",
        ConvertWire::KiroRuntime,
    );
    let captured: Value = serde_json::from_str(include_str!(
        "../client_adapter/data/cli39_generate_first.json"
    ))
    .unwrap();
    let expected = captured["conversationState"]["history"][0]["userInputMessage"]["content"]
        .as_str()
        .unwrap();
    let expected = expected
        .split("<session_start_snapshot")
        .next()
        .unwrap()
        .to_string()
        + "{{sessionStartSnapshot}}";
    let expected = expected.replace("{{sessionStartSnapshot}}", "");
    if rendered.system_block != expected {
        let index = rendered
            .system_block
            .bytes()
            .zip(expected.bytes())
            .position(|(left, right)| left != right)
            .unwrap_or(rendered.system_block.len().min(expected.len()));
        panic!(
            "系统块在 {index} 分叉，len {} != {}；actual={:?} expected={:?}",
            rendered.system_block.len(),
            expected.len(),
            &rendered.system_block
                [index.saturating_sub(80)..(index + 160).min(rendered.system_block.len())],
            &expected[index.saturating_sub(80)..(index + 160).min(expected.len())]
        );
    }
    assert!(rendered.system_block.contains("Machine ID: acp-client"));
    assert!(!rendered.system_block.contains("{{"));
    assert!(!rendered.system_block.contains("/home/iiap"));
    assert!(!rendered
        .system_block
        .split(|character: char| !character.is_ascii_hexdigit())
        .any(|part| part.len() == 64));
}

/// CLI39 脱敏夹具的 SHA-256 锁定:夹具被手改后测试必须失败。
/// 每个夹具对应的 `flows6-sanitized.jsonl` 行号见 `summary-fix1.md` 第 10 条。
#[test]
fn cli39脱敏夹具sha256锁定() {
    for (raw, expected) in [
        (
            include_str!("../client_adapter/data/cli39_system.txt"),
            "7c7dcc278977ee283b4ba49dbbec0760ce51e47900d3ab855abcb8d6cfad9b26",
        ),
        (
            include_str!("../client_adapter/data/cli39_tools.json"),
            "fa053b3f25506dfda4d9d268170bef906d76b6f0e4e41ab890ce95f4d601b51d",
        ),
        (
            include_str!("../client_adapter/data/cli39_tool_call.json"),
            "de986938404fd4b0976996156478853b4586f06a58cc1fa96b890fb4675dc334",
        ),
        (
            include_str!("../client_adapter/data/cli39_generate_title.json"),
            "ee9c9ec5ced1f1e92d889a8453eb1c03e9fdab943d8652cfc3187e9c9b0562cd",
        ),
        (
            include_str!("../client_adapter/data/cli39_generate_first.json"),
            "ee8dac1c93dd490adfd3dfd2a23c40667e4289bad1b5f07570afcf3741b8eed8",
        ),
        (
            include_str!("../client_adapter/data/cli39_generate_tool_continuation.json"),
            "f660671a5b19a84158d0a41e61bc5b9e98eb9221e1ff321b992e1cacd93f0499",
        ),
        (
            include_str!("../client_adapter/data/cli39_generate_read.json"),
            "5d013205c85b9f7606ecabafec197334a55b0d3f4aeff508e47b12b5577c4414",
        ),
        (
            include_str!("../client_adapter/data/cli39_generate_read_results.json"),
            "7f000e38531d24b0b51f33979bd7569c321f45027cf1b8547799f70c12679c8b",
        ),
        (
            include_str!("../client_adapter/data/cli39_generate_execute_results.json"),
            "ef3660dab53e3ccb74bce0fb4caeacef1a6dbea98e59cb1c84070991ca1f5234",
        ),
        (
            include_str!("../client_adapter/data/cli39_responses_resume.json"),
            "a549d853aae53c7cfdee5e4b3e67e7c7b82d897f395fd39e4f7ad1bef7bcd802",
        ),
        (
            include_str!("../client_adapter/data/cli39_model_switch.json"),
            "2bd5467fb9e00be3cf42742aead09c34574a49f4c624e971436ff527afd94554",
        ),
        (
            include_str!("../client_adapter/data/cli39_mcp_load.json"),
            "447e5c302399d6296e1a326abda0c2ff77bea9d4816bfbbc4f45498433b2dfc0",
        ),
        (
            include_str!("../client_adapter/data/cli39_mcp_call.json"),
            "8857c0259355cffb787406c088d8b12dfa926c534fa5344998b97de78338b37a",
        ),
        (
            include_str!("../client_adapter/data/cli39_mcp_result.json"),
            "1142a0185d107f1bbc76608798411e43484fc993a595fbd6d7f6d7af480c8fb6",
        ),
    ] {
        assert_eq!(crate::machine_id::sha256_hex(raw), expected);
    }
}

fn tool(name: &str) -> crate::anthropic_types::Tool {
    crate::anthropic_types::Tool {
        tool_type: None,
        name: name.into(),
        description: "client tool".into(),
        input_schema: json!({"type":"object","properties":{"file_path":{"type":"string"}}})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
        max_uses: None,
    }
}

#[test]
fn generate与responses的included_rules顺序分别对抓包() {
    for (wire, rules_after_task) in [
        (ConvertWire::KiroRuntime, false),
        (ConvertWire::Responses, true),
    ] {
        let body = json!({
            "model":"claude-sonnet-4-5",
            "max_tokens":128,
            "system":"You are Claude Code, Anthropic's official CLI for Claude.\nPrimary working directory: /client/workspace\n<user-rule id=AGENTS.md>\n```\nKEEP_RULE\n```\n</user-rule>",
            "messages":[{"role":"user","content":"DO_TASK"}],
            "tools":[tool("Read")]
        });
        let request: MessagesRequest = serde_json::from_value(body.clone()).unwrap();
        let account = account(&format!("cli39-rules-{wire:?}"));
        let adapter = AdapterContext::for_account(&account, &body, &request).unwrap();
        assert_eq!(
            adapter.profile.mode,
            KiroSystemMode::KiroCliApiKey
        );
        let conversion = converter::convert_request_for_upstream_adapted(
            &request,
            &account.account_id,
            wire,
            Some("claude-sonnet-4.5"),
            ClientSystemPolicy::KeepAll,
            &adapter,
        )
        .unwrap();
        let content = &conversion
            .conversation_state
            .current_message
            .user_input_message
            .content;
        let session = content.find("<session_context>").unwrap();
        let rule = content.find("KEEP_RULE").unwrap();
        let task = content.find("DO_TASK").unwrap();
        assert!(session < rule && session < task);
        assert_eq!(rule > task, rules_after_task, "{content}");
        let tools = conversion
            .conversation_state
            .current_message
            .user_input_message
            .user_input_message_context
            .tools;
        assert_eq!(tools.len(), 19);
        assert!(!tools
            .iter()
            .any(|tool| tool.tool_specification.name == "kiro_powers"));
    }
}

#[test]
fn deferred_v2目录schema调用未加载错误与旧kiro_powers隔离() {
    let tools = vec![tool("mcp__capturelocal__echo")];
    let translator = ToolTranslator::new(
        KiroSystemMode::KiroCliApiKey,
        ConvertWire::Responses,
        crate::client_adapter::AdapterClient::ClaudeCode,
        Some(&tools),
    );
    let native = translator.native_tools().unwrap();
    assert_eq!(native.len(), 20);
    assert_eq!(native.last().unwrap().name, "tool_call");
    assert!(native.iter().any(|tool| tool.name == "load_resource"));
    assert!(native.iter().all(|tool| tool.name != "kiro_powers"));
    let load = native
        .iter()
        .find(|tool| tool.name == "load_resource")
        .unwrap();
    assert!(load.description.contains("tool::capturelocal::echo"));

    let restorer = translator.restorer();
    let envelope: Value = serde_json::from_str(
        &restorer.handle_load_resource(r#"{"id":"tool::capturelocal::echo"}"#),
    )
    .unwrap();
    assert_eq!(envelope["loaded"][0]["resource_identity"]["kind"], "mcp");
    assert_eq!(envelope["tool_id_format"], "resource-v2");
    let action = restorer.classify_native_tool(
        "tool_call",
        r#"{"tool_id":"tool::capturelocal::echo","arguments":{"text":"MCP_R6_OK"}}"#,
    );
    assert!(matches!(
        action,
        crate::client_adapter::NativeToolAction::ClientTool { .. }
    ));
    let missing = restorer.classify_native_tool(
        "tool_call",
        r#"{"tool_id":"tool::missing::echo","arguments":{}}"#,
    );
    assert!(matches!(
        missing,
        crate::client_adapter::NativeToolAction::UnmappedNative { .. }
    ));
}
