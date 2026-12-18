use super::*;
use crate::endpoint::Wire;

const MID: &str = "machine-placeholder";
const ARN: &str = "arn:placeholder";
const TOKEN: &str = "token-placeholder";

fn account(extra: serde_json::Value) -> Account {
    let mut account = Account {
        account_id: "golden-account".into(),
        provider: "kiro".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: Default::default(),
    };
    if let serde_json::Value::Object(values) = extra {
        account.extra.extend(values);
    }
    account
}

fn idc() -> Account {
    account(serde_json::json!({"auth_method":"IdC", "profile_arn":ARN}))
}

fn endpoint(wire: Wire) -> Endpoint {
    Endpoint {
        base_url: "https://runtime.us-east-1.kiro.dev".into(),
        wire,
    }
}

fn names(request: &reqwest::Request) -> Vec<&str> {
    request.headers().keys().map(|key| key.as_str()).collect()
}

fn body(request: &reqwest::Request) -> &str {
    std::str::from_utf8(request.body().and_then(|body| body.as_bytes()).unwrap()).unwrap()
}

fn responses_request(session_title: bool, account: &Account) -> reqwest::Request {
    let endpoint = endpoint(Wire::Responses);
    let raw = if session_title {
        r#"{"model":"simple-task"}"#
    } else {
        r#"{"model":"claude-sonnet-5.5"}"#
    };
    apply_responses_headers(
        reqwest::Client::new().post(endpoint.url()),
        account,
        &endpoint,
        TOKEN,
        MID,
        Some(ARN),
        raw.len(),
        session_title,
        UaGroup::Control,
    )
    .body(raw.to_owned())
    .build()
    .unwrap()
}

#[test]
fn 真机_responses主对话golden() {
    let request = responses_request(false, &idc());
    assert_eq!(
        request.url().as_str(),
        "https://runtime.us-east-1.kiro.dev/v1/responses"
    );
    assert_eq!(
        names(&request),
        [
            "content-type",
            "x-amzn-kiro-origin",
            "x-amzn-codewhisperer-optout",
            "x-amzn-kiro-profile",
            "authorization",
            "tokentype",
            "user-agent",
            "x-amzn-kiro-attempt",
            "x-amzn-kiro-fallback",
            "content-length",
            "host",
            "connection",
        ]
    );
    let headers = request.headers();
    assert_eq!(headers["x-amzn-codewhisperer-optout"], "false");
    assert_eq!(headers["authorization"], "Bearer token-placeholder");
    assert_eq!(headers["tokentype"], "SSO_OIDC");
    assert_eq!(
        headers["user-agent"],
        "KiroIDE 1.6.42 machine-placeholder KAS/0.66.153 acp-client/kiro-ide"
    );
    assert_eq!(headers["x-amzn-kiro-attempt"], "1;max=3");
    assert_eq!(headers["x-amzn-kiro-fallback"], "0;max=0");
    assert_eq!(body(&request), r#"{"model":"claude-sonnet-5.5"}"#);
    for absent in [
        "accept",
        "amz-sdk-invocation-id",
        "amz-sdk-request",
        "x-amz-user-agent",
        "x-amzn-kiro-agent-mode",
        "redirect-for-internal",
    ] {
        assert!(!headers.contains_key(absent), "Responses 不应包含 {absent}");
    }
}

#[test]
fn 真机_responses标题无attempt保留fallback() {
    let request = responses_request(true, &idc());
    assert_eq!(
        names(&request),
        [
            "content-type",
            "x-amzn-kiro-origin",
            "x-amzn-codewhisperer-optout",
            "x-amzn-kiro-profile",
            "authorization",
            "tokentype",
            "user-agent",
            "x-amzn-kiro-fallback",
            "content-length",
            "host",
            "connection",
        ]
    );
    assert!(!request.headers().contains_key("x-amzn-kiro-attempt"));
    assert_eq!(request.headers()["x-amzn-kiro-fallback"], "0;max=0");
    assert_eq!(body(&request), r#"{"model":"simple-task"}"#);
}

#[test]
fn optout账号覆盖可写true() {
    let account = account(serde_json::json!({"auth_method":"IdC", "kiro_optout":true}));
    let request = responses_request(false, &account);
    assert_eq!(request.headers()["x-amzn-codewhisperer-optout"], "true");
}

#[test]
fn 静态_generate_awsJson头链golden() {
    let account = account(serde_json::json!({"auth_method":"IdC", "kiro_optout":true}));
    let endpoint = endpoint(Wire::KiroRuntime);
    let raw = r#"{"conversationState":{}}"#;
    let request = apply_generate_headers(
        reqwest::Client::new().post(endpoint.url()),
        &account,
        &endpoint,
        TOKEN,
        MID,
        raw.len(),
        false,
        "default-v2",
        UaGroup::Control,
    )
    .body(raw.to_owned())
    .build()
    .unwrap();
    assert_eq!(
        request.url().as_str(),
        "https://runtime.us-east-1.kiro.dev/"
    );
    assert_eq!(
        names(&request),
        [
            "content-type",
            "x-amz-target",
            "content-length",
            "x-amzn-codewhisperer-optout",
            "tokentype",
            "x-amzn-kiro-client-attribution",
            "x-amzn-kiro-mode-identifier",
            "x-amzn-kiro-fallback",
            "user-agent",
            "x-amz-user-agent",
            "host",
            "amz-sdk-invocation-id",
            "amz-sdk-request",
            "x-amzn-kiro-attempt",
            "authorization",
            "connection",
        ]
    );
    let headers = request.headers();
    assert_eq!(
        headers["x-amz-target"],
        "KiroRuntimeService.GenerateAssistantResponse"
    );
    assert_eq!(headers["user-agent"], "aws-sdk-js/1.0.0 ua/2.1 os/darwin#24.6.0 lang/js md/nodejs#24.22.3 api/kiroruntime#1.0.0 m/N,E KiroIDE-1.6.42-machine-placeholder-KAS/0.66.153 acp-client/kiro-ide");
    assert_eq!(
        headers["x-amz-user-agent"],
        "aws-sdk-js/1.0.0 KiroIDE-1.6.42-machine-placeholder-KAS/0.66.153 acp-client/kiro-ide"
    );
    assert_eq!(headers["amz-sdk-request"], "attempt=1; max=3");
    assert_eq!(headers["x-amzn-kiro-attempt"], "1;max=3");
    assert!(!headers.contains_key("accept"));
    assert!(!headers.contains_key("x-amzn-kiro-agent-mode"));
    assert_eq!(body(&request), raw);
}

#[test]
fn 静态_generate标题首包max1() {
    let endpoint = endpoint(Wire::KiroRuntime);
    let raw = r#"{"conversationState":{}}"#;
    let request = apply_generate_headers(
        reqwest::Client::new().post(endpoint.url()),
        &idc(),
        &endpoint,
        TOKEN,
        MID,
        raw.len(),
        true,
        "default-v2",
        UaGroup::Control,
    )
    .body(raw.to_owned())
    .build()
    .unwrap();
    assert_eq!(request.headers()["amz-sdk-request"], "attempt=1; max=1");
    assert_eq!(request.headers()["x-amzn-kiro-attempt"], "1;max=1");
    assert_eq!(request.headers()["x-amzn-kiro-fallback"], "0;max=0");
}

fn aws_json_request(operation: AwsJsonOperation, raw: &str, ua_group: UaGroup) -> reqwest::Request {
    let base = if matches!(operation, AwsJsonOperation::FeatureConfiguration) {
        "https://runtime.us-east-1.kiro.dev"
    } else {
        "https://management.us-east-1.kiro.dev"
    };
    apply_aws_json_headers(
        reqwest::Client::new().post(format!("{base}/")),
        &idc(),
        base,
        TOKEN,
        MID,
        raw.len(),
        operation,
        ua_group,
    )
    .body(raw.to_owned())
    .build()
    .unwrap()
}

#[test]
fn 真机_feature_golden且强制control_ua() {
    let raw = crate::feature_config::feature_request_body(Some("<redacted>")).unwrap();
    let request = aws_json_request(
        AwsJsonOperation::FeatureConfiguration,
        &raw,
        UaGroup::Experiment,
    );
    assert_eq!(
        names(&request),
        [
            "content-type",
            "x-amz-target",
            "content-length",
            "tokentype",
            "x-amz-user-agent",
            "user-agent",
            "host",
            "amz-sdk-invocation-id",
            "amz-sdk-request",
            "authorization",
            "connection",
        ]
    );
    let headers = request.headers();
    assert_eq!(
        headers["x-amz-target"],
        "KiroRuntimeService.GetFeatureConfiguration"
    );
    assert_eq!(
        headers["x-amz-user-agent"],
        "aws-sdk-js/1.0.0 KiroIDE-1.6.42-machine-placeholder-KAS/0.66.153 acp-client/kiro-ide"
    );
    assert_eq!(headers["user-agent"], "aws-sdk-js/1.0.0 ua/2.1 os/darwin#24.6.0 lang/js md/nodejs#24.22.3 api/kiroruntime#1.0.0 m/N,E KiroIDE-1.6.42-machine-placeholder-KAS/0.66.153 acp-client/kiro-ide");
    assert_eq!(headers["amz-sdk-request"], "attempt=1; max=1");
    assert!(!headers.contains_key("x-amzn-codewhisperer-optout"));
    assert!(!headers.contains_key("x-amzn-kiro-attempt"));
    assert_eq!(
        body(&request),
        r#"{"origin":"AI_EDITOR","version":"1.6.42","profileArn":"<redacted>"}"#
    );
}

#[test]
fn 真机_kas_list与usage_golden() {
    let list_raw =
        r#"{"origin":"AI_EDITOR","nextToken":"next-placeholder","profileArn":"arn:placeholder"}"#;
    let list = aws_json_request(
        AwsJsonOperation::ListAvailableModels,
        list_raw,
        UaGroup::Control,
    );
    assert_eq!(
        list.headers()["x-amz-target"],
        "KiroControlPlaneBearerService.ListAvailableModels"
    );
    assert_eq!(list.headers()["amz-sdk-request"], "attempt=1; max=3");
    assert_eq!(list.headers()["user-agent"], "aws-sdk-js/1.0.0 ua/2.1 os/darwin#24.6.0 lang/js md/nodejs#24.22.3 api/kirocontrolplanebearer#1.0.0 m/N,E KiroIDE-1.6.42-machine-placeholder-KAS/0.66.153 acp-client/kiro-ide");
    assert_eq!(body(&list), list_raw);
    let usage_raw = r#"{"profileArn":"arn:placeholder","origin":"AI_EDITOR"}"#;
    let usage = aws_json_request(
        AwsJsonOperation::KasUsageLimits,
        usage_raw,
        UaGroup::Control,
    );
    assert_eq!(
        usage.headers()["x-amz-target"],
        "KiroControlPlaneBearerService.GetUsageLimits"
    );
    assert_eq!(usage.headers()["amz-sdk-request"], "attempt=1; max=1");
    assert_eq!(body(&usage), usage_raw);
    for request in [&list, &usage] {
        assert_eq!(
            names(request),
            [
                "content-type",
                "x-amz-target",
                "content-length",
                "tokentype",
                "x-amz-user-agent",
                "user-agent",
                "host",
                "amz-sdk-invocation-id",
                "amz-sdk-request",
                "authorization",
                "connection",
            ]
        );
    }
}

#[test]
fn 真机_桌面usage无tokentype且max3() {
    let request = apply_desktop_usage_headers(
        reqwest::Client::new().get("https://management.us-east-1.kiro.dev/getUsageLimits?origin=AI_EDITOR&profileArn=arn%3Aplaceholder&resourceType=AGENTIC_REQUEST"),
        &idc(),
        "management.us-east-1.kiro.dev",
        TOKEN,
        MID,
    )
    .build()
    .unwrap();
    assert_eq!(
        names(&request),
        [
            "x-amz-user-agent",
            "user-agent",
            "host",
            "amz-sdk-invocation-id",
            "amz-sdk-request",
            "authorization",
            "connection",
        ]
    );
    assert_eq!(request.headers()["amz-sdk-request"], "attempt=1; max=3");
    assert_eq!(request.headers()["user-agent"], "aws-sdk-js/1.0.0 ua/2.1 os/darwin#24.6.0 lang/js md/nodejs#24.22.3 api/codewhispererruntime#1.0.0 m/N,E KiroIDE-1.6.42-machine-placeholder");
    assert!(!request.headers().contains_key("tokentype"));
}

#[test]
fn 真机_idc刷新golden() {
    let raw = r#"{"clientId":"client-placeholder","clientSecret":"secret-placeholder","grantType":"refresh_token","refreshToken":"refresh-placeholder"}"#;
    let request = apply_idc_refresh_headers(
        reqwest::Client::new().post("https://oidc.us-east-1.amazonaws.com/token"),
        "us-east-1",
        raw.len(),
    )
    .body(raw.to_owned())
    .build()
    .unwrap();
    assert_eq!(
        names(&request),
        [
            "content-type",
            "content-length",
            "x-amz-user-agent",
            "user-agent",
            "host",
            "amz-sdk-invocation-id",
            "amz-sdk-request",
            "connection",
        ]
    );
    assert_eq!(
        request.headers()["x-amz-user-agent"],
        "aws-sdk-js/3.980.0 KiroIDE"
    );
    assert_eq!(request.headers()["user-agent"], "aws-sdk-js/3.980.0 ua/2.1 os/darwin#24.6.0 lang/js md/nodejs#24.22.3 api/sso-oidc#3.980.0 m/E KiroIDE");
    assert_eq!(request.headers()["amz-sdk-request"], "attempt=1; max=4");
    assert!(!request.headers().contains_key("accept"));
    assert!(!request.headers().contains_key("tokentype"));
    assert_eq!(body(&request), raw);
}

#[test]
fn 静态_social刷新只换1_6_42_ua() {
    let raw = r#"{"refreshToken":"refresh-placeholder"}"#;
    let request = apply_social_refresh_headers(
        reqwest::Client::new().post("https://prod.us-east-1.auth.desktop.kiro.dev/refreshToken"),
        "prod.us-east-1.auth.desktop.kiro.dev",
        MID,
        raw.len(),
    )
    .body(raw.to_owned())
    .build()
    .unwrap();
    assert_eq!(
        names(&request),
        [
            "accept",
            "content-type",
            "content-length",
            "user-agent",
            "accept-encoding",
            "host",
            "connection",
        ]
    );
    assert_eq!(
        request.headers()["user-agent"],
        "KiroIDE-1.6.42-machine-placeholder"
    );
    assert!(!request.headers().contains_key("tokentype"));
    assert!(!request.headers().contains_key("authorization"));
    assert_eq!(body(&request), raw);
}

#[test]
fn 桌面usage只保留external与api_key_tokentype() {
    for (account, expected) in [
        (
            account(serde_json::json!({"auth_method":"external_idp"})),
            "EXTERNAL_IDP",
        ),
        (
            account(serde_json::json!({"auth_method":"api_key", "kiro_api_key":"ksk_placeholder"})),
            "API_KEY",
        ),
    ] {
        let request = apply_desktop_usage_headers(
            reqwest::Client::new().get("https://management.us-east-1.kiro.dev/getUsageLimits"),
            &account,
            "management.us-east-1.kiro.dev",
            TOKEN,
            MID,
        )
        .build()
        .unwrap();
        assert_eq!(request.headers()["tokentype"], expected);
    }
}

#[test]
fn tokentype覆盖Idc_machine_social_external与api_key() {
    for (extra, expected) in [
        (serde_json::json!({"auth_method":"IdC"}), Some("SSO_OIDC")),
        (
            serde_json::json!({"auth_method":"machine_token"}),
            Some("KIRO_MACHINE_TOKEN"),
        ),
        (
            serde_json::json!({"auth_method":"external_idp"}),
            Some("EXTERNAL_IDP"),
        ),
        (serde_json::json!({"auth_method":"social"}), None),
        (
            serde_json::json!({"auth_method":"api_key", "kiro_api_key":"ksk_placeholder"}),
            Some("API_KEY"),
        ),
    ] {
        let request = responses_request(false, &account(extra));
        assert_eq!(
            request
                .headers()
                .get("tokentype")
                .map(|value| value.to_str().unwrap()),
            expected
        );
    }
}
