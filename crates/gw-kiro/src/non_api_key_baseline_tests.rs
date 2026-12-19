//! ksk_ CLI39 改造前的非 API Key 基线；本文件只使用伪占位数据。

use gw_core::account::Account;
use serde_json::{json, Value};

use crate::client_adapter::KiroSystemMode;
use crate::client_profile::UaGroup;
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
fn 非apikey模式一律kiro_ide() {
    for extra in [
        json!({"refresh_token":"rt"}),
        json!({"refresh_token":"rt","kiro_system_mode":"legacy"}),
        json!({"refresh_token":"rt","kiro_system_mode":"kiro_ide"}),
        json!({"refresh_token":"rt","kiro_system_mode":"kiro_cli"}),
        json!({"refresh_token":"rt","kiro_endpoint":"auto"}),
        json!({"refresh_token":"rt","kiro_endpoint":"generate"}),
        json!({"refresh_token":"rt","kiro_endpoint":"responses"}),
        json!({"refresh_token":"rt","kiro_endpoint":"runtime"}),
        json!({"refresh_token":"rt","kiro_endpoint":"q-rest"}),
        json!({"refresh_token":"rt","kiro_endpoint":"q"}),
        json!({"auth_method":"api_key","refresh_token":"rt"}),
    ] {
        let account = account(extra.clone());
        assert!(!machine_id::is_api_key_credential(&account));
        assert_eq!(
            KiroSystemMode::for_account(&account),
            KiroSystemMode::KiroIde,
            "{extra} 一律 kiro_ide"
        );
    }
    assert_eq!(KiroSystemMode::KiroIde.as_str(), "kiro_ide");
    assert_eq!(KiroSystemMode::KiroIde.origin(), "AI_EDITOR");
    assert_eq!(KiroSystemMode::KiroCliApiKey.origin(), "KIRO_CLI");
}

#[test]
fn 旧档案与首包夹具sha256锁定() {
    for (raw, expected) in [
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
fn 非apikey_feature正文与身份ua保持原样() {
    assert_eq!(
        crate::feature_config::feature_request_body(None).unwrap(),
        r#"{"origin":"AI_EDITOR","version":"1.6.42"}"#
    );
    assert_eq!(
        crate::feature_config::feature_request_body(Some(PROFILE)).unwrap(),
        format!(r#"{{"origin":"AI_EDITOR","version":"1.6.42","profileArn":"{PROFILE}"}}"#)
    );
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
