//! ksk_ CLI39 改造前的非 API Key 基线；本文件只使用伪占位数据。

use gw_core::account::Account;
use serde_json::{json, Value};

use crate::client_adapter::{AdapterClient, KiroSystemMode, ToolTranslator};
use crate::client_profile::{SdkService, UaGroup};
use crate::converter::ConvertWire;
use crate::endpoint::{Endpoint, Wire};
use crate::machine_id;

const TOKEN: &str = "token-placeholder";
const MACHINE: &str = "machine-placeholder";
const PROFILE: &str = "arn:placeholder";

fn account(extra: Value) -> Account {
    let mut account = Account {
        account_id: "baseline-account".into(),
        provider: "kiro".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: Default::default(),
    };
    if let Value::Object(values) = extra {
        account.extra.extend(values);
    }
    account
}

#[test]
fn 非apikey模式分派矩阵保持原样() {
    for (extra, expected) in [
        (json!({"refresh_token":"rt"}), KiroSystemMode::Legacy),
        (
            json!({"refresh_token":"rt","kiro_system_mode":"legacy"}),
            KiroSystemMode::Legacy,
        ),
        (
            json!({"refresh_token":"rt","kiro_system_mode":"kiro_ide"}),
            KiroSystemMode::KiroIde,
        ),
        (
            json!({"refresh_token":"rt","kiro_system_mode":"kiro_cli"}),
            KiroSystemMode::KiroCli,
        ),
        (
            json!({"refresh_token":"rt","kiro_endpoint":"auto"}),
            KiroSystemMode::KiroIde,
        ),
        (
            json!({"refresh_token":"rt","kiro_endpoint":"generate"}),
            KiroSystemMode::KiroIde,
        ),
        (
            json!({"refresh_token":"rt","kiro_endpoint":"responses"}),
            KiroSystemMode::KiroIde,
        ),
        (
            json!({"refresh_token":"rt","kiro_endpoint":"runtime"}),
            KiroSystemMode::Legacy,
        ),
        (
            json!({"refresh_token":"rt","kiro_endpoint":"q-rest"}),
            KiroSystemMode::Legacy,
        ),
        (
            json!({"refresh_token":"rt","kiro_endpoint":"q"}),
            KiroSystemMode::Legacy,
        ),
        (
            json!({"auth_method":"api_key","refresh_token":"rt"}),
            KiroSystemMode::Legacy,
        ),
    ] {
        let account = account(extra);
        assert!(!machine_id::is_api_key_credential(&account));
        assert_eq!(KiroSystemMode::for_account(&account), expected);
    }
    assert_eq!(KiroSystemMode::Legacy.as_str(), "legacy");
    assert_eq!(KiroSystemMode::KiroIde.as_str(), "kiro_ide");
    assert_eq!(KiroSystemMode::KiroCli.as_str(), "kiro_cli");
    assert_eq!(KiroSystemMode::Legacy.origin(), "AI_EDITOR");
    assert_eq!(KiroSystemMode::KiroIde.origin(), "AI_EDITOR");
    assert_eq!(KiroSystemMode::KiroCli.origin(), "KIRO_CLI");
}

#[test]
fn 旧档案与首包夹具sha256锁定() {
    for (raw, expected) in [
        (
            include_str!("client_adapter/data/cli_system.txt"),
            "f0bf96afb1a597e73bc0819735faa5bd9b122a6dc463049058135cf3b1c447a2",
        ),
        (
            include_str!("client_adapter/data/cli_tools.json"),
            "8a73f77e247672e3add6ea8b92b6a4f0464072611c302d42f5c340aeac5e6f0b",
        ),
        (
            include_str!("client_adapter/data/kiro_tools_1642.json"),
            "389187eae70c511600f80cf231352aa50a9940febd7267a0ec040771122e6ed6",
        ),
        (
            include_str!("client_adapter/data/kiro_tools_1743.json"),
            "357a2a57bcf587dfc6b0564a6ed6b439676879b515b4d0172c9c84481c164c20",
        ),
        (
            include_str!("client_adapter/data/first_claude_request_1642.json"),
            "b8d9e2bd5a3cf213753a7fcfb6d31630b3fec0c527a80e88ebd6324f1fd36ec4",
        ),
        (
            include_str!("client_adapter/data/first_claude_request_1743.json"),
            "5fe34d973eb206c453c6829498410a046f25f9996c12244a7284127baaca0273",
        ),
    ] {
        assert_eq!(machine_id::sha256_hex(raw), expected);
    }
}

#[test]
fn 旧cli工具目录与kiropowers保持原样() {
    let tools = vec![crate::anthropic_types::Tool {
        tool_type: None,
        name: "mcp__docs__search".into(),
        description: "search docs".into(),
        input_schema: json!({"type":"object","properties":{"query":{"type":"string"}}})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
        max_uses: None,
    }];
    let translator = ToolTranslator::new(
        KiroSystemMode::KiroCli,
        ConvertWire::Kiro,
        AdapterClient::ClaudeCode,
        Some(&tools),
    );
    let native = translator.native_tools().unwrap();
    assert_eq!(native.len(), 1);
    assert_eq!(native[0].name, "kiro_powers");
    let history = vec![crate::anthropic_types::Message {
        role: "assistant".into(),
        content: json!([{"type":"tool_use","id":"call-1","name":"mcp__docs__search","input":{"query":"kiro"}}]),
    }];
    let mapped = translator.translate_messages(&history).unwrap();
    assert_eq!(mapped[0].content[0]["name"], "kiro_powers");
    assert_eq!(mapped[0].content[0]["input"]["serverName"], "docs");
    assert_eq!(mapped[0].content[0]["input"]["toolName"], "search");
}

#[test]
fn 非apikey_feature正文与身份ua保持原样() {
    assert_eq!(
        crate::feature_config::feature_request_body(None).unwrap(),
        r#"{"origin":"AI_EDITOR","version":"1.6.42"}"#
    );
    assert_eq!(
        crate::feature_config::feature_request_body(Some(PROFILE)).unwrap(),
        format!(r#"{{"origin":"AI_EDITOR","version":"1.6.42","profileArn":"{PROFILE}"}}"#)
    );
    let (x_amz, ua) = crate::client_profile::sdk_user_agents_r23(
        crate::client_adapter::IdeVersion::V1642,
        SdkService::KiroRuntime,
        MACHINE,
    );
    assert_eq!(
        x_amz,
        "aws-sdk-js/1.0.0 KiroIDE-1.6.42-machine-placeholder-KAS/0.66.153 acp-client/kiro-ide"
    );
    assert_eq!(ua, "aws-sdk-js/1.0.0 ua/2.1 os/linux#7.0.0-43-generic lang/js md/nodejs#24.22.3 api/kiroruntime#1.0.0 m/N KiroIDE-1.6.42-machine-placeholder-KAS/0.66.153 acp-client/kiro-ide");
}

fn normalized_headers(request: &reqwest::Request) -> Vec<(String, String)> {
    request
        .headers()
        .iter()
        .map(|(name, value)| {
            let value = if name.as_str() == "amz-sdk-invocation-id" {
                "<id>".to_string()
            } else {
                value.to_str().unwrap().to_string()
            };
            (name.as_str().to_string(), value)
        })
        .collect()
}

fn pairs(values: &[(&str, &str)]) -> Vec<(String, String)> {
    values
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect()
}

#[test]
fn 非apikey_generate各凭据有序头逐字快照() {
    for (auth_method, token_type) in [
        ("social", None),
        ("IdC", Some("SSO_OIDC")),
        ("external_idp", Some("EXTERNAL_IDP")),
        ("machine_token", Some("KIRO_MACHINE_TOKEN")),
        ("", None),
    ] {
        let account = account(json!({"auth_method":auth_method,"kiro_system_mode":"kiro_ide"}));
        assert!(!machine_id::is_api_key_credential(&account));
        let endpoint = Endpoint {
            base_url: "https://runtime.us-east-1.kiro.dev".into(),
            wire: Wire::KiroRuntime,
        };
        let raw = r#"{"conversationState":{}}"#;
        let request = crate::wire_1642::apply_generate_headers_with_ide(
            reqwest::Client::new().post(endpoint.url()),
            &account,
            &endpoint,
            TOKEN,
            MACHINE,
            raw.len(),
            false,
            "default-v2",
            UaGroup::Control,
            Some(crate::client_adapter::IdeVersion::V1642),
        )
        .body(raw)
        .build()
        .unwrap();
        let mut expected = pairs(&[
            ("content-type", "application/x-amz-json-1.0"),
            (
                "x-amz-target",
                "KiroRuntimeService.GenerateAssistantResponse",
            ),
            ("content-length", "24"),
        ]);
        if let Some(token_type) = token_type {
            expected.push(("tokentype".into(), token_type.into()));
        }
        expected.extend(pairs(&[
            ("x-amzn-kiro-client-attribution", "kiro-ide"),
            ("x-amzn-kiro-mode-identifier", "default-v2"),
            ("x-amzn-kiro-fallback", "0;max=0"),
            ("x-amz-user-agent", "aws-sdk-js/1.0.0 KiroIDE-1.6.42-machine-placeholder-KAS/0.66.153 acp-client/kiro-ide"),
            ("user-agent", "aws-sdk-js/1.0.0 ua/2.1 os/linux#7.0.0-43-generic lang/js md/nodejs#24.22.3 api/kiroruntime#1.0.0 m/N KiroIDE-1.6.42-machine-placeholder-KAS/0.66.153 acp-client/kiro-ide"),
            ("host", "runtime.us-east-1.kiro.dev"),
            ("amz-sdk-invocation-id", "<id>"),
            ("amz-sdk-request", "attempt=1; max=3"),
            ("x-amzn-kiro-attempt", "1;max=3"),
            ("authorization", "Bearer token-placeholder"),
            ("connection", "close"),
        ]));
        assert_eq!(normalized_headers(&request), expected, "{auth_method}");
        assert_eq!(
            request.url().as_str(),
            "https://runtime.us-east-1.kiro.dev/"
        );
        assert_eq!(request.body().unwrap().as_bytes().unwrap(), raw.as_bytes());
    }
}

#[test]
fn 非apikey_responses各凭据有序头逐字快照() {
    for (auth_method, token_type) in [
        ("social", None),
        ("IdC", Some("SSO_OIDC")),
        ("external_idp", Some("EXTERNAL_IDP")),
        ("machine_token", Some("KIRO_MACHINE_TOKEN")),
        ("", None),
    ] {
        let account = account(json!({"auth_method":auth_method,"kiro_system_mode":"kiro_ide"}));
        let endpoint = Endpoint {
            base_url: "https://runtime.us-east-1.kiro.dev".into(),
            wire: Wire::Responses,
        };
        let raw = r#"{"model":"claude-sonnet-4.5"}"#;
        let request = crate::wire_1642::apply_responses_headers_with_ide(
            reqwest::Client::new().post(endpoint.url()),
            &account,
            &endpoint,
            TOKEN,
            MACHINE,
            Some(PROFILE),
            raw.len(),
            false,
            UaGroup::Control,
            Some(crate::client_adapter::IdeVersion::V1743),
        )
        .body(raw)
        .build()
        .unwrap();
        let mut expected = pairs(&[
            ("content-type", "application/json"),
            ("x-amzn-kiro-origin", "AI_EDITOR"),
            ("x-amzn-codewhisperer-optout", "false"),
            ("x-amzn-kiro-profile", PROFILE),
            ("authorization", "Bearer token-placeholder"),
        ]);
        if let Some(token_type) = token_type {
            expected.push(("tokentype".into(), token_type.into()));
        }
        expected.extend(pairs(&[
            (
                "user-agent",
                "KiroIDE 1.7.43 machine-placeholder KAS/0.66.172 acp-client/kiro-ide",
            ),
            ("x-amzn-kiro-attempt", "1;max=3"),
            ("x-amzn-kiro-fallback", "0;max=0"),
            ("content-length", "29"),
            ("host", "runtime.us-east-1.kiro.dev"),
            ("connection", "close"),
        ]));
        assert_eq!(normalized_headers(&request), expected, "{auth_method}");
        assert_eq!(
            request.url().as_str(),
            "https://runtime.us-east-1.kiro.dev/v1/responses"
        );
        assert_eq!(request.body().unwrap().as_bytes().unwrap(), raw.as_bytes());
    }
}

/// 基线 `91b1745` 对下面夹具产出的正文(由基线工作树实跑导出,逐字节锁定)。
const BASELINE_KIRO_CLI_TITLE_BODY: &str = r#"{"model":"simple-task","input":[{"role":"user","content":"旧问题"},{"role":"assistant","content":"先读文件"},{"type":"function_call","call_id":"call-1","name":"read_file","arguments":"{\"limit\":2,\"offset\":1,\"path\":\"/x\"}"},{"type":"function_call","call_id":"call-2","name":"execute_bash","arguments":"{\"command\":\"ls\",\"timeout\":5}"},{"role":"user","content":"给这个会话起个标题"}],"tools":[{"type":"function","name":"read_file","description":"读取文件","parameters":{"type":"object"}}],"stream":true,"origin":"KIRO_CLI","profileArn":"arn:placeholder","metadata":{"kiro:agent_mode":"session-title","kiro:mode_identifier":"session-title","kiro:conversation_id":"03c28f0c-f525-4e50-9234-56789abcdef0","kiro:root_conversation_id":"03c28f0c-f525-4e50-9234-56789abcdef0","kiro:agent_continuation_id":"continuation-1"}}"#;

/// 非 ksk_ + `kiro_system_mode=kiro_cli` + Responses **标题**请求 + 历史含工具调用:
/// 正文必须与基线 `91b1745` **逐字节一致**。
///
/// 这条锁的是 `responses.rs` 里 `adapted` 的判据:基线只看 agent_mode
/// (`session-title` 不在 `DEFAULT_V2 | SUB_AGENT` 内 → false),历史 tool_use 的 Object
/// 入参按 `serde_json` 原样序列化。CLI39 改造一度用 `origin == KIRO_CLI` 反推 ksk_,
/// 会把这些**非 ksk_** 账号的入参键序改掉;现在改回显式 `is_cli39` 标志。
#[test]
fn 非ksk的kiro_cli标题请求正文与基线逐字节一致() {
    use crate::kiro_types::conversation::{
        AssistantMessage, ConversationState, CurrentMessage, HistoryAssistantMessage,
        HistoryUserMessage, Message, UserInputMessage, UserInputMessageContext,
    };
    use crate::kiro_types::request::KiroRequest;
    use crate::kiro_types::tool::{InputSchema, Tool, ToolSpecification, ToolUseEntry};

    let model = "claude-sonnet-5.5";
    let tool = Tool {
        tool_specification: ToolSpecification {
            name: "read_file".into(),
            description: "读取文件".into(),
            input_schema: InputSchema::from_json(json!({"type": "object"})),
        },
    };
    let current = UserInputMessage::new("给这个会话起个标题", "simple-task")
        .with_context(UserInputMessageContext::new().with_tools(vec![tool]));
    let assistant = AssistantMessage::new("先读文件").with_tool_uses(vec![
        ToolUseEntry::new("call-1", "read_file")
            .with_input(json!({"path": "/x", "offset": 1, "limit": 2})),
        ToolUseEntry::new("call-2", "execute_bash")
            .with_input(json!({"timeout": 5, "command": "ls"})),
    ]);
    let state = ConversationState::new("03c28f0c-f525-ee50-1234-56789abcdef0")
        .with_current_message(CurrentMessage::new(current))
        .with_history(vec![
            Message::User(HistoryUserMessage::new("旧问题", model)),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant,
            }),
        ])
        .with_agent_continuation_id("continuation-1");
    let request = KiroRequest {
        conversation_state: state,
        profile_arn: Some(PROFILE.into()),
        additional_model_request_fields: None,
        agent_mode: Some("session-title".into()),
        system_prompt: None,
    };

    let account = account(json!({"refresh_token": "rt", "kiro_system_mode": "kiro_cli"}));
    assert!(!machine_id::is_api_key_credential(&account));
    assert_eq!(
        KiroSystemMode::for_account(&account),
        KiroSystemMode::KiroCli,
        "夹具必须真的是非 ksk_ 的 kiro_cli 账号"
    );
    let origin = KiroSystemMode::for_account(&account).origin();
    assert_eq!(origin, "KIRO_CLI");

    let baseline = crate::responses::request_body_with_profile_and_origin(
        &request,
        crate::responses::ResponseBodyProfile {
            default_v2_mode: false,
            session_title: true,
            is_cli39: false,
        },
        origin,
    )
    .unwrap();
    assert_eq!(
        baseline, BASELINE_KIRO_CLI_TITLE_BODY,
        "非 ksk_ 正文必须与 91b1745 逐字节一致"
    );
    // 显式 ksk_ 标志才走抓包字段序重排(反向证明判据来自标志而不是 origin)。
    let cli39 = crate::responses::request_body_with_profile_and_origin(
        &request,
        crate::responses::ResponseBodyProfile {
            default_v2_mode: false,
            session_title: true,
            is_cli39: true,
        },
        origin,
    )
    .unwrap();
    assert_ne!(cli39, baseline, "ksk_ 才允许重排历史工具入参");
}
