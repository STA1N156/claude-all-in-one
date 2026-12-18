//! 历史 `runtime/q-rest/q` 的基线 golden。
//! 期望值按 git HEAD（d1446bd）`endpoint.rs` 与 `headers.rs` 推导，不改历史生产代码。

use gw_core::account::Account;

const MACHINE: &str = "machine-placeholder";
const TOKEN: &str = "token-placeholder";
const VERSION: &str = "1.0.212";
const BODY: &str = r#"{"conversationState":{}}"#;

fn account(choice: &str) -> Account {
    Account {
        account_id: "legacy-golden".into(),
        provider: "kiro".into(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: [(
            "kiro_endpoint".into(),
            serde_json::Value::String(choice.into()),
        )]
        .into(),
    }
}

fn assert_golden(choice: &str, expected_url: &str, target: Option<&str>) {
    let account = account(choice);
    let endpoint = crate::endpoint::resolve_with(&account, "us-east-1", None, false);
    let request = crate::headers::apply_streaming_headers(
        reqwest::Client::new().post(endpoint.url()),
        &account,
        &endpoint,
        TOKEN,
        MACHINE,
        VERSION,
    )
    .body(BODY.to_owned())
    .build()
    .unwrap();
    assert_eq!(request.method(), reqwest::Method::POST);
    assert_eq!(request.url().as_str(), expected_url);
    let names: Vec<&str> = request.headers().keys().map(|name| name.as_str()).collect();
    let mut expected = vec!["content-type"];
    if target.is_some() {
        expected.push("x-amz-target");
    }
    expected.extend([
        "accept",
        "x-amzn-kiro-agent-mode",
        "x-amzn-codewhisperer-optout",
        "x-amz-user-agent",
        "user-agent",
        "host",
        "amz-sdk-invocation-id",
        "amz-sdk-request",
        "authorization",
    ]);
    assert_eq!(names, expected, "git HEAD 的 {choice} 头插入序必须保持");
    let headers = request.headers();
    assert_eq!(headers["accept"], "application/vnd.amazon.eventstream");
    assert_eq!(headers["x-amzn-kiro-agent-mode"], "vibe");
    assert_eq!(headers["x-amzn-codewhisperer-optout"], "true");
    assert_eq!(
        headers["x-amz-user-agent"],
        "aws-sdk-js/1.0.34 KiroIDE-1.0.212-machine-placeholder"
    );
    assert_eq!(headers["user-agent"], "aws-sdk-js/1.0.34 ua/2.1 os/darwin#24.6.0 lang/js md/nodejs#22.22.0 api/codewhispererstreaming#1.0.34 KiroIDE-1.0.212-machine-placeholder");
    assert_eq!(headers["amz-sdk-request"], "attempt=1; max=3");
    assert_eq!(headers["authorization"], "Bearer token-placeholder");
    assert!(!headers["amz-sdk-invocation-id"].is_empty());
    if let Some(target) = target {
        assert_eq!(headers["x-amz-target"], target);
    } else {
        assert!(!headers.contains_key("x-amz-target"));
    }
    let body = request.body().and_then(|body| body.as_bytes()).unwrap();
    assert_eq!(std::str::from_utf8(body).unwrap(), BODY);
}

#[test]
fn 基线_runtime完整golden() {
    assert_golden(
        "runtime",
        "https://runtime.us-east-1.kiro.dev/generateAssistantResponse",
        None,
    );
}

#[test]
fn 基线_q_rest完整golden() {
    assert_golden(
        "q-rest",
        "https://q.us-east-1.amazonaws.com/generateAssistantResponse",
        None,
    );
}

#[test]
fn 基线_q完整golden() {
    assert_golden(
        "q",
        "https://q.us-east-1.amazonaws.com/",
        Some("AmazonCodeWhispererStreamingService.GenerateAssistantResponse"),
    );
}
