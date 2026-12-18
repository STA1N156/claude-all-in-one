//! Kiro 配额查询(`getUsageLimits`)—— 🔵 移植 kiro.rs，**只读**。
//!
//! 用于 admin 账号页展示"已用 / 上限 / 剩余积分"。这是只读 GET,不发推理包、
//! 不触发计费 —— 用户已确认这类查询不会招封号(见 memory:no-chat-test-on-real-accounts)。
//!
//! 金标准 = **拆包 Kiro 1.0.212 真实客户端**(2026-07-28 重新对齐,详见 [`quota_endpoint`]):
//! - `GET https://management.{region}.kiro.dev/Get-Usage-Limits?origin=AI_EDITOR[&profileArn=...]`
//! - control-plane UA(`api/kirocontrolplanebearer#1.0.0`)。
//! - 累加 base + 激活的 freeTrial/bonus 得总 used / limit(对齐 kiro.rs 便捷方法)。
//!
//! 旧形态(`q.{region}.amazonaws.com/getUsageLimits`,带 `resourceType`)保留在
//! `KIRO_LEGACY_QUOTA_ENDPOINT=1` 或 `KIRO_LEGACY_WIRE=1`(总开关,见 wire_profile)
//! 后面 —— 它在 1.0.212 的 bundle 里虽然仍有 SDK 代码,
//! 但**没有任何调用点**(全树只有一处 `new yh(`,走的是 control-plane)。

use gw_core::account::Account;
use gw_core::error::{UpstreamError, UpstreamErrorKind};
use gw_core::provider::AccountQuota;
use serde::Deserialize;

use crate::headers;
use crate::machine_id;

const DEFAULT_REGION: &str = "us-east-1";

/// 查询账号配额。account 须已带有效 access_token(调用方先 ensure_credentialed)。
pub async fn get_account_quota(
    client: &reqwest::Client,
    account: &Account,
) -> Result<AccountQuota, UpstreamError> {
    if machine_id::is_api_key_credential(account) {
        return get_account_quota_cli39(client, account).await;
    }
    if crate::endpoint::account_uses_1_6_42(account) {
        return get_account_quota_desktop_1642(client, account).await;
    }
    let access_token = headers::bearer_token(account).ok_or_else(|| {
        UpstreamError::new(
            UpstreamErrorKind::TokenInvalid,
            "配额查询缺少凭据(access_token / kiro_api_key)",
        )
    })?;

    let region = account
        .extra_str("region")
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_REGION);
    let ep = quota_endpoint(region);
    let host = ep.host.clone();
    let machine = machine_id::generate_from_account(account);
    let version = headers::kiro_version(account);
    let (x_amz_ua, ua) = if ep.legacy {
        runtime_user_agents(&version, &machine)
    } else {
        control_plane_user_agents(&version, &machine)
    };

    let url = quota_url(&ep, false, headers::resolve_profile_arn(account).as_deref())?;

    let rb = client
        .get(url)
        .header("x-amz-user-agent", x_amz_ua)
        .header("user-agent", ua)
        .header("host", &host)
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=1")
        .header("authorization", format!("Bearer {access_token}"))
        .header("connection", "close");
    // external_idp(Azure AD)号必须带 TokenType 头,否则 getUsageLimits 吃 403。
    let rb = headers::apply_external_idp_token_type(rb, account);
    // API Key 凭据同理:带 `TokenType: API_KEY`,否则上游按 OAuth 处理、报 400「Invalid
    // profileArn」(实测)。与 external_idp 互斥,bearer 已由 bearer_token 取自 kiro_api_key。
    let rb = if crate::machine_id::is_api_key_credential(account) {
        rb.header("TokenType", "API_KEY")
    } else {
        rb
    };
    let resp = rb
        .send()
        .await
        .map_err(|e| UpstreamError::network(format!("配额查询请求失败: {e}")))?;

    parse_quota_response(resp).await
}

async fn get_account_quota_cli39(
    client: &reqwest::Client,
    account: &Account,
) -> Result<AccountQuota, UpstreamError> {
    let api_key = account.extra_str("kiro_api_key").ok_or_else(|| {
        UpstreamError::new(UpstreamErrorKind::TokenInvalid, "CLI39 配额查询缺少 API Key")
    })?;
    let region = crate::cli_api_key::region::runtime_region(account);
    crate::cli_api_key::region::spawn_discovery(client, account);
    let base_url = crate::headers::env_base_override()
        .unwrap_or_else(|| format!("https://management.{region}.kiro.dev"));
    let body = serde_json::to_string(&serde_json::json!({"origin": crate::cli_api_key::ORIGIN}))
        .map_err(|error| UpstreamError::network(format!("CLI39 配额请求体序列化失败: {error}")))?;
    let response = crate::cli_api_key::wire::apply_aws_json_headers(
        client.post(format!("{base_url}/")),
        &base_url,
        api_key,
        body.len(),
        crate::cli_api_key::wire::AwsJsonOperation::UsageLimits,
        &uuid::Uuid::new_v4().to_string(),
    )
    .body(body)
    .send()
    .await
    .map_err(|error| UpstreamError::network(format!("CLI39 配额查询请求失败: {error}")))?;
    parse_quota_response_cli39(response).await
}

async fn parse_quota_response_cli39(
    resp: reqwest::Response,
) -> Result<AccountQuota, UpstreamError> {
    let status = resp.status();
    if !status.is_success() {
        // 只读控制面:401/403 不判 TokenInvalid(ksk_ 无 refresh_token,永久禁用理由不成立)。
        let _ = resp.text().await.unwrap_or_default();
        let kind = crate::cli_api_key::control_plane_error_kind(status.as_u16());
        return Err(UpstreamError::new(
            kind,
            format!("CLI39 配额查询失败: HTTP {}", status.as_u16()),
        )
        .with_status(status.as_u16()));
    }
    let data: UsageLimitsResponse = resp
        .json()
        .await
        .map_err(|error| UpstreamError::network(format!("CLI39 配额响应解析失败: {error}")))?;
    Ok(data.into_account_quota_cli39())
}

async fn get_account_quota_desktop_1642(
    client: &reqwest::Client,
    account: &Account,
) -> Result<AccountQuota, UpstreamError> {
    let access_token = headers::bearer_token(account).ok_or_else(|| {
        UpstreamError::new(UpstreamErrorKind::TokenInvalid, "桌面额度查询缺少凭据")
    })?;
    let region = account
        .extra_str("region")
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_REGION);
    let ep = ide_1_6_42_quota_endpoint(region);
    let url = quota_url(&ep, true, headers::resolve_profile_arn(account).as_deref())?;
    let machine = machine_id::generate_from_account(account);
    let response = crate::wire_1642::apply_desktop_usage_headers(
        client.get(url),
        account,
        &ep.host,
        access_token,
        &machine,
    )
    .send()
    .await
    .map_err(|e| UpstreamError::network(format!("桌面额度查询请求失败: {e}")))?;
    parse_quota_response(response).await
}

/// 可选额度线，当前无调用方，见 report14 §6。
#[allow(dead_code)]
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct KasUsageRequestBody<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    profile_arn: Option<&'a str>,
    origin: &'static str,
}

/// 可选额度线，当前无调用方，见 report14 §6。
#[allow(dead_code)]
fn kas_usage_request_body(profile_arn: Option<&str>) -> Result<String, serde_json::Error> {
    serde_json::to_string(&KasUsageRequestBody {
        profile_arn,
        origin: "AI_EDITOR",
    })
}

/// 可选额度线，当前无调用方，见 report14 §6；现有轮询仍调用桌面 REST。
#[allow(dead_code)]
pub(crate) async fn get_account_quota_kas(
    client: &reqwest::Client,
    account: &Account,
    feature: &crate::feature_config::FeatureConfig,
) -> Result<AccountQuota, UpstreamError> {
    let access_token = headers::bearer_token(account).ok_or_else(|| {
        UpstreamError::new(UpstreamErrorKind::TokenInvalid, "KAS 额度查询缺少凭据")
    })?;
    let region = account
        .extra_str("region")
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_REGION);
    let base_url = format!("https://management.{region}.kiro.dev");
    let body = kas_usage_request_body(headers::resolve_profile_arn(account).as_deref())
        .map_err(|e| UpstreamError::network(format!("KAS 额度请求体序列化失败: {e}")))?;
    let machine = machine_id::generate_from_account(account);
    let response = crate::wire_1642::apply_aws_json_headers(
        client.post(format!("{base_url}/")),
        account,
        &base_url,
        access_token,
        &machine,
        body.len(),
        crate::wire_1642::AwsJsonOperation::KasUsageLimits,
        feature.ua_group(),
    )
    .body(body)
    .send()
    .await
    .map_err(|e| UpstreamError::network(format!("KAS 额度查询请求失败: {e}")))?;
    parse_quota_response(response).await
}

async fn parse_quota_response(resp: reqwest::Response) -> Result<AccountQuota, UpstreamError> {
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let kind = match status.as_u16() {
            403 if crate::error_map::is_account_suspended(&body) => {
                UpstreamErrorKind::TemporarilyBlocked
            }
            401 | 403 => UpstreamErrorKind::TokenInvalid,
            429 => UpstreamErrorKind::RateLimited,
            500..=599 => UpstreamErrorKind::ServerError,
            _ => UpstreamErrorKind::Other,
        };
        return Err(UpstreamError::new(
            kind,
            format!("配额查询失败: {} {}", status.as_u16(), body),
        )
        .with_status(status.as_u16()));
    }
    let data: UsageLimitsResponse = resp
        .json()
        .await
        .map_err(|e| UpstreamError::network(format!("配额响应解析失败: {e}")))?;
    Ok(data.into_account_quota())
}

/// 配额查询的目标端点。
pub(crate) struct QuotaEndpoint {
    pub host: String,
    /// 含前导斜杠的路径。**大小写与连字符都是有意义的**(Smithy `@http` trait 逐字)。
    pub path: &'static str,
    /// 是否为旧 CodeWhisperer 形态(决定 UA 与是否发 `resourceType`)。
    pub legacy: bool,
}

/// 控制面主机名。`ListAvailableProfiles`(profiles 模块)与配额查询共用,
/// 保证两条控制面调用的域名**永远一致**——回退时一起回退,不会一半新一半旧。
pub(crate) fn control_plane_host(region: &str) -> String {
    quota_endpoint(region).host
}

/// 解析配额端点。默认走 1.0.212 真实客户端的 control-plane 形态;
/// `KIRO_LEGACY_QUOTA_ENDPOINT=1` 或 `KIRO_LEGACY_WIRE=1`(总开关,见 wire_profile)
/// 切回旧的 `q.*.amazonaws.com`(应急回退,不改镜像)。
///
/// 证据(`extensions/kiro.kiro-agent/dist/extension.js`,1.0.212):
/// - 域名解析器 `bi2` `:217247` → `https://management.${region}.kiro.dev`;
/// - 操作 schema `:218514` → `{ http: ["GET", "/Get-Usage-Limits", 200] }`
///   (注意是**连字符大驼峰**路径,不是 `/getUsageLimits`);
/// - 调用点 `:337368` `new yh({origin, profileArn})`,走 `KiroControlPlaneBearerService`。
///
/// ⚠️ **更正一个先前的错误结论。** 我一度断言 bundle 里那份
/// `AmazonCodeWhispererService.GetUsageLimits`(`:420314`)"全树零调用点" —— **不对**,
/// `:493283` 的 `fetchUsageLimitsData` 就在调它,而且**带 `resourceType: "AGENTIC_REQUEST"`**
/// (只在"列 profile 顺带查用量"时走,caio 没有这条路径)。当初漏判是因为只搜了控制面的
/// `new yh(`,没搜 import 进来的 `GetUsageLimitsCommand`。
///
/// 真正为零的是**域名**:`q.{region}.amazonaws.com` 全树一次都没出现 ——
/// 连那个"runtime client"也被 `cpsConfigs`(`:389260`)指到了 `management.*.kiro.dev`。
/// 所以本次迁移的结论不变,只是理由要说准:换的是**域名**,不是"操作没人用了"。
pub(crate) fn quota_endpoint(region: &str) -> QuotaEndpoint {
    quota_endpoint_from(
        region,
        gw_core::env_flag("KIRO_LEGACY_QUOTA_ENDPOINT") || crate::wire_profile::legacy_wire(),
    )
}

/// 查额度 URL(用 reqwest::Url 拼 query,自动 percent-encode profileArn 里的 `:` `/`)。
///
/// 参数顺序是每次轮询都出现的稳定特征,三种形态各按各的真客户端:
/// - 1.0.212(默认):`origin, profileArn` —— `resourceType` 只在旧端点发,1.0.212 的
///   control-plane 调用只传 `{origin, profileArn}`(`extension.js:337368-337371`);
/// - 0.12.155(legacy):`origin, resourceType, profileArn`(沿用改动前);
/// - 1.6.42(`auto/generate/responses` 号):`origin, profileArn, resourceType`(真机原样)。
fn quota_url(
    ep: &QuotaEndpoint,
    responses: bool,
    profile_arn: Option<&str>,
) -> Result<reqwest::Url, UpstreamError> {
    let mut url = reqwest::Url::parse(&format!("https://{}{}", ep.host, ep.path))
        .map_err(|e| UpstreamError::network(format!("配额 URL 构造失败: {e}")))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("origin", "AI_EDITOR");
        if responses {
            if let Some(arn) = profile_arn {
                q.append_pair("profileArn", arn);
            }
            q.append_pair("resourceType", "AGENTIC_REQUEST");
        } else {
            if ep.legacy {
                q.append_pair("resourceType", "AGENTIC_REQUEST");
            }
            if let Some(arn) = profile_arn {
                q.append_pair("profileArn", arn);
            }
        }
    }
    Ok(url)
}

/// Kiro IDE 1.6.42 的桌面查额度形态（report12b §8.7 真机）：
/// `GET https://management.{region}.kiro.dev/getUsageLimits?origin=AI_EDITOR&profileArn=…&resourceType=AGENTIC_REQUEST`，
/// UA 使用 `codewhispererruntime#1.0.0` 且无 KAS 段，`amz-sdk-request: attempt=1; max=3`。
/// 即「新域名 + 老路径/老 UA/带 resourceType」—— 与 1.0.212 的 `/Get-Usage-Limits` 和 0.12.155 的
/// q 域名都不同,所以单独列出;`legacy: true` 复用老路径的 UA 与 resourceType 分支。
fn ide_1_6_42_quota_endpoint(region: &str) -> QuotaEndpoint {
    QuotaEndpoint {
        host: format!("management.{region}.kiro.dev"),
        path: "/getUsageLimits",
        legacy: true,
    }
}

/// 纯逻辑(开关注入便于测试;读 env 的测试会与并行用例互相污染)。
fn quota_endpoint_from(region: &str, legacy: bool) -> QuotaEndpoint {
    if legacy {
        QuotaEndpoint {
            host: format!("q.{region}.amazonaws.com"),
            path: "/getUsageLimits",
            legacy: true,
        }
    } else {
        QuotaEndpoint {
            host: format!("management.{region}.kiro.dev"),
            path: "/Get-Usage-Limits",
            legacy: false,
        }
    }
}

/// control-plane UA 对(x-amz-user-agent, user-agent)。
///
/// AWS SDK JS 的 UA 中间件(`extension.js:356884-356910`)按固定顺序拼:
/// `aws-sdk-js/{clientVersion} ua/2.1 os/… lang/js md/nodejs#… api/{serviceId}#{clientVersion}
///  m/{features} {customUserAgent}`,其中 `api/` 段会被**强制小写**(`:356925`),
/// `customUserAgent` 里的空格会被转成 `-`(`:356844-356846`)——所以尾巴仍是
/// `KiroIDE-{ver}-{machineId}` 而不是空格分隔。
///
/// 本 client 的 `serviceId = "KiroControlPlaneBearer"`(`:218559`)、
/// 包版本 `1.0.0`(`@amzn/kiro-control-plane-bearer-client`,`:217301-217303`)。
pub(crate) fn control_plane_user_agents(version: &str, machine_id: &str) -> (String, String) {
    let x_amz = format!("aws-sdk-js/1.0.0 KiroIDE-{version}-{machine_id}");
    let ua = format!(
        "aws-sdk-js/1.0.0 ua/2.1 os/{} lang/js md/nodejs#{} api/kirocontrolplanebearer#1.0.0 \
         m/N,E KiroIDE-{version}-{machine_id}",
        headers::DEFAULT_SYSTEM_VERSION,
        headers::node_version_for(version),
    );
    (x_amz, ua)
}

/// 配额查询用的 runtime UA 对(x-amz-user-agent, user-agent)。对齐 kiro.rs:
/// 用 `api/codewhispererruntime#1.0.0 m/N,E`(非 streaming 的 codewhispererstreaming)。
/// `pub(crate)`:ListAvailableProfiles(profiles 模块)同走 runtime UA,复用;
/// 配额路径只在 `KIRO_LEGACY_QUOTA_ENDPOINT=1` 回退时才用它。
pub(crate) fn runtime_user_agents(version: &str, machine_id: &str) -> (String, String) {
    let x_amz = format!("aws-sdk-js/1.0.0 KiroIDE-{version}-{machine_id}");
    let ua = format!(
        "aws-sdk-js/1.0.0 ua/2.1 os/{} lang/js md/nodejs#{} api/codewhispererruntime#1.0.0 m/N,E \
         KiroIDE-{version}-{machine_id}",
        headers::DEFAULT_SYSTEM_VERSION,
        headers::node_version_for(version),
    );
    (x_amz, ua)
}

// ===== 响应模型(🔵 移植 kiro.rs usage_limits.rs,只保留计算所需字段)=====

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageLimitsResponse {
    #[serde(default)]
    subscription_info: Option<SubscriptionInfo>,
    #[serde(default)]
    usage_breakdown_list: Vec<UsageBreakdown>,
    #[serde(default)]
    overage_configuration: Option<OverageConfiguration>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OverageConfiguration {
    #[serde(default)]
    overage_status: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubscriptionInfo {
    #[serde(default)]
    subscription_title: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageBreakdown {
    #[serde(default)]
    current_usage_with_precision: f64,
    #[serde(default)]
    bonuses: Vec<Bonus>,
    #[serde(default)]
    free_trial_info: Option<FreeTrialInfo>,
    #[serde(default)]
    usage_limit_with_precision: f64,
    #[serde(default)]
    overage_cap_with_precision: Option<f64>,
    #[serde(default)]
    current_overages_with_precision: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bonus {
    #[serde(default)]
    current_usage: f64,
    #[serde(default)]
    usage_limit: f64,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FreeTrialInfo {
    #[serde(default)]
    current_usage_with_precision: f64,
    #[serde(default)]
    free_trial_status: Option<String>,
    #[serde(default)]
    usage_limit_with_precision: f64,
}

impl UsageLimitsResponse {
    /// 总上限 = base + 激活的 freeTrial + 激活的 bonus(对齐 kiro.rs usage_limit())。
    fn total_limit(&self) -> f64 {
        let Some(b) = self.usage_breakdown_list.first() else {
            return 0.0;
        };
        let mut total = b.usage_limit_with_precision;
        if let Some(t) = &b.free_trial_info {
            if t.free_trial_status.as_deref() == Some("ACTIVE") {
                total += t.usage_limit_with_precision;
            }
        }
        for bonus in &b.bonuses {
            if bonus.status.as_deref() == Some("ACTIVE") {
                total += bonus.usage_limit;
            }
        }
        total
    }

    /// 总已用 = base + 激活的 freeTrial + 激活的 bonus(对齐 kiro.rs current_usage())。
    fn total_used(&self) -> f64 {
        let Some(b) = self.usage_breakdown_list.first() else {
            return 0.0;
        };
        let mut total = b.current_usage_with_precision;
        if let Some(t) = &b.free_trial_info {
            if t.free_trial_status.as_deref() == Some("ACTIVE") {
                total += t.current_usage_with_precision;
            }
        }
        for bonus in &b.bonuses {
            if bonus.status.as_deref() == Some("ACTIVE") {
                total += bonus.current_usage;
            }
        }
        total
    }

    fn into_account_quota(self) -> AccountQuota {
        let mut q = AccountQuota::from_used_limit(self.total_used(), self.total_limit());
        q.currency = self
            .subscription_info
            .and_then(|s| s.subscription_title);
        q
    }

    fn into_account_quota_cli39(self) -> AccountQuota {
        let enabled = self
            .overage_configuration
            .as_ref()
            .and_then(|configuration| configuration.overage_status.as_deref())
            == Some("ENABLED");
        let configured = self.overage_configuration.is_some();
        let cap = self
            .usage_breakdown_list
            .first()
            .and_then(|breakdown| breakdown.overage_cap_with_precision);
        let used = self
            .usage_breakdown_list
            .first()
            .and_then(|breakdown| breakdown.current_overages_with_precision)
            .unwrap_or(0.0);
        let mut quota = self.into_account_quota();
        if configured {
            quota.on_demand = Some(gw_core::provider::OnDemandQuota {
                enabled,
                limit: enabled.then_some(cap).flatten(),
                used,
                unlimited: false,
            });
        }
        quota
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 端点形态逐字对齐 1.0.212(`extension.js:217247` 域名 + `:218514` 的 http trait)。
    /// 路径大小写/连字符是 Smithy `@http` 里写死的,写错了不是"风格问题"而是 404。
    #[test]
    fn quota_endpoint_defaults_to_control_plane() {
        let ep = quota_endpoint_from("us-east-1", false);
        assert_eq!(ep.host, "management.us-east-1.kiro.dev");
        assert_eq!(ep.path, "/Get-Usage-Limits", "连字符大驼峰路径,不是 /getUsageLimits");
        assert!(!ep.legacy);
        // region 参与域名拼装,不能写死 us-east-1。
        assert_eq!(quota_endpoint_from("eu-west-1", false).host, "management.eu-west-1.kiro.dev");
        // 回退开关仍能拿到旧形态(应急用,不改镜像)。
        let old = quota_endpoint_from("us-east-1", true);
        assert_eq!(old.host, "q.us-east-1.amazonaws.com");
        assert_eq!(old.path, "/getUsageLimits");
        assert!(old.legacy, "legacy 标志决定是否发 resourceType 与用哪套 UA");
    }

    /// 1.6.42 真机：management 域名 + 桌面 /getUsageLimits + resourceType + runtime UA。
    #[test]
    fn ide_1_6_42_quota_endpoint_matches_capture() {
        let ep = ide_1_6_42_quota_endpoint("us-east-1");
        assert_eq!(ep.host, "management.us-east-1.kiro.dev");
        assert_eq!(ep.path, "/getUsageLimits");
        assert!(ep.legacy, "legacy 分支 = runtime UA + resourceType=AGENTIC_REQUEST");
        // 参数顺序也按抓包:origin, profileArn, resourceType。
        let url = quota_url(&ep, true, Some("arn:aws:x:1:profile/P")).unwrap();
        assert_eq!(
            url.as_str(),
            "https://management.us-east-1.kiro.dev/getUsageLimits?origin=AI_EDITOR&profileArn=arn%3Aaws%3Ax%3A1%3Aprofile%2FP&resourceType=AGENTIC_REQUEST"
        );
        // 其它形态顺序不变。
        let old = quota_url(&quota_endpoint_from("us-east-1", true), false, Some("a")).unwrap();
        assert_eq!(old.query(), Some("origin=AI_EDITOR&resourceType=AGENTIC_REQUEST&profileArn=a"));
        let cur = quota_url(&quota_endpoint_from("us-east-1", false), false, Some("a")).unwrap();
        assert_eq!(cur.query(), Some("origin=AI_EDITOR&profileArn=a"));
        let (x_amz, ua) = runtime_user_agents("1.6.42", &"b".repeat(64));
        assert_eq!(x_amz, format!("aws-sdk-js/1.0.0 KiroIDE-1.6.42-{}", "b".repeat(64)));
        assert_eq!(
            ua,
            format!(
                "aws-sdk-js/1.0.0 ua/2.1 os/darwin#24.6.0 lang/js md/nodejs#24.22.3 \
                 api/codewhispererruntime#1.0.0 m/N,E KiroIDE-1.6.42-{}",
                "b".repeat(64)
            )
        );
    }

    #[test]
    fn 真机_kas_usage_body成员序() {
        assert_eq!(
            kas_usage_request_body(Some("arn:placeholder")).unwrap(),
            r#"{"profileArn":"arn:placeholder","origin":"AI_EDITOR"}"#
        );
        assert_eq!(kas_usage_request_body(None).unwrap(), r#"{"origin":"AI_EDITOR"}"#);
    }

    #[test]
    fn control_plane_ua_matches_sdk_assembly_order() {
        let (x_amz, ua) = control_plane_user_agents("1.0.212", &"a".repeat(64));
        // x-amz-user-agent 只含 aws-sdk-* 段 + customUserAgent(:356902-356905)。
        assert_eq!(x_amz, format!("aws-sdk-js/1.0.0 KiroIDE-1.0.212-{}", "a".repeat(64)));
        // api/ 段被 SDK 强制小写(:356925),且用的是 control-plane 的 serviceId。
        assert!(ua.contains("api/kirocontrolplanebearer#1.0.0"), "实际={ua}");
        assert!(!ua.contains("codewhispererruntime"), "别把 runtime 的 serviceId 带到控制面: {ua}");
        // 顺序不变量:api/ 段在 m/ 之前,customUserAgent 恒在最末(:356894/:356901)。
        let api = ua.find("api/").expect("缺 api 段");
        let m = ua.find(" m/").expect("缺 m 段");
        let kiro = ua.find("KiroIDE-").expect("缺 KiroIDE 尾巴");
        assert!(api < m && m < kiro, "UA 段序须为 api → m → KiroIDE,实际={ua}");
    }

    #[test]
    fn runtime_ua_matches_kiro_rs_shape() {
        let (x_amz, ua) = runtime_user_agents("0.12.155", &"a".repeat(64));
        assert_eq!(x_amz, format!("aws-sdk-js/1.0.0 KiroIDE-0.12.155-{}", "a".repeat(64)));
        assert!(ua.contains("api/codewhispererruntime#1.0.0 m/N,E"), "应为 runtime UA: {ua}");
        assert!(ua.contains(&format!("KiroIDE-0.12.155-{}", "a".repeat(64))));
    }

    #[test]
    fn parses_and_sums_quota() {
        // 基础 1000 / 已用 10236.75(PRO 超额场景),无激活 bonus。
        let json = serde_json::json!({
            "usageBreakdownList": [{
                "currentUsageWithPrecision": 10236.75,
                "usageLimitWithPrecision": 1000.0,
                "bonuses": [],
                "freeTrialInfo": null
            }],
            "subscriptionInfo": {"subscriptionTitle": "KIRO PRO"}
        });
        let resp: UsageLimitsResponse = serde_json::from_value(json).unwrap();
        let q = resp.into_account_quota();
        assert_eq!(q.used, 10236.75);
        assert_eq!(q.limit, 1000.0);
        assert_eq!(q.remaining, -9236.75, "超额 remaining 为负=已超出多少(不再 clamp 到 0)");
        assert!(q.percent_used > 1000.0, "已用 1023%");
        assert_eq!(q.currency.as_deref(), Some("KIRO PRO"));
    }

    #[test]
    fn sums_active_bonus_and_skips_expired() {
        let json = serde_json::json!({
            "usageBreakdownList": [{
                "currentUsageWithPrecision": 100.0,
                "usageLimitWithPrecision": 1000.0,
                "bonuses": [
                    {"currentUsage": 50.0, "usageLimit": 500.0, "status": "ACTIVE"},
                    {"currentUsage": 9.0, "usageLimit": 999.0, "status": "EXPIRED"}
                ],
                "freeTrialInfo": null
            }]
        });
        let resp: UsageLimitsResponse = serde_json::from_value(json).unwrap();
        let q = resp.into_account_quota();
        assert_eq!(q.limit, 1500.0, "base 1000 + 激活 bonus 500");
        assert_eq!(q.used, 150.0, "base 100 + 激活 bonus 50");
        assert_eq!(q.remaining, 1350.0);
    }

    #[test]
    fn cli39保留overage状态且旧解析不收该字段() {
        let json = serde_json::json!({
            "overageConfiguration": {"overageStatus": "ENABLED"},
            "usageBreakdownList": [{
                "currentUsageWithPrecision": 100.0,
                "usageLimitWithPrecision": 1000.0,
                "currentOveragesWithPrecision": 12.5,
                "overageCapWithPrecision": 10000.0,
                "bonuses": []
            }]
        });
        let response: UsageLimitsResponse = serde_json::from_value(json).unwrap();
        assert!(response.clone().into_account_quota().on_demand.is_none());
        let quota = response.into_account_quota_cli39();
        let overage = quota.on_demand.unwrap();
        assert!(overage.enabled);
        assert_eq!(overage.limit, Some(10000.0));
        assert_eq!(overage.used, 12.5);
        assert!(!overage.unlimited);
    }

    #[test]
    fn empty_breakdown_is_zero() {
        let resp: UsageLimitsResponse = serde_json::from_value(serde_json::json!({})).unwrap();
        let q = resp.into_account_quota();
        assert_eq!(q.used, 0.0);
        assert_eq!(q.limit, 0.0);
        assert_eq!(q.remaining, 0.0);
    }
}
