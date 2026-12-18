//! Kiro IDE 请求头链。所有函数消费并返回新的 `RequestBuilder`，不原地改请求。
//!
//! legacy 沿用早期 1.6.42 画像；R23 分支使用 1.6.42 Generate / 1.7.43 Responses 实抓头序。

use gw_core::account::Account;

use crate::client_profile::{self, SdkService, UaGroup};
use crate::endpoint::Endpoint;

#[derive(Debug, Clone, Copy)]
pub(crate) enum AwsJsonOperation {
    FeatureConfiguration,
    ListAvailableModels,
    /// 可选额度线，当前无调用方，见 report14 §6。
    #[allow(dead_code)]
    KasUsageLimits,
}

impl AwsJsonOperation {
    fn target(self) -> &'static str {
        match self {
            Self::FeatureConfiguration => "KiroRuntimeService.GetFeatureConfiguration",
            Self::ListAvailableModels => "KiroControlPlaneBearerService.ListAvailableModels",
            Self::KasUsageLimits => "KiroControlPlaneBearerService.GetUsageLimits",
        }
    }

    fn service(self) -> SdkService {
        match self {
            Self::FeatureConfiguration => SdkService::KiroRuntime,
            Self::ListAvailableModels | Self::KasUsageLimits => SdkService::KiroControlPlaneBearer,
        }
    }

    fn max_attempts(self) -> u8 {
        match self {
            Self::FeatureConfiguration | Self::KasUsageLimits => 1,
            Self::ListAvailableModels => 3,
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_responses_headers(
    rb: reqwest::RequestBuilder,
    account: &Account,
    endpoint: &Endpoint,
    access_token: &str,
    machine_id: &str,
    profile_arn: Option<&str>,
    body_len: usize,
    session_title: bool,
    ua_group: UaGroup,
) -> reqwest::RequestBuilder {
    apply_responses_headers_with_ide(
        rb,
        account,
        endpoint,
        access_token,
        machine_id,
        profile_arn,
        body_len,
        session_title,
        ua_group,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_responses_headers_with_ide(
    rb: reqwest::RequestBuilder,
    account: &Account,
    endpoint: &Endpoint,
    access_token: &str,
    machine_id: &str,
    profile_arn: Option<&str>,
    body_len: usize,
    session_title: bool,
    ua_group: UaGroup,
    ide_version: Option<crate::client_adapter::IdeVersion>,
) -> reqwest::RequestBuilder {
    let mut rb = rb
        .header("content-type", "application/json")
        .header("x-amzn-kiro-origin", "AI_EDITOR")
        .header(
            "x-amzn-codewhisperer-optout",
            if client_profile::optout(account) {
                "true"
            } else {
                "false"
            },
        );
    if let Some(arn) = profile_arn.filter(|v| !v.is_empty()) {
        rb = rb.header("x-amzn-kiro-profile", arn);
    }
    rb = rb.header("authorization", format!("Bearer {access_token}"));
    if let Some(token_type) = client_profile::business_token_type(account) {
        rb = rb.header("TokenType", token_type);
    }
    let user_agent = ide_version.map_or_else(
        || client_profile::responses_user_agent(machine_id, ua_group),
        |version| client_profile::responses_user_agent_r23(version, machine_id),
    );
    rb = rb.header("user-agent", user_agent);
    if !session_title {
        rb = rb.header("x-amzn-kiro-attempt", "1;max=3");
    }
    rb.header("x-amzn-kiro-fallback", "0;max=0")
        .header("content-length", body_len.to_string())
        .header("host", crate::headers::host_header(&endpoint.base_url))
        .header("connection", "close")
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_generate_headers(
    rb: reqwest::RequestBuilder,
    account: &Account,
    endpoint: &Endpoint,
    access_token: &str,
    machine_id: &str,
    body_len: usize,
    session_title: bool,
    mode_identifier: &str,
    ua_group: UaGroup,
) -> reqwest::RequestBuilder {
    apply_generate_headers_with_ide(
        rb,
        account,
        endpoint,
        access_token,
        machine_id,
        body_len,
        session_title,
        mode_identifier,
        ua_group,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_generate_headers_with_ide(
    rb: reqwest::RequestBuilder,
    account: &Account,
    endpoint: &Endpoint,
    access_token: &str,
    machine_id: &str,
    body_len: usize,
    session_title: bool,
    mode_identifier: &str,
    ua_group: UaGroup,
    ide_version: Option<crate::client_adapter::IdeVersion>,
) -> reqwest::RequestBuilder {
    let mut rb = rb
        .header("content-type", "application/x-amz-json-1.0")
        .header(
            "x-amz-target",
            "KiroRuntimeService.GenerateAssistantResponse",
        )
        .header("content-length", body_len.to_string());
    if client_profile::optout(account) {
        rb = rb.header("x-amzn-codewhisperer-optout", "true");
    }
    if let Some(token_type) = client_profile::business_token_type(account) {
        rb = rb.header("TokenType", token_type);
    }
    let (x_amz, user_agent) = ide_version.map_or_else(
        || client_profile::sdk_user_agents(SdkService::KiroRuntime, machine_id, ua_group),
        |version| client_profile::sdk_user_agents_r23(version, SdkService::KiroRuntime, machine_id),
    );
    let max_attempts = if session_title { 1 } else { 3 };
    let rb = rb
        .header("x-amzn-kiro-client-attribution", "kiro-ide")
        .header("x-amzn-kiro-mode-identifier", mode_identifier)
        .header("x-amzn-kiro-fallback", "0;max=0");
    let rb = if ide_version.is_some() {
        rb.header("x-amz-user-agent", x_amz)
            .header("user-agent", user_agent)
    } else {
        rb.header("user-agent", user_agent)
            .header("x-amz-user-agent", x_amz)
    };
    rb.header("host", crate::headers::host_header(&endpoint.base_url))
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", format!("attempt=1; max={max_attempts}"))
        .header("x-amzn-kiro-attempt", format!("1;max={max_attempts}"))
        .header("authorization", format!("Bearer {access_token}"))
        .header("connection", "close")
}

pub(crate) fn apply_aws_json_headers(
    rb: reqwest::RequestBuilder,
    account: &Account,
    base_url: &str,
    access_token: &str,
    machine_id: &str,
    body_len: usize,
    operation: AwsJsonOperation,
    ua_group: UaGroup,
) -> reqwest::RequestBuilder {
    let ua_group = if matches!(operation, AwsJsonOperation::FeatureConfiguration) {
        UaGroup::Control
    } else {
        ua_group
    };
    let (x_amz, user_agent) =
        client_profile::sdk_user_agents(operation.service(), machine_id, ua_group);
    let mut rb = rb
        .header("content-type", "application/x-amz-json-1.0")
        .header("x-amz-target", operation.target())
        .header("content-length", body_len.to_string());
    if let Some(token_type) = client_profile::business_token_type(account) {
        rb = rb.header("TokenType", token_type);
    }
    // report12b 真机修正了 report13 静态推导：这两条头在 feature/KAS 上是 x-amz 在前。
    rb.header("x-amz-user-agent", x_amz)
        .header("user-agent", user_agent)
        .header("host", crate::headers::host_header(base_url))
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header(
            "amz-sdk-request",
            format!("attempt=1; max={}", operation.max_attempts()),
        )
        .header("authorization", format!("Bearer {access_token}"))
        .header("connection", "close")
}

pub(crate) fn apply_desktop_usage_headers(
    rb: reqwest::RequestBuilder,
    account: &Account,
    host: &str,
    access_token: &str,
    machine_id: &str,
) -> reqwest::RequestBuilder {
    let (x_amz, user_agent) = client_profile::desktop_user_agents(machine_id);
    let rb = rb
        .header("x-amz-user-agent", x_amz)
        .header("user-agent", user_agent)
        .header("host", host)
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=3")
        .header("authorization", format!("Bearer {access_token}"))
        .header("connection", "close");
    // IdC 真机在此线不带 TokenType；只保留原有 API_KEY / EXTERNAL_IDP 账号映射。
    if crate::machine_id::is_api_key_credential(account) {
        rb.header("TokenType", "API_KEY")
    } else if crate::headers::is_external_idp(account) {
        rb.header("TokenType", "EXTERNAL_IDP")
    } else {
        rb
    }
}

pub(crate) fn apply_idc_refresh_headers(
    rb: reqwest::RequestBuilder,
    region: &str,
    body_len: usize,
) -> reqwest::RequestBuilder {
    let (x_amz, user_agent) = client_profile::idc_refresh_user_agents();
    rb.header("content-type", "application/json")
        .header("content-length", body_len.to_string())
        .header("x-amz-user-agent", x_amz)
        .header("user-agent", user_agent)
        .header("host", format!("oidc.{region}.amazonaws.com"))
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=4")
        .header("connection", "close")
}

pub(crate) fn apply_social_refresh_headers(
    rb: reqwest::RequestBuilder,
    host: &str,
    machine_id: &str,
    body_len: usize,
) -> reqwest::RequestBuilder {
    rb.header("accept", "application/json, text/plain, */*")
        .header("content-type", "application/json")
        .header("content-length", body_len.to_string())
        .header(
            "user-agent",
            client_profile::social_refresh_user_agent(machine_id),
        )
        .header("accept-encoding", "gzip, compress, deflate, br")
        .header("host", host)
        .header("connection", "close")
}

#[cfg(test)]
mod tests;
