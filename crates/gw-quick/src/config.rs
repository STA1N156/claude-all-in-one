use std::time::Duration;

use gw_core::account::Account;
use gw_core::error::{UpstreamError, UpstreamErrorKind};
use serde_json::Value;
use url::Url;

pub const DEFAULT_APP_VERSION: &str = "1.2.4660";
pub const DEFAULT_WS_PATH: &str = "/streaming/quickwork-chat-bidirectional-stream";
pub const MAX_CUSTOM_PROMPT_BYTES: usize = 256 * 1024;

#[derive(Clone)]
pub struct QuickConfig {
    pub http: reqwest::Client,
    pub app_version: String,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub ping_interval: Duration,
    pub tool_timeout: Duration,
    pub connection_idle_timeout: Duration,
    pub session_idle_timeout: Duration,
    /// 每号同时保持的 WSS 连接上限。上游硬限 5（`Too many active connections. Maximum
    /// allowed: 5`，11-26 实测），留 1 个余量给官方客户端/重连抖动。
    pub max_connections_per_account: usize,
}

impl QuickConfig {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            app_version: DEFAULT_APP_VERSION.to_owned(),
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(720),
            ping_interval: Duration::from_secs(25),
            tool_timeout: Duration::from_secs(270),
            connection_idle_timeout: Duration::from_secs(120),
            session_idle_timeout: Duration::from_secs(6 * 60 * 60),
            max_connections_per_account: 4,
        }
    }

    pub fn from_value(cfg: &Value, http: reqwest::Client) -> anyhow::Result<Self> {
        let mut out = Self::new(http);
        if let Some(version) = cfg.get("quick_app_version").and_then(Value::as_str) {
            let version = version.trim();
            if version.is_empty() || version.len() > 32 {
                anyhow::bail!("quick_app_version 不能为空且最长 32 字符");
            }
            out.app_version = version.to_owned();
        }
        for (key, target) in [
            (
                "quick_connection_idle_secs",
                &mut out.connection_idle_timeout,
            ),
            ("quick_session_idle_secs", &mut out.session_idle_timeout),
        ] {
            if let Some(seconds) = cfg.get(key).and_then(Value::as_u64) {
                anyhow::ensure!(seconds > 0, "{key} 必须大于 0");
                *target = Duration::from_secs(seconds);
            }
        }
        if let Some(max) = cfg.get("quick_max_connections_per_account").and_then(Value::as_u64) {
            anyhow::ensure!((1..=5).contains(&max), "quick_max_connections_per_account 必须在 1..=5");
            out.max_connections_per_account = max as usize;
        }
        anyhow::ensure!(
            out.session_idle_timeout >= out.connection_idle_timeout,
            "quick_session_idle_secs 不能小于 quick_connection_idle_secs"
        );
        Ok(out)
    }

    pub fn http_for_account(&self, account: &Account) -> Result<reqwest::Client, UpstreamError> {
        let Some(proxy) = nonempty(account, "proxy") else {
            return Ok(self.http.clone());
        };
        let proxy = reqwest::Proxy::all(proxy).map_err(|error| {
            UpstreamError::bad_request(format!("quick 账号代理配置无效：{error}"))
        })?;
        reqwest::Client::builder()
            .proxy(proxy)
            .connect_timeout(self.connect_timeout)
            .build()
            .map_err(|error| UpstreamError::network(format!("构造 quick 账号出口失败：{error}")))
    }

    pub fn validate_account<'a>(
        &self,
        account: &'a Account,
    ) -> Result<QuickAccount<'a>, UpstreamError> {
        QuickAccount::parse(account)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct QuickAccount<'a> {
    pub access_token: &'a str,
    pub refresh_token: &'a str,
    pub client_id: &'a str,
    pub client_secret: &'a str,
    pub region: &'a str,
    pub tenant_url: &'a str,
    pub ws_host: &'a str,
    pub ws_path: &'a str,
    pub surface: &'a str,
    pub actor_arn: &'a str,
    /// None = 不声明 outpost（文本工具模式缺省），上游没有可派发设备工具的终端。
    pub outpost_id: Option<&'a str>,
}

impl<'a> QuickAccount<'a> {
    pub fn parse(account: &'a Account) -> Result<Self, UpstreamError> {
        for key in [
            "access_token",
            "refresh_token",
            "client_id",
            "client_secret",
            "actor_arn",
            "surface",
        ] {
            if nonempty(account, key).is_none() {
                return Err(UpstreamError::new(
                    UpstreamErrorKind::BadRequest,
                    format!("quick 账号缺少 {key}"),
                ));
            }
        }
        let region = account.extra_str("region").unwrap_or("us-east-1");
        validate_region(region)?;
        let tenant_url = nonempty(account, "tenant_url")
            .ok_or_else(|| UpstreamError::bad_request("quick 账号缺少 tenant_url"))?;
        validate_tenant_url(tenant_url)?;
        let ws_host = nonempty(account, "ws_host")
            .ok_or_else(|| UpstreamError::bad_request("quick 账号缺少 ws_host"))?;
        validate_ws_host(ws_host)?;
        let ws_path = account
            .extra_str("ws_path")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_WS_PATH);
        if !ws_path.starts_with('/') || ws_path.contains(['?', '#', '\r', '\n']) {
            return Err(UpstreamError::bad_request("quick ws_path 非法"));
        }
        Ok(Self {
            access_token: nonempty(account, "access_token").expect("已校验"),
            refresh_token: nonempty(account, "refresh_token").expect("已校验"),
            client_id: nonempty(account, "client_id").expect("已校验"),
            client_secret: nonempty(account, "client_secret").expect("已校验"),
            region,
            tenant_url: tenant_url.trim_end_matches('/'),
            ws_host,
            ws_path,
            surface: nonempty(account, "surface").expect("已校验"),
            actor_arn: nonempty(account, "actor_arn").expect("已校验"),
            outpost_id: outpost_for(account)?,
        })
    }
}

/// MCP 模式必须带 outpost；文本模式缺省不带，`quick_text_outpost=true` 时才带
/// （万一上游要求必须有 outpost，可按号热开）。
fn outpost_for(account: &Account) -> Result<Option<&str>, UpstreamError> {
    let mcp = account.extra_str("quick_tool_mode") == Some("mcp");
    let send = mcp
        || account
            .extra
            .get("quick_text_outpost")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
    if !send {
        return Ok(None);
    }
    nonempty(account, "outpost_id").map(Some).ok_or_else(|| {
        UpstreamError::new(UpstreamErrorKind::BadRequest, "quick 账号缺少 outpost_id")
    })
}

pub fn nonempty<'a>(account: &'a Account, key: &str) -> Option<&'a str> {
    account
        .extra_str(key)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub fn validate_region(region: &str) -> Result<(), UpstreamError> {
    let valid = !region.is_empty()
        && region.len() <= 32
        && region
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(UpstreamError::bad_request("quick region 非法"))
    }
}

fn validate_tenant_url(raw: &str) -> Result<(), UpstreamError> {
    let url = Url::parse(raw).map_err(|error| {
        UpstreamError::bad_request(format!("quick tenant_url 不是合法 URL：{error}"))
    })?;
    let host = url.host_str().unwrap_or_default();
    let quick_host =
        host.ends_with(".quick.aws.com") || host.ends_with(".quicksight.aws.amazon.com");
    let aidp_host = host.contains(".dp.appintegrations.") && host.ends_with(".plato.ai.aws.dev");
    let allowed = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && (quick_host || aidp_host);
    if allowed {
        Ok(())
    } else {
        Err(UpstreamError::bad_request(
            "quick tenant_url 必须是官方 Quick HTTPS 域名，且不能携带用户信息",
        ))
    }
}

fn validate_ws_host(host: &str) -> Result<(), UpstreamError> {
    let valid = !host.is_empty()
        && host.len() <= 253
        && !host.contains(['/', ':', '@', '\r', '\n'])
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        && host.contains(".dp.appintegrations.")
        && (host.ends_with(".plato.ai.aws.dev") || host.ends_with(".amazonaws.com"));
    if valid {
        Ok(())
    } else {
        Err(UpstreamError::bad_request(
            "quick ws_host 不在已验证的官方数据面域名范围内",
        ))
    }
}

#[cfg(test)]
pub(crate) fn test_account() -> Account {
    Account {
        account_id: "quick-test".to_owned(),
        provider: "quick".to_owned(),
        max_concurrency: 1,
        disabled: false,
        created_at: 0,
        extra: [
            ("access_token", "test-access"),
            ("refresh_token", "test-refresh"),
            ("client_id", "test-client"),
            ("client_secret", "test-secret"),
            ("actor_arn", "test-actor"),
            ("outpost_id", "test-outpost"),
            ("surface", "QUICK_WORK_DESKTOP_WINDOWS"),
            (
                "tenant_url",
                "https://tenant.us-east-1.enterprise.quick.aws.com",
            ),
            (
                "ws_host",
                "cell.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev",
            ),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), Value::String(value.to_owned())))
        .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 空闲回收期限有默认值且可配置() {
        let config = QuickConfig::from_value(
            &serde_json::json!({
                "quick_connection_idle_secs": 5,
                "quick_session_idle_secs": 60
            }),
            reqwest::Client::new(),
        )
        .unwrap();
        assert_eq!(config.connection_idle_timeout, Duration::from_secs(5));
        assert_eq!(config.session_idle_timeout, Duration::from_secs(60));
        let defaults = QuickConfig::new(reqwest::Client::new());
        assert_eq!(defaults.connection_idle_timeout, Duration::from_secs(120));
        assert_eq!(defaults.session_idle_timeout, Duration::from_secs(21_600));
    }

    #[test]
    fn 账号与官方域名校验() {
        let config = QuickConfig::new(reqwest::Client::new());
        let account = test_account();
        assert!(config.validate_account(&account).is_ok());
        let mut aidp = account.clone();
        aidp.extra.insert(
            "tenant_url".to_owned(),
            Value::String(
                "https://cell.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev".to_owned(),
            ),
        );
        assert!(config.validate_account(&aidp).is_ok());
        let mut bad = account.clone();
        bad.extra.insert(
            "tenant_url".to_owned(),
            Value::String("https://example.com".to_owned()),
        );
        assert!(config.validate_account(&bad).is_err());
        bad = account;
        bad.extra.insert(
            "ws_host".to_owned(),
            Value::String("example.com".to_owned()),
        );
        assert!(config.validate_account(&bad).is_err());
    }
}
