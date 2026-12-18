//! CLI39 独立请求头链；调用方必须已经用 `is_api_key_credential` 分流。

use super::profile::{self, Service};
use crate::endpoint::Endpoint;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AwsJsonOperation {
    KasProfile,
    ListAvailableModels,
    UsageLimits,
    FeatureConfiguration,
    InvokeMcp,
}

impl AwsJsonOperation {
    fn target(self) -> &'static str {
        match self {
            Self::KasProfile => "KiroControlPlaneBearerService.GetProfile",
            Self::ListAvailableModels => "KiroControlPlaneBearerService.ListAvailableModels",
            Self::UsageLimits => "KiroControlPlaneBearerService.GetUsageLimits",
            Self::FeatureConfiguration => "KiroRuntimeService.GetFeatureConfiguration",
            Self::InvokeMcp => "KiroRuntimeService.InvokeMCP",
        }
    }

    fn service(self) -> Service {
        match self {
            Self::KasProfile | Self::ListAvailableModels | Self::UsageLimits => {
                Service::KiroControlPlaneBearer
            }
            Self::FeatureConfiguration | Self::InvokeMcp => Service::KiroRuntime,
        }
    }

    fn max_attempts(self) -> u8 {
        match self {
            Self::KasProfile | Self::UsageLimits | Self::FeatureConfiguration => 1,
            Self::ListAvailableModels | Self::InvokeMcp => 3,
        }
    }

    fn user_agents(self) -> (String, String) {
        match self {
            Self::KasProfile => profile::kas_profile_user_agents(),
            Self::FeatureConfiguration => profile::control_user_agents(self.service(), true, true),
            Self::ListAvailableModels | Self::UsageLimits => {
                profile::control_user_agents(self.service(), false, true)
            }
            Self::InvokeMcp => profile::control_user_agents(self.service(), false, false),
        }
    }
}

pub(crate) fn apply_aws_json_headers(
    rb: reqwest::RequestBuilder,
    base_url: &str,
    api_key: &str,
    body_len: usize,
    operation: AwsJsonOperation,
    invocation_id: &str,
) -> reqwest::RequestBuilder {
    let (x_amz, user_agent) = operation.user_agents();
    rb.header("content-type", "application/x-amz-json-1.0")
        .header("x-amz-target", operation.target())
        .header("content-length", body_len.to_string())
        .header("TokenType", "API_KEY")
        .header("x-amz-user-agent", x_amz)
        .header("user-agent", user_agent)
        .header("host", crate::headers::host_header(base_url))
        .header("amz-sdk-invocation-id", invocation_id)
        .header(
            "amz-sdk-request",
            format!("attempt=1; max={}", operation.max_attempts()),
        )
        .header("authorization", format!("Bearer {api_key}"))
        .header("connection", "close")
}

pub(crate) fn apply_generate_headers(
    rb: reqwest::RequestBuilder,
    endpoint: &Endpoint,
    api_key: &str,
    body_len: usize,
    session_title: bool,
    invocation_id: &str,
    kiro_max_attempts: u8,
) -> reqwest::RequestBuilder {
    let sdk_max_attempts = if session_title { 1 } else { 3 };
    let (x_amz, user_agent) = profile::generate_user_agents(session_title);
    rb.header("content-type", "application/x-amz-json-1.0")
        .header(
            "x-amz-target",
            "KiroRuntimeService.GenerateAssistantResponse",
        )
        .header("content-length", body_len.to_string())
        .header("TokenType", "API_KEY")
        .header(
            "x-amzn-kiro-client-attribution",
            profile::client_attribution(),
        )
        .header("x-amzn-kiro-mode-identifier", "vibe")
        .header("x-amzn-kiro-fallback", "0;max=0")
        .header("x-amz-user-agent", x_amz)
        .header("user-agent", user_agent)
        .header("host", crate::headers::host_header(&endpoint.base_url))
        .header("amz-sdk-invocation-id", invocation_id)
        .header(
            "amz-sdk-request",
            format!("attempt=1; max={sdk_max_attempts}"),
        )
        .header("x-amzn-kiro-attempt", format!("1;max={kiro_max_attempts}"))
        .header("authorization", format!("Bearer {api_key}"))
        .header("connection", "close")
}

pub(crate) fn apply_responses_headers(
    rb: reqwest::RequestBuilder,
    endpoint: &Endpoint,
    api_key: &str,
    body_len: usize,
) -> reqwest::RequestBuilder {
    rb.header("content-type", "application/json")
        .header("x-amzn-kiro-origin", profile::origin())
        .header("x-amzn-codewhisperer-optout", "false")
        .header("authorization", format!("Bearer {api_key}"))
        .header("TokenType", "API_KEY")
        .header("user-agent", profile::responses_user_agent())
        .header("x-amzn-kiro-attempt", "1;max=3")
        .header("x-amzn-kiro-fallback", "0;max=0")
        .header("content-length", body_len.to_string())
        .header("host", crate::headers::host_header(&endpoint.base_url))
        .header("connection", "close")
}

pub(crate) fn apply_native_usage_headers(
    rb: reqwest::RequestBuilder,
    host: &str,
    api_key: &str,
    body_len: usize,
    invocation_id: &str,
) -> reqwest::RequestBuilder {
    let (x_amz, user_agent) = profile::native_profile_user_agents(1);
    rb.header("content-type", "application/x-amz-json-1.0")
        .header("x-amz-target", "AmazonCodeWhispererService.GetUsageLimits")
        .header("content-length", body_len.to_string())
        .header("user-agent", user_agent)
        .header("x-amz-user-agent", x_amz)
        .header("x-amzn-codewhisperer-optout", "false")
        .header("tokentype", "API_KEY")
        .header("authorization", format!("Bearer {api_key}"))
        .header("amz-sdk-request", "attempt=1; max=3")
        .header("amz-sdk-invocation-id", invocation_id)
        .header("accept", "*/*")
        .header("accept-encoding", "gzip")
        .header("host", host)
}

pub(crate) fn apply_native_profile_headers(
    rb: reqwest::RequestBuilder,
    host: &str,
    api_key: &str,
    attempt: u8,
    invocation_id: &str,
    ttl: Option<&str>,
) -> reqwest::RequestBuilder {
    let (x_amz, user_agent) = profile::native_profile_user_agents(attempt);
    let sdk_request = match ttl {
        Some(ttl) => format!("ttl={ttl}; attempt={attempt}; max=3"),
        None => format!("attempt={attempt}; max=3"),
    };
    rb.header("content-type", "application/x-amz-json-1.0")
        .header("x-amz-target", "AmazonCodeWhispererService.GetProfile")
        .header("content-length", "2")
        .header("user-agent", user_agent)
        .header("x-amz-user-agent", x_amz)
        .header("x-amzn-codewhisperer-optout", "false")
        .header("tokentype", "API_KEY")
        .header("authorization", format!("Bearer {api_key}"))
        .header("amz-sdk-request", sdk_request)
        .header("amz-sdk-invocation-id", invocation_id)
        .header("accept", "*/*")
        .header("accept-encoding", "gzip")
        .header("host", host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::Wire;

    fn names(request: &reqwest::Request) -> Vec<&str> {
        request.headers().keys().map(|name| name.as_str()).collect()
    }

    #[test]
    fn generate与responses头序符合第6轮抓包() {
        let endpoint = Endpoint {
            base_url: "https://runtime.us-east-1.kiro.dev".into(),
            wire: Wire::KiroRuntime,
        };
        let generate = apply_generate_headers(
            reqwest::Client::new().post(endpoint.url()),
            &endpoint,
            "key-placeholder",
            24,
            false,
            "id-fixed",
            3,
        )
        .body(r#"{"conversationState":{}}"#)
        .build()
        .unwrap();
        assert_eq!(
            names(&generate),
            [
                "content-type",
                "x-amz-target",
                "content-length",
                "tokentype",
                "x-amzn-kiro-client-attribution",
                "x-amzn-kiro-mode-identifier",
                "x-amzn-kiro-fallback",
                "x-amz-user-agent",
                "user-agent",
                "host",
                "amz-sdk-invocation-id",
                "amz-sdk-request",
                "x-amzn-kiro-attempt",
                "authorization",
                "connection",
            ]
        );
        assert_eq!(generate.headers()["x-amzn-kiro-mode-identifier"], "vibe");
        assert_eq!(generate.headers()["amz-sdk-request"], "attempt=1; max=3");
        assert_eq!(generate.headers()["x-amzn-kiro-attempt"], "1;max=3");
        assert!(!generate.headers().contains_key("x-amzn-kiro-profile"));
        assert!(!generate
            .headers()
            .contains_key("x-amzn-codewhisperer-optout"));

        let responses = apply_responses_headers(
            reqwest::Client::new().post("https://runtime.us-east-1.kiro.dev/v1/responses"),
            &endpoint,
            "key-placeholder",
            2,
        )
        .body("{}")
        .build()
        .unwrap();
        assert_eq!(
            names(&responses),
            [
                "content-type",
                "x-amzn-kiro-origin",
                "x-amzn-codewhisperer-optout",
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
        assert_eq!(responses.headers()["x-amzn-codewhisperer-optout"], "false");
        assert_eq!(responses.headers()["x-amzn-kiro-origin"], "KIRO_CLI");
        assert!(!responses.headers().contains_key("amz-sdk-request"));
    }

    #[test]
    fn 实抓第6条的kiro_max4可与sdk_max3分别表达() {
        let endpoint = Endpoint {
            base_url: "https://runtime.us-east-1.kiro.dev".into(),
            wire: Wire::KiroRuntime,
        };
        let request = apply_generate_headers(
            reqwest::Client::new().post(endpoint.url()),
            &endpoint,
            "key-placeholder",
            2,
            false,
            "id-fixed",
            4,
        )
        .body("{}")
        .build()
        .unwrap();
        assert_eq!(request.headers()["amz-sdk-request"], "attempt=1; max=3");
        assert_eq!(request.headers()["x-amzn-kiro-attempt"], "1;max=4");
    }

    #[test]
    fn rust与kas控制面头序和重试语义分开() {
        let native = apply_native_profile_headers(
            reqwest::Client::new().post("https://management.us-east-1.kiro.dev/"),
            "management.us-east-1.kiro.dev",
            "key-placeholder",
            2,
            "id-fixed",
            Some("20261218T062332Z"),
        )
        .body("{}")
        .build()
        .unwrap();
        assert_eq!(
            names(&native),
            [
                "content-type",
                "x-amz-target",
                "content-length",
                "user-agent",
                "x-amz-user-agent",
                "x-amzn-codewhisperer-optout",
                "tokentype",
                "authorization",
                "amz-sdk-request",
                "amz-sdk-invocation-id",
                "accept",
                "accept-encoding",
                "host",
            ]
        );
        assert_eq!(
            native.headers()["amz-sdk-request"],
            "ttl=20261218T062332Z; attempt=2; max=3"
        );
        assert_eq!(native.headers()["amz-sdk-invocation-id"], "id-fixed");
        assert_eq!(
            native.headers()["user-agent"]
                .to_str()
                .unwrap()
                .matches("md/appVersion-3.9.0")
                .count(),
            2
        );

        for (operation, target, max) in [
            (
                AwsJsonOperation::KasProfile,
                "KiroControlPlaneBearerService.GetProfile",
                1,
            ),
            (
                AwsJsonOperation::ListAvailableModels,
                "KiroControlPlaneBearerService.ListAvailableModels",
                3,
            ),
            (
                AwsJsonOperation::UsageLimits,
                "KiroControlPlaneBearerService.GetUsageLimits",
                1,
            ),
            (
                AwsJsonOperation::FeatureConfiguration,
                "KiroRuntimeService.GetFeatureConfiguration",
                1,
            ),
            (
                AwsJsonOperation::InvokeMcp,
                "KiroRuntimeService.InvokeMCP",
                3,
            ),
        ] {
            let request = apply_aws_json_headers(
                reqwest::Client::new().post("https://management.us-east-1.kiro.dev/"),
                "https://management.us-east-1.kiro.dev",
                "key-placeholder",
                2,
                operation,
                "id-fixed",
            )
            .body("{}")
            .build()
            .unwrap();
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
            assert_eq!(request.headers()["x-amz-target"], target);
            assert_eq!(
                request.headers()["amz-sdk-request"],
                format!("attempt=1; max={max}")
            );
        }
    }

    #[test]
    fn 原生usage头表与45字节正文golden() {
        let raw = r#"{"origin":"KIRO_CLI","isEmailRequired":false}"#;
        assert_eq!(raw.len(), 45);
        let request = apply_native_usage_headers(
            reqwest::Client::new().post(
                "https://management.us-east-1.kiro.dev/?origin=KIRO_CLI&isEmailRequired=false",
            ),
            "management.us-east-1.kiro.dev",
            "key-placeholder",
            raw.len(),
            "id-fixed",
        )
        .body(raw)
        .build()
        .unwrap();
        assert_eq!(
            names(&request),
            [
                "content-type",
                "x-amz-target",
                "content-length",
                "user-agent",
                "x-amz-user-agent",
                "x-amzn-codewhisperer-optout",
                "tokentype",
                "authorization",
                "amz-sdk-request",
                "amz-sdk-invocation-id",
                "accept",
                "accept-encoding",
                "host",
            ]
        );
        assert_eq!(
            request.headers()["x-amz-target"],
            "AmazonCodeWhispererService.GetUsageLimits"
        );
        assert_eq!(request.headers()["amz-sdk-request"], "attempt=1; max=3");
        assert_eq!(
            request.url().query(),
            Some("origin=KIRO_CLI&isEmailRequired=false")
        );
        assert_eq!(request.body().unwrap().as_bytes().unwrap(), raw.as_bytes());
    }
}
