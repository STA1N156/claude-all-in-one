use gw_core::account::Account;
use gw_core::error::{UpstreamError, UpstreamErrorKind};

use crate::transport::session::SessionEndpoints;
use crate::transport::TransportConfig;

#[derive(Clone, Debug)]
pub struct CodexConfig {
    pub chatgpt_base_url: String,
    pub websocket_url: Option<String>,
    pub auth_base_url: String,
    pub transport: TransportConfig,
    pub companion_enabled: bool,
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
        let mut transport = self.transport.clone();
        transport.proxy_url = Some(proxy.to_owned());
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
