use gw_core::account::Account;
use gw_core::config::CodexClientModePolicy;
use gw_core::error::{UpstreamError, UpstreamErrorKind};

use crate::identity::{runtime_os_for_type, CodexIdentity};
use crate::transport::session::SessionEndpoints;
use crate::transport::{HttpTlsProfile, TransportConfig};

#[derive(Clone, Debug)]
pub struct CodexConfig {
    pub chatgpt_base_url: String,
    pub websocket_url: Option<String>,
    pub auth_base_url: String,
    pub transport: TransportConfig,
    pub companion_enabled: bool,
    /// 是否主动向 `/backend-api/codex/analytics-events/events` 上报遥测（默认关闭，与出站
    /// `"analytics_enabled": false` 一致）。
    pub analytics_enabled: bool,
    /// 是否允许客户端使用 Fast 加速档（`service_tier: "priority"` / `"fast"`，默认关闭）。
    pub allow_fast_tier: bool,
    /// B 线（泛 `/v1/responses`）未显式指定 `reasoning.effort` 时的默认保底档位。
    pub default_reasoning_effort: Option<String>,
    /// 出站客户端模式锁定策略（默认 `SingleCli`：未显式覆写的账号一律锁定 `codex-tui`）。
    pub client_mode_policy: CodexClientModePolicy,
    /// 单账号 `wham/accounts/check` + `codex/models` 伴随检查的基准 TTL（实际按账号加 1x~2x 抖动）。
    pub companion_check_ttl: std::time::Duration,
    /// 全局线程会话 LRU 上限，活跃会话可暂时超过，结束后下一轮再回收。
    pub session_lru_limit: usize,
    pub session_reap_interval: std::time::Duration,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            chatgpt_base_url: "https://chatgpt.com/backend-api/".to_owned(),
            websocket_url: None,
            auth_base_url: "https://auth.openai.com".to_owned(),
            transport: TransportConfig::default(),
            companion_enabled: true,
            analytics_enabled: false,
            allow_fast_tier: false,
            default_reasoning_effort: Some("medium".to_owned()),
            client_mode_policy: CodexClientModePolicy::SingleCli,
            companion_check_ttl: std::time::Duration::from_secs(6 * 3600),
            session_lru_limit: 1024,
            session_reap_interval: std::time::Duration::from_secs(30),
        }
    }
}

impl CodexConfig {
    pub fn endpoints(&self) -> SessionEndpoints {
        let http_url = format!("{}codex/responses", self.chatgpt_base_url);
        let websocket_url = if let Some(url) = http_url.strip_prefix("https://") {
            format!("wss://{url}")
        } else if let Some(url) = http_url.strip_prefix("http://") {
            format!("ws://{url}")
        } else {
            http_url.clone()
        };
        SessionEndpoints {
            websocket_url: self.websocket_url.clone().unwrap_or(websocket_url),
            http_url,
        }
    }

    pub fn transport_for_account(
        &self,
        account: &Account,
    ) -> Result<TransportConfig, UpstreamError> {
        let proxy = account
            .extra_str("proxy")
            .map(str::trim)
            .filter(|proxy| !proxy.is_empty())
            .ok_or_else(|| UpstreamError::bad_request("codex 账号必须配置 http/https 代理"))?;
        let url = url::Url::parse(proxy)
            .map_err(|error| UpstreamError::bad_request(format!("codex 代理 URL 无效：{error}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(UpstreamError::bad_request(
                "codex 只支持 http/https CONNECT 代理，禁止回退直连",
            ));
        }
        let runtime_os = account
            .extra_str("codex_os_type")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(runtime_os_for_type)
            .unwrap_or_else(|| {
                let extra_map = account.extra.clone().into_iter().collect();
                let (identity, _) = CodexIdentity::resolve_preserving_with_proxy(
                    &extra_map,
                    &account.account_id,
                    Some(proxy),
                );
                identity.runtime_os()
            });
        let mut transport = self.transport.clone();
        transport.proxy_url = Some(proxy.to_owned());
        transport.account_id = Some(account.account_id.clone());
        transport.http_tls_profile = HttpTlsProfile::from_runtime_os(runtime_os);
        Ok(transport)
    }

    pub fn validate_account(&self, account: &Account) -> Result<(), UpstreamError> {
        self.transport_for_account(account).map(|_| ())?;
        for key in [
            "access_token",
            "refresh_token",
            "id_token",
            "chatgpt_account_id",
        ] {
            let missing = account
                .extra_str(key)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .is_none();
            if missing {
                return Err(UpstreamError::new(
                    UpstreamErrorKind::BadRequest,
                    format!("codex 账号缺少 {key}"),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::BTreeMap;

    fn account_with_os(os_type: &str) -> Account {
        let mut extra = BTreeMap::new();
        extra.insert(
            "proxy".to_owned(),
            Value::String("http://127.0.0.1:8080".to_owned()),
        );
        extra.insert("codex_os_type".to_owned(), Value::String(os_type.to_owned()));
        Account {
            account_id: format!("acct-{os_type}"),
            provider: "codex".to_owned(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra,
        }
    }

    #[test]
    fn transport_for_account_selects_http_tls_profile_matching_account_os() {
        let cfg = CodexConfig::default();
        assert_eq!(
            cfg.transport_for_account(&account_with_os("Debian"))
                .unwrap()
                .http_tls_profile,
            HttpTlsProfile::LinuxOpenSsl35
        );
        assert_eq!(
            cfg.transport_for_account(&account_with_os("Ubuntu"))
                .unwrap()
                .http_tls_profile,
            HttpTlsProfile::LinuxOpenSsl35
        );
        assert_eq!(
            cfg.transport_for_account(&account_with_os("Windows"))
                .unwrap()
                .http_tls_profile,
            HttpTlsProfile::WindowsSchannel
        );
        assert_eq!(
            cfg.transport_for_account(&account_with_os("Mac OS"))
                .unwrap()
                .http_tls_profile,
            HttpTlsProfile::MacOsSecureTransport
        );
    }
}
