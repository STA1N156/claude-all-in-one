//! 第 6 轮实抓固定的 CLI 3.9.0 / KAS 0.66.153 身份串。

pub(crate) const VERSION: &str = "3.9.0";
pub(crate) const KAS_VERSION: &str = "0.66.153";
pub(crate) const NODE_VERSION: &str = "22.23.4";
pub(crate) const SDK_VERSION: &str = "1.0.0";
pub(crate) const OS: &str = "linux#7.0.0-43-generic";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Service {
    KiroRuntime,
    KiroControlPlaneBearer,
}

impl Service {
    fn api_name(self) -> &'static str {
        match self {
            Self::KiroRuntime => "kiroruntime",
            Self::KiroControlPlaneBearer => "kirocontrolplanebearer",
        }
    }
}

pub(crate) fn responses_user_agent() -> String {
    main_custom(true)
}

pub(crate) fn origin() -> &'static str {
    super::ORIGIN
}

pub(crate) fn client_attribution() -> &'static str {
    "kiro-cli"
}

fn main_custom(acp: bool) -> String {
    let mut value = format!(
        "KiroCLI/{VERSION} KAS/{KAS_VERSION} os/linux md/appVersion-{VERSION} app/AmazonQ-For-CLI"
    );
    if acp {
        value.push_str(" acp-client/kiro-cli-non-interactive");
    }
    value
}

fn control_custom(acp: bool) -> String {
    let mut value = format!(
        "KiroCLI/{VERSION}-KAS/{KAS_VERSION}-os/linux-md/appVersion-{VERSION}-app/AmazonQ-For-CLI"
    );
    if acp {
        value.push_str(" acp-client/kiro-cli-non-interactive");
    }
    value
}

pub(crate) fn sdk_user_agents(
    service: Service,
    control: bool,
    acp: bool,
    experiment_metrics: bool,
) -> (String, String) {
    let custom = if control {
        control_custom(acp)
    } else {
        main_custom(acp)
    };
    let x_amz = format!("aws-sdk-js/{SDK_VERSION} {custom}");
    let metrics = if experiment_metrics { "N,E" } else { "N" };
    let user_agent = format!(
        "aws-sdk-js/{SDK_VERSION} ua/2.1 os/{OS} lang/js md/nodejs#{NODE_VERSION} api/{}#{SDK_VERSION} m/{metrics} {custom}",
        service.api_name()
    );
    (x_amz, user_agent)
}

pub(crate) fn generate_user_agents(session_title: bool) -> (String, String) {
    sdk_user_agents(Service::KiroRuntime, false, true, session_title)
}

pub(crate) fn control_user_agents(
    service: Service,
    control: bool,
    experiment_metrics: bool,
) -> (String, String) {
    sdk_user_agents(service, control, true, experiment_metrics)
}

pub(crate) fn kas_profile_user_agents() -> (String, String) {
    sdk_user_agents(Service::KiroControlPlaneBearer, true, false, true)
}

pub(crate) fn native_profile_user_agents(attempt: u8) -> (String, String) {
    let suffix = " md/appVersion-3.9.0".repeat(attempt.max(1) as usize);
    let user_agent = format!(
        "aws-sdk-rust/1.6.0 ua/2.1 api/codewhispererruntime/0.1.19636 os/linux lang/rust/1.94.1{suffix} app/AmazonQ-For-CLI"
    );
    let x_amz = format!(
        "aws-sdk-rust/1.6.0 ua/2.1 api/codewhispererruntime/0.1.19636 os/linux lang/rust/1.94.1 m/F{} app/AmazonQ-For-CLI",
        " md/appVersion-3.9.0".repeat(attempt.saturating_sub(1) as usize)
    );
    (x_amz, user_agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 主推理与控制ua逐字符合实抓() {
        assert_eq!(responses_user_agent(), "KiroCLI/3.9.0 KAS/0.66.153 os/linux md/appVersion-3.9.0 app/AmazonQ-For-CLI acp-client/kiro-cli-non-interactive");
        let (x_amz, ua) = generate_user_agents(false);
        assert_eq!(x_amz, "aws-sdk-js/1.0.0 KiroCLI/3.9.0 KAS/0.66.153 os/linux md/appVersion-3.9.0 app/AmazonQ-For-CLI acp-client/kiro-cli-non-interactive");
        assert_eq!(ua, "aws-sdk-js/1.0.0 ua/2.1 os/linux#7.0.0-43-generic lang/js md/nodejs#22.23.4 api/kiroruntime#1.0.0 m/N KiroCLI/3.9.0 KAS/0.66.153 os/linux md/appVersion-3.9.0 app/AmazonQ-For-CLI acp-client/kiro-cli-non-interactive");
        let (_, title) = generate_user_agents(true);
        assert!(title.contains(" m/N,E "));
        let (_, feature) = control_user_agents(Service::KiroRuntime, true, true);
        assert_eq!(feature, "aws-sdk-js/1.0.0 ua/2.1 os/linux#7.0.0-43-generic lang/js md/nodejs#22.23.4 api/kiroruntime#1.0.0 m/N,E KiroCLI/3.9.0-KAS/0.66.153-os/linux-md/appVersion-3.9.0-app/AmazonQ-For-CLI acp-client/kiro-cli-non-interactive");
        let (x_list, list) = control_user_agents(Service::KiroControlPlaneBearer, false, true);
        assert_eq!(x_list, "aws-sdk-js/1.0.0 KiroCLI/3.9.0 KAS/0.66.153 os/linux md/appVersion-3.9.0 app/AmazonQ-For-CLI acp-client/kiro-cli-non-interactive");
        assert_eq!(list, "aws-sdk-js/1.0.0 ua/2.1 os/linux#7.0.0-43-generic lang/js md/nodejs#22.23.4 api/kirocontrolplanebearer#1.0.0 m/N,E KiroCLI/3.9.0 KAS/0.66.153 os/linux md/appVersion-3.9.0 app/AmazonQ-For-CLI acp-client/kiro-cli-non-interactive");
        let (x_profile, profile) = kas_profile_user_agents();
        assert!(!x_profile.contains("acp-client"));
        assert_eq!(profile, "aws-sdk-js/1.0.0 ua/2.1 os/linux#7.0.0-43-generic lang/js md/nodejs#22.23.4 api/kirocontrolplanebearer#1.0.0 m/N,E KiroCLI/3.9.0-KAS/0.66.153-os/linux-md/appVersion-3.9.0-app/AmazonQ-For-CLI");
        assert_eq!(origin(), "KIRO_CLI");
        assert_eq!(client_attribution(), "kiro-cli");
    }

    #[test]
    fn rust重试ua累加appversion且x_amz只从第二次开始带版本() {
        let (x1, u1) = native_profile_user_agents(1);
        assert_eq!(u1, "aws-sdk-rust/1.6.0 ua/2.1 api/codewhispererruntime/0.1.19636 os/linux lang/rust/1.94.1 md/appVersion-3.9.0 app/AmazonQ-For-CLI");
        assert_eq!(x1, "aws-sdk-rust/1.6.0 ua/2.1 api/codewhispererruntime/0.1.19636 os/linux lang/rust/1.94.1 m/F app/AmazonQ-For-CLI");
        let (x3, u3) = native_profile_user_agents(3);
        assert_eq!(u3.matches("md/appVersion-3.9.0").count(), 3);
        assert_eq!(x3.matches("md/appVersion-3.9.0").count(), 2);
    }
}
