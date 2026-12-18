//! Kiro IDE 的版本身份、User-Agent 与凭据类型映射。
//!
//! legacy 默认沿用 1.6.42；R23 新适配档案按协议选择 1.6.42 或 1.7.43。
//! 历史手选端点继续使用 `headers.rs` 的旧画像；只有 `auto/generate/responses` 使用本模块。

use gw_core::account::Account;

pub(crate) const IDE_VERSION: &str = "1.6.42";
pub(crate) const KAS_VERSION: &str = "0.66.153";
pub(crate) const NODE_VERSION: &str = "24.22.3";
pub(crate) const KIRO_SDK_VERSION: &str = "1.0.0";
pub(crate) const OIDC_SDK_VERSION: &str = "3.980.0";
/// 所有 1.6.42 UA 的 OS 段都从这里取；是否换 OS 由用户另行决定。
pub(crate) const KIRO_OS: &str = "darwin#24.6.0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UaGroup {
    Control,
    Experiment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SdkService {
    KiroRuntime,
    KiroControlPlaneBearer,
    CodeWhispererRuntime,
}

impl SdkService {
    fn api_name(self) -> &'static str {
        match self {
            Self::KiroRuntime => "kiroruntime",
            Self::KiroControlPlaneBearer => "kirocontrolplanebearer",
            Self::CodeWhispererRuntime => "codewhispererruntime",
        }
    }
}

/// `extra.kiro_optout` 是账号级覆盖；未设置时沿用官方默认「收集内容」，即 optout=false。
pub(crate) fn optout(account: &Account) -> bool {
    account
        .extra
        .get("kiro_optout")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

pub(crate) fn token_type(account: &Account) -> Option<&'static str> {
    if crate::machine_id::is_api_key_credential(account) {
        return Some("API_KEY");
    }
    let method = account
        .extra_str("auth_method")
        .map(str::trim)
        .unwrap_or("");
    if method.eq_ignore_ascii_case("external_idp") {
        Some("EXTERNAL_IDP")
    } else if method.eq_ignore_ascii_case("machine_token") {
        Some("KIRO_MACHINE_TOKEN")
    } else if method.eq_ignore_ascii_case("idc")
        || (!method.eq_ignore_ascii_case("social") && has_idc_material(account))
    {
        Some("SSO_OIDC")
    } else {
        None
    }
}

fn has_idc_material(account: &Account) -> bool {
    account
        .extra_str("client_id")
        .is_some_and(|v| !v.is_empty())
        && account
            .extra_str("client_secret")
            .is_some_and(|v| !v.is_empty())
}

/// 真机样本的 `auth_method` 是 `IdC`；显式 social 优先，未标方法时与刷新分流同样
/// 以 IdC 材料识别 SSO_OIDC。
pub(crate) fn business_token_type(account: &Account) -> Option<&'static str> {
    token_type(account)
}

pub(crate) fn responses_user_agent_r23(
    version: crate::client_adapter::IdeVersion,
    machine_id: &str,
) -> String {
    let (ide, kas) = version.numbers();
    format!("KiroIDE {ide} {machine_id} KAS/{kas} acp-client/kiro-ide")
}

pub(crate) fn sdk_user_agents_r23(
    version: crate::client_adapter::IdeVersion,
    service: SdkService,
    machine_id: &str,
) -> (String, String) {
    let (ide, kas) = version.numbers();
    let custom = format!("KiroIDE-{ide}-{machine_id}-KAS/{kas} acp-client/kiro-ide");
    let x_amz = format!("aws-sdk-js/{KIRO_SDK_VERSION} {custom}");
    let user_agent = format!(
        "aws-sdk-js/{KIRO_SDK_VERSION} ua/2.1 os/linux#7.0.0-43-generic lang/js md/nodejs#{NODE_VERSION} api/{}#{KIRO_SDK_VERSION} m/N {custom}",
        service.api_name()
    );
    (x_amz, user_agent)
}

pub(crate) fn responses_user_agent(machine_id: &str, group: UaGroup) -> String {
    match group {
        UaGroup::Control => format!(
            "KiroIDE {IDE_VERSION} {machine_id} KAS/{KAS_VERSION} acp-client/kiro-ide"
        ),
        UaGroup::Experiment => format!(
            "KiroIDE/{IDE_VERSION} KAS/{KAS_VERSION} os/{} md/appVersion-{IDE_VERSION} acp-client/kiro-ide",
            KIRO_OS.split('#').next().unwrap_or(KIRO_OS)
        ),
    }
}

pub(crate) fn sdk_custom_user_agent(machine_id: &str, group: UaGroup) -> String {
    match group {
        UaGroup::Control => format!(
            "KiroIDE-{IDE_VERSION}-{machine_id}-KAS/{KAS_VERSION} acp-client/kiro-ide"
        ),
        UaGroup::Experiment => format!(
            "KiroIDE/{IDE_VERSION} KAS/{KAS_VERSION} os/{} md/appVersion-{IDE_VERSION} acp-client/kiro-ide",
            KIRO_OS.split('#').next().unwrap_or(KIRO_OS)
        ),
    }
}

pub(crate) fn sdk_user_agents(
    service: SdkService,
    machine_id: &str,
    group: UaGroup,
) -> (String, String) {
    let custom = sdk_custom_user_agent(machine_id, group);
    let x_amz = format!("aws-sdk-js/{KIRO_SDK_VERSION} {custom}");
    let user_agent = format!(
        "aws-sdk-js/{KIRO_SDK_VERSION} ua/2.1 os/{KIRO_OS} lang/js md/nodejs#{NODE_VERSION} api/{}#{KIRO_SDK_VERSION} m/N,E {custom}",
        service.api_name()
    );
    (x_amz, user_agent)
}

pub(crate) fn desktop_custom_user_agent(machine_id: &str) -> String {
    format!("KiroIDE-{IDE_VERSION}-{machine_id}")
}

pub(crate) fn desktop_user_agents(machine_id: &str) -> (String, String) {
    let custom = desktop_custom_user_agent(machine_id);
    let x_amz = format!("aws-sdk-js/{KIRO_SDK_VERSION} {custom}");
    let user_agent = format!(
        "aws-sdk-js/{KIRO_SDK_VERSION} ua/2.1 os/{KIRO_OS} lang/js md/nodejs#{NODE_VERSION} api/{}#{KIRO_SDK_VERSION} m/N,E {custom}",
        SdkService::CodeWhispererRuntime.api_name()
    );
    (x_amz, user_agent)
}

pub(crate) fn idc_refresh_user_agents() -> (String, String) {
    let x_amz = format!("aws-sdk-js/{OIDC_SDK_VERSION} KiroIDE");
    let user_agent = format!(
        "aws-sdk-js/{OIDC_SDK_VERSION} ua/2.1 os/{KIRO_OS} lang/js md/nodejs#{NODE_VERSION} api/sso-oidc#{OIDC_SDK_VERSION} m/E KiroIDE"
    );
    (x_amz, user_agent)
}

pub(crate) fn social_refresh_user_agent(machine_id: &str) -> String {
    format!("KiroIDE-{IDE_VERSION}-{machine_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 真机_1_6_42_control_ua逐字一致() {
        let mid = "m".repeat(64);
        assert_eq!(
            responses_user_agent(&mid, UaGroup::Control),
            format!("KiroIDE 1.6.42 {mid} KAS/0.66.153 acp-client/kiro-ide")
        );
        let (x_amz, ua) = sdk_user_agents(SdkService::KiroRuntime, &mid, UaGroup::Control);
        assert_eq!(
            x_amz,
            format!("aws-sdk-js/1.0.0 KiroIDE-1.6.42-{mid}-KAS/0.66.153 acp-client/kiro-ide")
        );
        assert_eq!(
            ua,
            format!("aws-sdk-js/1.0.0 ua/2.1 os/darwin#24.6.0 lang/js md/nodejs#24.22.3 api/kiroruntime#1.0.0 m/N,E KiroIDE-1.6.42-{mid}-KAS/0.66.153 acp-client/kiro-ide")
        );
    }

    #[test]
    fn 静态依据_experiment_ua不含machine_id() {
        let ua = responses_user_agent("secret-machine", UaGroup::Experiment);
        assert_eq!(
            ua,
            "KiroIDE/1.6.42 KAS/0.66.153 os/darwin md/appVersion-1.6.42 acp-client/kiro-ide"
        );
        assert!(!ua.contains("secret-machine"));
        let (x_amz, sdk) = sdk_user_agents(
            SdkService::KiroControlPlaneBearer,
            "secret-machine",
            UaGroup::Experiment,
        );
        assert_eq!(x_amz, "aws-sdk-js/1.0.0 KiroIDE/1.6.42 KAS/0.66.153 os/darwin md/appVersion-1.6.42 acp-client/kiro-ide");
        assert_eq!(sdk, "aws-sdk-js/1.0.0 ua/2.1 os/darwin#24.6.0 lang/js md/nodejs#24.22.3 api/kirocontrolplanebearer#1.0.0 m/N,E KiroIDE/1.6.42 KAS/0.66.153 os/darwin md/appVersion-1.6.42 acp-client/kiro-ide");
        assert!(!sdk.contains("secret-machine"));
    }

    #[test]
    fn oidc与桌面ua使用各自service和尾段() {
        let (x_amz, ua) = idc_refresh_user_agents();
        assert_eq!(x_amz, "aws-sdk-js/3.980.0 KiroIDE");
        assert_eq!(ua, "aws-sdk-js/3.980.0 ua/2.1 os/darwin#24.6.0 lang/js md/nodejs#24.22.3 api/sso-oidc#3.980.0 m/E KiroIDE");
        let (_, desktop) = desktop_user_agents("mid");
        assert!(desktop.contains("api/codewhispererruntime#1.0.0"));
        assert!(desktop.ends_with("KiroIDE-1.6.42-mid"));
        assert!(!desktop.contains("KAS/"));
    }
}
