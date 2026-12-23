//! Codex 的 WebSocket 主传输、HTTP/2 + HTTP/1.1 池化传输、按账号隔离 TLS 票据与 Cookie Jar。

pub mod http;
mod net;
pub mod session;
pub mod stream;
pub mod ws;

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use rustls_aws::ClientConfig;
use thiserror::Error;
use url::Url;

use self::http::AccountHttpPool;
pub use self::net::HttpTlsProfile;
use self::net::{build_http_rustls_config, build_rustls_config, PROXY_CONNECT_ALPN, WS_ALPN};

#[derive(Clone, Debug)]
pub struct TransportConfig {
    /// 每个账号显式指定的 HTTP/HTTPS CONNECT 代理，不读取进程代理环境。
    pub proxy_url: Option<String>,
    /// 测试或私有上游使用的额外 CA，不读取 CODEX_CA_CERTIFICATE 等环境变量。
    pub ca_certificate: Option<PathBuf>,
    /// TCP + 代理 CONNECT + TLS 握手超时（提交前超时）。
    pub connect_timeout: Duration,
    /// HTTP 等待响应头（TTFB）超时（与 TCP/TLS 建连超时分离，属提交后超时）。
    pub ttfb_timeout: Duration,
    /// 非流式 HTTP 响应体读取超时（`HttpResponse::into_bytes` 使用）。
    pub body_read_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_connections: usize,
    pub websocket_retries: usize,
    /// 归属账号 ID：设置后自动命中按账号隔离的连接池、TLS 1.3 票据与 Cookie Jar。
    pub account_id: Option<String>,
    /// 显式注入的按账号隔离传输池；为 None 且设置了 `account_id` 时使用进程默认池。
    pub pool: Option<Arc<AccountTransportPool>>,
    /// 账号代理配置的权威单调版本（或由 `AccountTransportPool::register_account_proxy` 返回的本地代际），
    /// 防止延迟到达的旧配置覆写新代理或使用过期代理私自建连。
    pub proxy_generation: Option<u64>,
    /// HTTP 控制面/回退 TLS 指纹画像（按账号设备 OS 自动匹配 Linux OpenSSL 3.5 / Windows SChannel / macOS SecureTransport）。
    pub http_tls_profile: HttpTlsProfile,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            proxy_url: None,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(15),
            ttfb_timeout: Duration::from_secs(120),
            body_read_timeout: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(300),
            max_connections: 32,
            websocket_retries: 2,
            account_id: None,
            pool: None,
            proxy_generation: None,
            http_tls_profile: HttpTlsProfile::default(),
        }
    }
}

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("建立连接超时")]
    ConnectTimeout,
    #[error("连接或流等待超时")]
    Timeout,
    #[error("网络 I/O：{0}")]
    Io(#[from] std::io::Error),
    #[error("URL 或代理配置无效：{0}")]
    Url(String),
    #[error("TLS 配置或握手失败：{0}")]
    Tls(String),
    #[error("HTTP 传输失败：{0}")]
    Http(String),
    #[error("WebSocket 传输失败：{0}")]
    WebSocket(String),
    #[error("上游协议错误：{0}")]
    Protocol(String),
    #[error("本地外发报文校验失败：{0}")]
    LocalSchema(String),
    #[error("previous_response_id 已失效，需要重发完整请求")]
    PreviousResponseNotFound,
    #[error("WebSocket 到达连接时限，需要新建连接")]
    WebSocketConnectionLimitReached,
    #[error("WebSocket 消息超过服务端上限，需回退 HTTP")]
    WebsocketMessageTooLarge,
    #[error("正式请求已写出：{0}")]
    RequestWritten(Box<TransportError>),
    #[error("上游返回状态 {status}：{message}")]
    UpstreamStatus {
        status: u16,
        headers: Vec<(String, String)>,
        message: String,
    },
    #[error("上游错误事件：{body}")]
    UpstreamEvent { status: Option<u16>, body: String },
    #[error("JSON 解析失败：{0}")]
    Json(#[from] serde_json::Error),
    #[error("请求改写失败：{0}")]
    Rewrite(#[from] crate::rewrite::RewriteError),
}

impl TransportError {
    /// 是否为确定发生在提交请求前的建连/握手超时（可安全判为 `NotSubmitted`）。
    pub fn is_pre_submit_timeout(&self) -> bool {
        matches!(self, Self::ConnectTimeout)
    }

    /// 是否为确定发生在正式请求写出前的传输/建连错误（可安全判为 `NotSubmitted`）。
    /// `RequestWritten(_)` 与提交后 `Timeout`（TTFB/读写超时）均返回 `false`。
    pub fn is_pre_submit_error(&self) -> bool {
        matches!(
            self,
            Self::ConnectTimeout
                | Self::Io(_)
                | Self::Tls(_)
                | Self::Url(_)
                | Self::Http(_)
                | Self::WebSocket(_)
                | Self::WebsocketMessageTooLarge
        )
    }

    /// 提取错误携带的 HTTP/上游状态码（含 `RequestWritten` 包装层）。
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::RequestWritten(inner) => inner.status_code(),
            Self::UpstreamStatus { status, .. } => Some(*status),
            Self::UpstreamEvent { status, .. } => *status,
            _ => None,
        }
    }

    /// 是否命中了 Cloudflare `cf-mitigated` / 质询拦截。
    pub fn is_cloudflare_mitigated(&self) -> bool {
        match self {
            Self::RequestWritten(inner) => inner.is_cloudflare_mitigated(),
            Self::UpstreamStatus { message, .. } => {
                let lower = message.to_ascii_lowercase();
                lower.contains("cf-mitigated")
                    || lower.contains("cf-ray")
                    || lower.contains("just a moment")
                    || lower.contains("cloudflare")
            }
            _ => false,
        }
    }
}

/// 账号代理版本过期或同版本代理冲突错误：严格拒绝旧配置覆写或私自绕过连接池建连。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("账号代理版本过期或冲突（请求 revision={requested}，当前 revision={current}）")]
pub struct StaleProxyRevision {
    pub requested: u64,
    pub current: u64,
}

/// 按 `account_id` 严格隔离的传输池：
/// - 每号独立缓存 `Arc<ClientConfig>`：HTTP 控制面/回退使用空 ALPN `[]`（与官方默认 `native-tls` 行为一致，纯 HTTP/1.1）+ OS 匹配的 `ClientHelloProfile`；HTTPS 代理 CONNECT ALPN `["http/1.1"]`；WS ALPN `[]`；
/// - 每号独立 HTTP 长连接池（保留 H2/H1 路径）与内存 Cookie Jar；
/// - 按持久化权威单调 `revision`（或兼容旧接口的本地单调代际）管理代理出口，保留退役墓碑，拒绝过期版本或已退役/缺失账号私自建连。
#[derive(Default)]
pub struct AccountTransportPool {
    inner: Mutex<AccountPoolInner>,
}

#[derive(Default)]
struct AccountPoolInner {
    /// 一旦 `retire_removed_accounts` 执行过权威全量同步，即开启权威模式：
    /// 不在活跃集合中的缺失账号与已退役墓碑一律禁止由数据面 `state_for` 私自建连。
    authoritative: bool,
    accounts: HashMap<String, AccountSlot>,
}

struct AccountSlot {
    revision: u64,
    effective_proxy: Option<String>,
    state: Option<Arc<AccountTransportState>>,
    retired: bool,
}

impl std::fmt::Debug for AccountTransportPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountTransportPool")
            .field("accounts", &self.account_count())
            .finish()
    }
}

pub(crate) struct AccountTransportState {
    pub(crate) revision: u64,
    pub(crate) proxy_url: Option<String>,
    pub(crate) ca_certificate: Option<PathBuf>,
    pub(crate) http_tls_profile: HttpTlsProfile,
    pub(crate) http_tls_config: Arc<ClientConfig>,
    pub(crate) proxy_tls_config: Arc<ClientConfig>,
    pub(crate) ws_tls_config: Arc<ClientConfig>,
    pub(crate) http_pool: AccountHttpPool,
    pub(crate) cookies: Mutex<AccountCookieJar>,
}

impl AccountTransportState {
    pub(crate) fn new(config: &TransportConfig, revision: u64) -> Result<Self, TransportError> {
        let http_tls_config =
            build_http_rustls_config(config.ca_certificate.as_deref(), config.http_tls_profile)?;
        let proxy_tls_config =
            build_rustls_config(config.ca_certificate.as_deref(), PROXY_CONNECT_ALPN)?;
        let ws_tls_config = build_rustls_config(config.ca_certificate.as_deref(), WS_ALPN)?;
        Ok(Self {
            revision,
            proxy_url: config.proxy_url.clone(),
            ca_certificate: config.ca_certificate.clone(),
            http_tls_profile: config.http_tls_profile,
            http_tls_config,
            proxy_tls_config,
            ws_tls_config,
            http_pool: AccountHttpPool::default(),
            cookies: Mutex::new(AccountCookieJar::default()),
        })
    }

    fn matches_config(&self, config: &TransportConfig) -> bool {
        self.proxy_url == config.proxy_url
            && self.ca_certificate == config.ca_certificate
            && self.http_tls_profile == config.http_tls_profile
    }
}

impl AccountTransportPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// 进程级按账号隔离默认池（当调用方仅在 `TransportConfig` 设置 `account_id` 而未显式传 `pool` 时使用）。
    pub fn global() -> &'static Arc<Self> {
        static GLOBAL: OnceLock<Arc<AccountTransportPool>> = OnceLock::new();
        GLOBAL.get_or_init(|| Arc::new(AccountTransportPool::new()))
    }

    /// 立即驱逐指定账号的 HTTP 连接池、TLS 票据缓存与 Cookie Jar，同时保留并递增单调版本。
    pub fn evict_account(&self, account_id: &str) {
        let mut inner = self.inner.lock();
        if let Some(slot) = inner.accounts.get_mut(account_id) {
            slot.revision = slot.revision.saturating_add(1);
            slot.state = None;
        }
    }

    /// 显式退役指定账号并保留墓碑：清空连接池/TLS 票据/Cookie Jar 并推进版本号，
    /// 阻止旧快照或滞后任务私自重建连接，除非后续收到严格更高版本的权威重新启用。
    pub fn retire_account(&self, account_id: &str, revision: u64) -> bool {
        let mut inner = self.inner.lock();
        match inner.accounts.get_mut(account_id) {
            Some(slot) => {
                let was_active = !slot.retired || slot.state.is_some();
                slot.revision = revision.max(slot.revision.saturating_add(1));
                slot.effective_proxy = None;
                slot.state = None;
                slot.retired = true;
                was_active
            }
            None => {
                inner.accounts.insert(
                    account_id.to_owned(),
                    AccountSlot {
                        revision: revision.max(1),
                        effective_proxy: None,
                        state: None,
                        retired: true,
                    },
                );
                false
            }
        }
    }

    /// 判断账号是否处于已退役墓碑状态。
    pub fn is_account_retired(&self, account_id: &str) -> bool {
        self.inner
            .lock()
            .accounts
            .get(account_id)
            .is_some_and(|slot| slot.retired)
    }

    /// 按持久化权威单调 `revision` 同步账号有效代理：
    /// - 已退役墓碑仅允许 `revision > current` 的严格新版本重新激活（返回 `Ok(true)`），其余一律返回 `Err(StaleProxyRevision)`；
    /// - 活跃账号在 `revision == current && proxy == effective_proxy` 时完全幂等返回 `Ok(false)`，不推进版本、不驱逐连接；
    /// - `revision < current` 或 `revision == current` 但代理不一致：返回 `Err(StaleProxyRevision)`，绝不覆写；
    /// - `revision > current`：推进版本；若代理发生变更则立即驱逐旧连接池/TLS 票据/Cookie Jar 并返回 `Ok(true)`。
    pub fn sync_account_proxy_revision(
        &self,
        account_id: &str,
        revision: u64,
        proxy_url: Option<&str>,
    ) -> Result<bool, StaleProxyRevision> {
        let mut inner = self.inner.lock();
        match inner.accounts.get_mut(account_id) {
            Some(slot) => {
                if slot.retired {
                    if revision <= slot.revision {
                        return Err(StaleProxyRevision {
                            requested: revision,
                            current: slot.revision,
                        });
                    }
                    slot.revision = revision;
                    slot.effective_proxy = proxy_url.map(ToOwned::to_owned);
                    slot.state = None;
                    slot.retired = false;
                    return Ok(true);
                }
                if revision < slot.revision {
                    return Err(StaleProxyRevision {
                        requested: revision,
                        current: slot.revision,
                    });
                }
                if revision == slot.revision {
                    if slot.effective_proxy.as_deref() == proxy_url {
                        return Ok(false);
                    }
                    return Err(StaleProxyRevision {
                        requested: revision,
                        current: slot.revision,
                    });
                }
                let changed = slot.effective_proxy.as_deref() != proxy_url;
                slot.revision = revision;
                if changed {
                    slot.effective_proxy = proxy_url.map(ToOwned::to_owned);
                    slot.state = None;
                }
                Ok(changed)
            }
            None => {
                inner.accounts.insert(
                    account_id.to_owned(),
                    AccountSlot {
                        revision,
                        effective_proxy: proxy_url.map(ToOwned::to_owned),
                        state: None,
                        retired: false,
                    },
                );
                Ok(false)
            }
        }
    }

    /// 凭据原地换绑（即使出口代理 URL 未变）时强制清空账号级传输状态（Cookie Jar、TLS 票据与连接池），
    /// 杜绝旧凭据会话 Cookie 或连接复用串带到新凭据。
    pub fn reset_account_state(&self, account_id: &str) {
        let mut inner = self.inner.lock();
        if let Some(slot) = inner.accounts.get_mut(account_id) {
            slot.state = None;
        }
    }

    /// 原子登记/核对账号有效代理（兼容无外部版本号的调用方）：
    /// 若与当前记录不一致或曾退役则立即递增版本并清空连接池，返回 `(revision, changed)`。
    pub fn register_account_proxy(&self, account_id: &str, proxy_url: Option<&str>) -> (u64, bool) {
        let mut inner = self.inner.lock();
        match inner.accounts.get_mut(account_id) {
            Some(slot) => {
                if slot.retired || slot.effective_proxy.as_deref() != proxy_url {
                    slot.revision = slot.revision.saturating_add(1);
                    slot.effective_proxy = proxy_url.map(ToOwned::to_owned);
                    slot.state = None;
                    slot.retired = false;
                    (slot.revision, true)
                } else {
                    (slot.revision, false)
                }
            }
            None => {
                let revision = 1;
                inner.accounts.insert(
                    account_id.to_owned(),
                    AccountSlot {
                        revision,
                        effective_proxy: proxy_url.map(ToOwned::to_owned),
                        state: None,
                        retired: false,
                    },
                );
                (revision, false)
            }
        }
    }

    /// 同步账号当前代理配置；若与已登记出口不一致则立即驱逐并返回 `true`。
    pub fn sync_account_proxy(&self, account_id: &str, proxy_url: Option<&str>) -> bool {
        self.register_account_proxy(account_id, proxy_url).1
    }

    /// 读取账号当前单调代理版本（含已退役墓碑版本；未登记过则为 0）。
    pub fn account_revision(&self, account_id: &str) -> u64 {
        self.inner
            .lock()
            .accounts
            .get(account_id)
            .map_or(0, |slot| slot.revision)
    }

    /// 兼容别名：读取账号当前单调代理版本（未登记过则为 0）。
    pub fn account_generation(&self, account_id: &str) -> u64 {
        self.account_revision(account_id)
    }

    /// 当前持有活跃缓存状态的账号数。
    pub fn account_count(&self) -> usize {
        self.inner
            .lock()
            .accounts
            .values()
            .filter(|slot| !slot.retired && slot.state.is_some())
            .count()
    }

    /// 主动清理所有账号连接池中已过期/已关闭的空闲 H2/H1 连接（立即停止后台 H2 keepalive 任务）与过期 Cookie。
    pub fn sweep_idle(&self) -> usize {
        let states: Vec<Arc<AccountTransportState>> = {
            let inner = self.inner.lock();
            inner
                .accounts
                .values()
                .filter(|slot| !slot.retired)
                .filter_map(|slot| slot.state.as_ref().map(Arc::clone))
                .collect()
        };
        let now = now_unix_secs();
        let mut evicted = 0usize;
        for state in states {
            evicted += state.http_pool.sweep_idle();
            state.cookies.lock().prune(now);
        }
        evicted
    }

    /// 将已从活跃账号集合中移除的账号标记为退役墓碑（释放其连接池、TLS 票据与 Cookie Jar 并推进版本号），
    /// 同时启用权威活跃集拦截，防止滞后配置复活已移除或未知账号。
    pub fn retire_removed_accounts(&self, active_account_ids: &HashSet<String>) -> usize {
        let mut inner = self.inner.lock();
        inner.authoritative = true;
        let mut retired = 0usize;
        for (account_id, slot) in inner.accounts.iter_mut() {
            if !active_account_ids.contains(account_id) && (!slot.retired || slot.state.is_some()) {
                slot.revision = slot.revision.saturating_add(1);
                slot.effective_proxy = None;
                slot.state = None;
                slot.retired = true;
                retired += 1;
            }
        }
        retired
    }

    pub(crate) fn state_for(
        &self,
        account_id: &str,
        config: &TransportConfig,
    ) -> Result<Arc<AccountTransportState>, TransportError> {
        let seen_rev = {
            let mut inner = self.inner.lock();
            let authoritative = inner.authoritative;
            if let Some(slot) = inner.accounts.get_mut(account_id) {
                if slot.retired {
                    return Err(TransportError::Protocol(format!(
                        "账号 {account_id} 已退役（revision={}），拒绝复活或重建传输连接",
                        slot.revision
                    )));
                }
                if let Some(req_rev) = config.proxy_generation {
                    if req_rev < slot.revision {
                        return Err(TransportError::Protocol(
                            StaleProxyRevision {
                                requested: req_rev,
                                current: slot.revision,
                            }
                            .to_string(),
                        ));
                    }
                    if req_rev == slot.revision && slot.effective_proxy != config.proxy_url {
                        return Err(TransportError::Protocol(
                            StaleProxyRevision {
                                requested: req_rev,
                                current: slot.revision,
                            }
                            .to_string(),
                        ));
                    }
                    if req_rev > slot.revision {
                        let changed = slot.effective_proxy != config.proxy_url;
                        slot.revision = req_rev;
                        if changed {
                            slot.effective_proxy = config.proxy_url.clone();
                            slot.state = None;
                        }
                    }
                } else if slot.effective_proxy != config.proxy_url {
                    slot.revision = slot.revision.saturating_add(1);
                    slot.effective_proxy = config.proxy_url.clone();
                    slot.state = None;
                }

                if let Some(existing) = &slot.state {
                    if existing.revision <= slot.revision && existing.matches_config(config) {
                        return Ok(Arc::clone(existing));
                    }
                }
                slot.revision
            } else {
                if authoritative {
                    return Err(TransportError::Protocol(format!(
                        "账号 {account_id} 不在当前权威活跃账号集合中，拒绝重建传输连接"
                    )));
                }
                let initial_rev = config.proxy_generation.unwrap_or(1);
                inner.accounts.insert(
                    account_id.to_owned(),
                    AccountSlot {
                        revision: initial_rev,
                        effective_proxy: config.proxy_url.clone(),
                        state: None,
                        retired: false,
                    },
                );
                initial_rev
            }
        };

        let fresh = Arc::new(AccountTransportState::new(config, seen_rev)?);
        let mut inner = self.inner.lock();
        let Some(slot) = inner.accounts.get_mut(account_id) else {
            return Err(TransportError::Protocol(format!(
                "账号 {account_id} 的传输池槽位已在建连前被移除"
            )));
        };
        if slot.retired {
            return Err(TransportError::Protocol(format!(
                "账号 {account_id} 在建连期间已退役（revision={}），拒绝写入缓存",
                slot.revision
            )));
        }
        if let Some(req_rev) = config.proxy_generation {
            if req_rev < slot.revision
                || (req_rev == slot.revision && slot.effective_proxy != config.proxy_url)
            {
                return Err(TransportError::Protocol(
                    StaleProxyRevision {
                        requested: req_rev,
                        current: slot.revision,
                    }
                    .to_string(),
                ));
            }
        }
        if slot.revision != seen_rev || slot.effective_proxy != config.proxy_url {
            return Err(TransportError::Protocol(
                StaleProxyRevision {
                    requested: seen_rev,
                    current: slot.revision,
                }
                .to_string(),
            ));
        }
        if let Some(existing) = &slot.state {
            if existing.revision <= slot.revision && existing.matches_config(config) {
                return Ok(Arc::clone(existing));
            }
        }
        slot.state = Some(Arc::clone(&fresh));
        Ok(fresh)
    }

    pub async fn http_post(
        &self,
        account_id: &str,
        url: &str,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        config: &TransportConfig,
    ) -> Result<http::HttpResponse, TransportError> {
        let state = self.state_for(account_id, config)?;
        http::request_with_state(
            ::http::Method::POST,
            url,
            headers,
            body,
            config,
            Some(state),
        )
        .await
    }

    pub async fn http_get(
        &self,
        account_id: &str,
        url: &str,
        headers: Vec<(String, String)>,
        config: &TransportConfig,
    ) -> Result<http::HttpResponse, TransportError> {
        let state = self.state_for(account_id, config)?;
        http::request_with_state(
            ::http::Method::GET,
            url,
            headers,
            Vec::new(),
            config,
            Some(state),
        )
        .await
    }

    pub async fn ws_connect(
        &self,
        account_id: &str,
        url: &str,
        headers: Vec<(String, String)>,
        config: &TransportConfig,
    ) -> Result<ws::WsConnection, TransportError> {
        let state = self.state_for(account_id, config)?;
        ws::WsConnection::connect_with_state(url, headers, config, Some(state)).await
    }
}

/// 根据 `TransportConfig` 解析按账号隔离的传输状态；未配置 `account_id` 时返回 `None`（单次隔离，不跨测试串扰）。
pub(crate) fn resolve_account_state(
    config: &TransportConfig,
) -> Result<Option<Arc<AccountTransportState>>, TransportError> {
    let Some(account_id) = config
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    let pool = match &config.pool {
        Some(pool) => pool.as_ref(),
        None => AccountTransportPool::global().as_ref(),
    };
    pool.state_for(account_id, config).map(Some)
}

// ---------------------------------------------------------------------------
// 按账号隔离的轻量级内存 Cookie Jar（保存 Cloudflare __cf_bm / _cfuvid 等）
// ---------------------------------------------------------------------------

const MAX_COOKIES_PER_ACCOUNT: usize = 64;

#[derive(Clone, Debug)]
struct StoredCookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
    expires_at_unix: Option<i64>,
    updated_at_unix: i64,
}

#[derive(Default, Debug)]
pub(crate) struct AccountCookieJar {
    entries: Vec<StoredCookie>,
}

/// 对齐官方 `openai/codex` `rust-v0.178.0` `http-client/src/chatgpt_hosts.rs:3-11`：
/// 生产流量仅允许 `https`/`wss` 下的 ChatGPT 域读写 Cloudflare/路由 Cookie，
/// 严禁对 `auth.openai.com`、第三方域或明文 `http://chatgpt.com` / `ws://chatgpt.com` 存取 Cookie；
/// 仅本地回环 mock 测试端点（`127.0.0.1`/`::1`/`localhost` 且路径以 `/backend-api/` 开头，绝不含 `/oauth/`）放行。
fn is_allowed_chatgpt_cookie_url(url: &Url) -> bool {
    let Some(raw_host) = url.host_str() else {
        return false;
    };
    let host = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host)
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let is_loopback = host == "localhost"
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if is_loopback {
        return matches!(url.scheme(), "http" | "https" | "ws" | "wss")
            && url.path().starts_with("/backend-api/");
    }
    if !matches!(url.scheme(), "https" | "wss") {
        return false;
    }
    host == "chatgpt.com"
        || host.ends_with(".chatgpt.com")
        || host == "chat.openai.com"
        || host == "chatgpt-staging.com"
        || host.ends_with(".chatgpt-staging.com")
}

/// 对齐官方 `openai/codex` `rust-v0.178.0` `http-client/src/chatgpt_cloudflare_cookies.rs:197-214`：
/// 严格仅放行 10 个 Cloudflare / OpenAI LB 基础设施 Cookie 精确名及 `cf_chl_*` 前缀，拒绝任何会话/鉴权 Cookie。
fn is_allowed_cloudflare_cookie_name(name: &str) -> bool {
    matches!(
        name,
        "__cf_bm"
            | "__cflb"
            | "__cfruid"
            | "__cfseq"
            | "__cfwaitingroom"
            | "__oailb"
            | "_cfuvid"
            | "cf_clearance"
            | "cf_ob_info"
            | "cf_use_ob"
    ) || name.starts_with("cf_chl_")
}

impl AccountCookieJar {
    pub(crate) fn store_from_headers(&mut self, url: &Url, headers: &[(String, String)]) {
        if !is_allowed_chatgpt_cookie_url(url) {
            return;
        }
        let Some(raw_host) = url.host_str() else {
            return;
        };
        let host = raw_host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(raw_host)
            .to_ascii_lowercase();
        let from_secure_origin = matches!(url.scheme(), "https" | "wss");
        let default_path = default_cookie_path(url.path());
        let now = now_unix_secs();
        for (name, value) in headers {
            if !name.eq_ignore_ascii_case("set-cookie") {
                continue;
            }
            if let Some(parsed) = parse_set_cookie(value, &host, &default_path, now) {
                if is_allowed_cloudflare_cookie_name(&parsed.name) {
                    self.upsert(parsed, now, from_secure_origin);
                }
            }
        }
        self.prune(now);
    }

    pub(crate) fn cookie_header_for(&mut self, url: &Url) -> Option<String> {
        if !is_allowed_chatgpt_cookie_url(url) {
            return None;
        }
        let raw_host = url.host_str()?;
        let host = raw_host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(raw_host)
            .to_ascii_lowercase();
        let path = if url.path().is_empty() { "/" } else { url.path() };
        let is_secure = matches!(url.scheme(), "https" | "wss");
        let now = now_unix_secs();
        self.prune(now);

        // RFC 6265 §5.4：匹配 Cookie 按 path 长度降序排列（同长保持先写入顺序）。
        let mut matched: Vec<&StoredCookie> = self
            .entries
            .iter()
            .filter(|c| {
                if !is_allowed_cloudflare_cookie_name(&c.name) {
                    return false;
                }
                if c.secure && !is_secure {
                    return false;
                }
                if !domain_matches(&host, &c.domain, c.host_only) {
                    return false;
                }
                path_matches(path, &c.path)
            })
            .collect();
        matched.sort_by(|a, b| b.path.len().cmp(&a.path.len()));
        let pairs: Vec<String> = matched
            .into_iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect();
        if pairs.is_empty() {
            None
        } else {
            Some(pairs.join("; "))
        }
    }

    fn upsert(&mut self, cookie: StoredCookie, now: i64, from_secure_origin: bool) {
        // RFC 6265bis §5.3：明文源不得写入 Secure Cookie，也不得覆写/删除既有 Secure Cookie。
        if !from_secure_origin {
            if cookie.secure {
                return;
            }
            let would_clobber_secure = self.entries.iter().any(|existing| {
                existing.secure
                    && existing.name == cookie.name
                    && existing.domain == cookie.domain
                    && existing.path == cookie.path
            });
            if would_clobber_secure {
                return;
            }
        }
        // RFC 6265 §5.3：Cookie 名称区分大小写。
        self.entries.retain(|existing| {
            !(existing.name == cookie.name
                && existing.domain == cookie.domain
                && existing.path == cookie.path)
        });
        if cookie.expires_at_unix.is_some_and(|exp| exp <= now) {
            return;
        }
        self.entries.push(cookie);
        if self.entries.len() > MAX_COOKIES_PER_ACCOUNT {
            self.entries.sort_by_key(|c| c.updated_at_unix);
            let excess = self.entries.len() - MAX_COOKIES_PER_ACCOUNT;
            self.entries.drain(..excess);
        }
    }

    fn prune(&mut self, now: i64) {
        self.entries
            .retain(|c| c.expires_at_unix.is_none_or(|exp| exp > now));
    }
}

fn parse_set_cookie(
    raw: &str,
    request_host: &str,
    default_path: &str,
    now: i64,
) -> Option<StoredCookie> {
    let mut parts = raw.split(';');
    let first = parts.next()?.trim();
    let (name, value) = first.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let value = value.trim();

    let mut domain = request_host.to_owned();
    let mut host_only = true;
    let mut path = default_path.to_owned();
    let mut secure = false;
    let mut max_age: Option<i64> = None;
    let mut expires: Option<i64> = None;

    for attr in parts {
        let attr = attr.trim();
        if attr.is_empty() {
            continue;
        }
        if let Some((k, v)) = attr.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("domain") {
                // RFC 6265 §5.2.3 仅允许去除至多 1 个前导 `.`；
                // 绝不剥离尾随 `.`（如 `chatgpt.com.`）或多个前导 `.`（如 `..chatgpt.com`），畸形域名整条拒绝。
                let normalized = v.strip_prefix('.').unwrap_or(v);
                if normalized.is_empty()
                    || normalized.starts_with('.')
                    || normalized.ends_with('.')
                    || !is_valid_cookie_domain_syntax(normalized)
                {
                    return None;
                }
                let candidate = normalized.to_ascii_lowercase();
                // RFC 6265 §5.3 Step 5-6：显式 Domain 属性无效、属公共后缀、越过请求主机 eTLD+1 边界
                // （如 bucket.s3.amazonaws.com 试图写入 Domain=amazonaws.com）或与请求主机不匹配时，
                // 必须整条拒绝，绝不静默降级为 host-only cookie。
                if is_public_suffix_or_single_label(&candidate)
                    || request_host.parse::<IpAddr>().is_ok()
                    || candidate.parse::<IpAddr>().is_ok()
                    || !domain_matches(request_host, &candidate, false)
                    || !within_request_registrable_domain(request_host, &candidate)
                {
                    return None;
                }
                domain = candidate;
                host_only = false;
            } else if k.eq_ignore_ascii_case("path") && v.starts_with('/') {
                path = v.to_owned();
            } else if k.eq_ignore_ascii_case("max-age") {
                if let Ok(secs) = v.parse::<i64>() {
                    max_age = Some(secs);
                }
            } else if k.eq_ignore_ascii_case("expires") {
                if let Some(ts) = parse_http_date_unix(v) {
                    expires = Some(ts);
                }
            }
        } else if attr.eq_ignore_ascii_case("secure") {
            secure = true;
        }
    }

    let expires_at_unix = match max_age {
        Some(secs) if secs <= 0 => Some(0),
        Some(secs) => Some(now.saturating_add(secs)),
        None => expires,
    };

    Some(StoredCookie {
        name: name.to_owned(),
        value: value.to_owned(),
        domain,
        host_only,
        path,
        secure,
        expires_at_unix,
        updated_at_unix: now,
    })
}

/// 校验 Cookie `Domain=` 标签语法：禁止空标签、首尾 `-`、非法字符、全数字 TLD 或超长主机名。
fn is_valid_cookie_domain_syntax(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 {
        return false;
    }
    let mut label_count = 0usize;
    let mut last_label = "";
    for label in domain.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
        label_count += 1;
        last_label = label;
    }
    label_count >= 2 && last_label.len() >= 2 && !last_label.bytes().all(|b| b.is_ascii_digit())
}

/// 确保显式 `Domain=` 不得越过 `request_host` 的官方 PSL 可注册主域（eTLD+1）向上扩散
/// （例如阻止 `bucket.s3.amazonaws.com` 设置 `Domain=amazonaws.com` 或 `portal.school.k12.ca.us` 设置 `Domain=ca.us`）。
fn within_request_registrable_domain(request_host: &str, candidate: &str) -> bool {
    let Some(req_domain) = psl::domain(request_host.as_bytes()) else {
        return false;
    };
    let Ok(req_etld_plus_one) = std::str::from_utf8(req_domain.as_bytes()) else {
        return false;
    };
    domain_matches(candidate, req_etld_plus_one, false)
}

/// 基于官方 Mozilla Public Suffix List（`psl` crate 内置完整后缀表，无网络访问）拦截单标签 TLD 与任意多级公共后缀
/// （如 `com`、`co.uk`、`k12.ca.us`、`s3.amazonaws.com`、`workers.dev` 等），防止超范围域 Cookie 跨租户泄露。
fn is_public_suffix_or_single_label(domain: &str) -> bool {
    let bytes = domain.as_bytes();
    if domain.is_empty() || !domain.contains('.') {
        return true;
    }
    // `psl::domain` 仅在存在可注册主域标签（即域名本身不是公共后缀且至少包含 <registrable>.<suffix>）时返回 Some。
    let Some(registrable) = psl::domain(bytes) else {
        return true;
    };
    // 双重保险：若匹配到的公共后缀本身覆盖整个域名，也必须拒绝。
    psl::suffix(bytes).is_some_and(|suffix| suffix.as_bytes() == bytes)
        || registrable.suffix().as_bytes() == bytes
}

fn default_cookie_path(req_path: &str) -> String {
    if !req_path.starts_with('/') {
        return "/".to_owned();
    }
    match req_path.rfind('/') {
        Some(0) | None => "/".to_owned(),
        Some(idx) => req_path[..idx].to_owned(),
    }
}

fn domain_matches(request_host: &str, cookie_domain: &str, host_only: bool) -> bool {
    if request_host == cookie_domain {
        return true;
    }
    if host_only {
        return false;
    }
    request_host
        .strip_suffix(cookie_domain)
        .is_some_and(|prefix| prefix.ends_with('.'))
}

fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    if !request_path.starts_with(cookie_path) {
        return false;
    }
    cookie_path.ends_with('/') || request_path.as_bytes().get(cookie_path.len()) == Some(&b'/')
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 解析 IMF-fixdate / RFC 850 日期（如 `Wed, 21 Oct 2026 07:28:00 GMT`）为 Unix 秒。
fn parse_http_date_unix(raw: &str) -> Option<i64> {
    let after_comma = raw.split_once(',').map(|(_, rest)| rest.trim()).unwrap_or(raw.trim());
    let tokens: Vec<&str> = after_comma
        .split(|c: char| c.is_ascii_whitespace() || c == '-')
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.len() < 4 {
        return None;
    }
    let day: i64 = tokens[0].parse().ok()?;
    let month: i64 = match tokens[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let mut year: i64 = tokens[2].parse().ok()?;
    if year < 100 {
        year += if year >= 70 { 1900 } else { 2000 };
    }
    let mut hms = tokens[3].split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let min: i64 = hms.next()?.parse().ok()?;
    let sec: i64 = hms.next()?.parse().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + min * 60 + sec)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_transport_pool_caches_tls_config_and_evicts_on_proxy_change() {
        let pool = AccountTransportPool::new();
        let (gen1, changed1) = pool.register_account_proxy("acct-a", Some("http://127.0.0.1:10001"));
        assert!(!changed1);
        assert_eq!(gen1, 1);

        let cfg_a1 = TransportConfig {
            proxy_url: Some("http://127.0.0.1:10001".to_owned()),
            proxy_generation: Some(gen1),
            ..TransportConfig::default()
        };
        let s1 = pool.state_for("acct-a", &cfg_a1).unwrap();
        let s2 = pool.state_for("acct-a", &cfg_a1).unwrap();
        assert!(
            Arc::ptr_eq(&s1.http_tls_config, &s2.http_tls_config),
            "同号同代理应复用 ClientConfig 以支持 TLS 1.3 票据复用"
        );
        assert!(Arc::ptr_eq(&s1.ws_tls_config, &s2.ws_tls_config));
        assert!(
            s1.http_tls_config.alpn_protocols.is_empty(),
            "官方 codex-cli 0.178.0 reqwest+native-tls 未启用 native-tls-alpn，HTTP 必须发空 ALPN 并走 HTTP/1.1"
        );
        assert!(
            s1.http_tls_config.client_hello_profile.is_some(),
            "HTTP 必须挂载按账号 OS 对应的 ClientHelloProfile"
        );
        assert_eq!(
            s1.proxy_tls_config.alpn_protocols,
            vec![b"http/1.1".to_vec()],
            "HTTPS CONNECT 代理连接只能协商 http/1.1"
        );
        assert!(s1.ws_tls_config.alpn_protocols.is_empty());
        assert!(
            s1.ws_tls_config.client_hello_profile.is_none(),
            "WS 保持官方同款默认 rustls 0.23.46 + aws-lc-rs 栈"
        );

        let s_other = pool.state_for("acct-b", &cfg_a1).unwrap();
        assert!(
            !Arc::ptr_eq(&s1.http_tls_config, &s_other.http_tls_config),
            "不同账号严禁共享 TLS ClientConfig / 票据缓存"
        );

        let (gen2, changed2) = pool.register_account_proxy("acct-a", Some("http://127.0.0.1:10002"));
        assert!(changed2);
        assert!(gen2 > gen1);

        let cfg_a2 = TransportConfig {
            proxy_url: Some("http://127.0.0.1:10002".to_owned()),
            proxy_generation: Some(gen2),
            ..TransportConfig::default()
        };
        let s3 = pool.state_for("acct-a", &cfg_a2).unwrap();
        assert!(
            !Arc::ptr_eq(&s1.http_tls_config, &s3.http_tls_config),
            "代理变更后必须立即驱逐重建"
        );
        assert_eq!(s3.revision, gen2);

        // 延迟到达的旧代际配置必须直接报错拒绝，绝不能静默创建未缓存连接或覆写新代际
        let stale_err = pool
            .state_for("acct-a", &cfg_a1)
            .err()
            .expect("过期代际请求必须显式报错拒绝");
        assert!(matches!(stale_err, TransportError::Protocol(_)));
        let current = pool.state_for("acct-a", &cfg_a2).unwrap();
        assert!(
            Arc::ptr_eq(&current.http_tls_config, &s3.http_tls_config),
            "过期代际请求不得覆写新代际缓存"
        );
    }

    #[test]
    fn authoritative_proxy_revision_rejects_stale_and_conflicting_registrations() {
        let pool = AccountTransportPool::new();
        assert!(!pool
            .sync_account_proxy_revision("acct-rev", 10, Some("http://127.0.0.1:20001"))
            .unwrap());
        assert_eq!(pool.account_revision("acct-rev"), 10);

        // 相同版本+相同代理：幂等通过
        assert!(!pool
            .sync_account_proxy_revision("acct-rev", 10, Some("http://127.0.0.1:20001"))
            .unwrap());

        // 相同版本+不同代理：冲突必须拒绝
        let conflict = pool
            .sync_account_proxy_revision("acct-rev", 10, Some("http://127.0.0.1:20002"))
            .unwrap_err();
        assert_eq!(
            conflict,
            StaleProxyRevision {
                requested: 10,
                current: 10
            }
        );

        // 推进至 revision=11 且切换代理：返回 true 并立即驱逐
        let cfg10 = TransportConfig {
            proxy_url: Some("http://127.0.0.1:20001".to_owned()),
            proxy_generation: Some(10),
            ..TransportConfig::default()
        };
        let s10 = pool.state_for("acct-rev", &cfg10).unwrap();
        assert!(pool
            .sync_account_proxy_revision("acct-rev", 11, Some("http://127.0.0.1:20002"))
            .unwrap());
        assert_eq!(pool.account_revision("acct-rev"), 11);

        // 延迟到达的旧版本（9 或 10）注册与建连必须全部拒绝
        assert_eq!(
            pool.sync_account_proxy_revision("acct-rev", 9, Some("http://127.0.0.1:20001"))
                .unwrap_err(),
            StaleProxyRevision {
                requested: 9,
                current: 11
            }
        );
        assert!(pool.state_for("acct-rev", &cfg10).is_err());

        let cfg11 = TransportConfig {
            proxy_url: Some("http://127.0.0.1:20002".to_owned()),
            proxy_generation: Some(11),
            ..TransportConfig::default()
        };
        let s11 = pool.state_for("acct-rev", &cfg11).unwrap();
        assert!(!Arc::ptr_eq(&s10.http_tls_config, &s11.http_tls_config));

        // 仅版本递增但代理未变（revision=12）：保留现有连接池与 TLS 票据
        assert!(!pool
            .sync_account_proxy_revision("acct-rev", 12, Some("http://127.0.0.1:20002"))
            .unwrap());
        let cfg12 = TransportConfig {
            proxy_url: Some("http://127.0.0.1:20002".to_owned()),
            proxy_generation: Some(12),
            ..TransportConfig::default()
        };
        let s12 = pool.state_for("acct-rev", &cfg12).unwrap();
        assert!(Arc::ptr_eq(&s11.http_tls_config, &s12.http_tls_config));
    }

    #[test]
    fn retire_removed_accounts_preserves_tombstones_and_blocks_resurrection() {
        let pool = AccountTransportPool::new();
        assert!(!pool
            .sync_account_proxy_revision("keep-a", 1, Some("http://127.0.0.1:21001"))
            .unwrap());
        assert!(!pool
            .sync_account_proxy_revision("drop-b", 1, Some("http://127.0.0.1:21002"))
            .unwrap());

        let cfg_keep = TransportConfig {
            proxy_url: Some("http://127.0.0.1:21001".to_owned()),
            proxy_generation: Some(1),
            ..TransportConfig::default()
        };
        let cfg_drop = TransportConfig {
            proxy_url: Some("http://127.0.0.1:21002".to_owned()),
            proxy_generation: Some(1),
            ..TransportConfig::default()
        };
        let keep_state = pool.state_for("keep-a", &cfg_keep).unwrap();
        let _ = pool.state_for("drop-b", &cfg_drop).unwrap();
        assert_eq!(pool.account_count(), 2);

        assert_eq!(pool.sweep_idle(), 0);
        let active: HashSet<String> = ["keep-a".to_owned()].into_iter().collect();
        assert_eq!(pool.retire_removed_accounts(&active), 1);
        assert_eq!(pool.account_count(), 1);
        assert!(pool.is_account_retired("drop-b"));
        assert!(!pool.is_account_retired("keep-a"));
        let tombstone_rev = pool.account_revision("drop-b");
        assert!(tombstone_rev > 1, "退役墓碑必须推进版本号而非归零");

        // 活跃账号未变更代理时再次同步同一版本：幂等且不破坏现有连接状态
        assert!(!pool
            .sync_account_proxy_revision("keep-a", 1, Some("http://127.0.0.1:21001"))
            .unwrap());
        let keep_state_after = pool.state_for("keep-a", &cfg_keep).unwrap();
        assert!(Arc::ptr_eq(&keep_state.http_tls_config, &keep_state_after.http_tls_config));

        // 已退役账号绝不能被旧版本、同版本或无版本 TransportConfig 复活
        assert!(pool.state_for("drop-b", &cfg_drop).is_err());
        assert!(pool.state_for("drop-b", &TransportConfig::default()).is_err());
        assert_eq!(
            pool.sync_account_proxy_revision("drop-b", tombstone_rev, Some("http://127.0.0.1:21002"))
                .unwrap_err(),
            StaleProxyRevision {
                requested: tombstone_rev,
                current: tombstone_rev,
            }
        );

        // 权威同步后，未知缺失账号也不能由数据面 state_for 私自建槽
        assert!(pool.state_for("never-seen", &TransportConfig::default()).is_err());

        // 仅当控制面提供严格更高版本号（> tombstone_rev）时才允许重新激活
        let reactivated_rev = tombstone_rev + 1;
        assert!(pool
            .sync_account_proxy_revision(
                "drop-b",
                reactivated_rev,
                Some("http://127.0.0.1:21003"),
            )
            .unwrap());
        assert!(!pool.is_account_retired("drop-b"));
        let cfg_reborn = TransportConfig {
            proxy_url: Some("http://127.0.0.1:21003".to_owned()),
            proxy_generation: Some(reactivated_rev),
            ..TransportConfig::default()
        };
        assert!(pool.state_for("drop-b", &cfg_reborn).is_ok());

        // 显式 retire_account 同样保留墓碑
        assert!(pool.retire_account("drop-b", reactivated_rev));
        assert!(pool.is_account_retired("drop-b"));
        assert!(pool.state_for("drop-b", &cfg_reborn).is_err());
    }

    #[test]
    fn timeout_variants_distinguish_pre_submit_and_post_submit() {
        assert!(TransportError::ConnectTimeout.is_pre_submit_timeout());
        assert!(TransportError::ConnectTimeout.is_pre_submit_error());
        assert!(TransportError::Http("handshake".to_owned()).is_pre_submit_error());
        assert!(!TransportError::Timeout.is_pre_submit_timeout());
        assert!(!TransportError::Timeout.is_pre_submit_error());
        assert!(
            !TransportError::RequestWritten(Box::new(TransportError::ConnectTimeout))
                .is_pre_submit_timeout()
        );
        assert!(
            !TransportError::RequestWritten(Box::new(TransportError::Http("reset".to_owned())))
                .is_pre_submit_error()
        );
    }

    #[test]
    fn cookie_jar_scopes_domain_path_secure_and_max_age() {
        let mut jar = AccountCookieJar::default();
        let url = Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap();
        jar.store_from_headers(
            &url,
            &[
                (
                    "set-cookie".to_owned(),
                    "__cf_bm=abc123; Path=/; Domain=.chatgpt.com; HttpOnly; Secure; Max-Age=1800"
                        .to_owned(),
                ),
                (
                    "set-cookie".to_owned(),
                    "_cfuvid=xyz789; Path=/backend-api; Secure".to_owned(),
                ),
            ],
        );
        let hdr = jar.cookie_header_for(&url).unwrap();
        assert!(hdr.contains("__cf_bm=abc123"));
        assert!(hdr.contains("_cfuvid=xyz789"));

        let other_host = Url::parse("https://auth.openai.com/oauth/token").unwrap();
        assert!(jar.cookie_header_for(&other_host).is_none());

        let insecure = Url::parse("http://chatgpt.com/backend-api/codex/responses").unwrap();
        assert!(jar.cookie_header_for(&insecure).is_none());

        // Max-Age=0 deletes cookie
        jar.store_from_headers(
            &url,
            &[(
                "set-cookie".to_owned(),
                "__cf_bm=deleted; Path=/; Domain=.chatgpt.com; Max-Age=0".to_owned(),
            )],
        );
        let after = jar.cookie_header_for(&url).unwrap();
        assert!(!after.contains("__cf_bm"));
        assert!(after.contains("_cfuvid=xyz789"));
    }

    #[test]
    fn cookie_jar_rejects_invalid_and_public_suffix_domains_and_is_case_sensitive() {
        let mut jar = AccountCookieJar::default();
        let url = Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap();
        jar.store_from_headers(
            &url,
            &[
                // 不匹配的 Domain 必须整条拒绝，绝不降级成 host-only
                (
                    "set-cookie".to_owned(),
                    "__cf_bm=evil; Domain=other.com; Path=/; Secure".to_owned(),
                ),
                // 单标签公共后缀必须拒绝
                (
                    "set-cookie".to_owned(),
                    "__cflb=tld; Domain=com; Path=/; Secure".to_owned(),
                ),
                // 空 Domain 必须拒绝
                (
                    "set-cookie".to_owned(),
                    "_cfuvid=empty; Domain=; Path=/; Secure".to_owned(),
                ),
                // 非 Cloudflare 会话/鉴权 Cookie 必须拒绝（对齐 official chatgpt_cloudflare_cookies.rs）
                (
                    "set-cookie".to_owned(),
                    "__Secure-next-auth.session-token=secret; Path=/; Secure".to_owned(),
                ),
                ("set-cookie".to_owned(), "oai-did=12345; Path=/; Secure".to_owned()),
                // 允许的 Cloudflare / __oailb / cf_chl_* Cookie（对齐官方严格区分大小写；前缀匹配 cf_chl_，后缀大小写独立共存）
                ("set-cookie".to_owned(), "cf_chl_rc_m=UPPER; Path=/; Secure".to_owned()),
                ("set-cookie".to_owned(), "cf_chl_RC_M=LOWER; Path=/; Secure".to_owned()),
                ("set-cookie".to_owned(), "CF_CHL_rc_m=REJECTED; Path=/; Secure".to_owned()),
                ("set-cookie".to_owned(), "__oailb=lb1; Domain=.chatgpt.com; Path=/; Secure".to_owned()),
            ],
        );
        let hdr = jar.cookie_header_for(&url).unwrap();
        assert!(!hdr.contains("__cf_bm=evil"), "非法 Domain 不得降级为 host-only");
        assert!(!hdr.contains("__cflb=tld"), "单标签公共后缀 Domain 必须拒绝");
        assert!(!hdr.contains("_cfuvid=empty"), "空 Domain 必须拒绝");
        assert!(!hdr.contains("session-token"), "非 CF 会话 Cookie 必须拒绝");
        assert!(!hdr.contains("oai-did"), "oai-did 必须拒绝");
        assert!(hdr.contains("cf_chl_rc_m=UPPER"));
        assert!(hdr.contains("cf_chl_RC_M=LOWER"));
        assert!(!hdr.contains("CF_CHL_rc_m=REJECTED"), "大写前缀 CF_CHL_ 按官方严格匹配必须拒绝");
        assert!(hdr.contains("__oailb=lb1"));

        // auth.openai.com、第三方域名与明文 http://chatgpt.com / ws://chatgpt.com 严禁存取任何 Cookie
        let auth_url = Url::parse("https://auth.openai.com/oauth/token").unwrap();
        jar.store_from_headers(
            &auth_url,
            &[
                ("set-cookie".to_owned(), "__cf_bm=auth_cf; Path=/; Secure".to_owned()),
                ("set-cookie".to_owned(), "oai-did=auth_did; Path=/; Secure".to_owned()),
            ],
        );
        assert!(
            jar.cookie_header_for(&auth_url).is_none(),
            "auth.openai.com 严禁存储或发送 Cookie"
        );
        let insecure_chatgpt = Url::parse("http://chatgpt.com/backend-api/codex/responses").unwrap();
        jar.store_from_headers(
            &insecure_chatgpt,
            &[("set-cookie".to_owned(), "__cf_bm=http_cf; Path=/".to_owned())],
        );
        assert!(
            jar.cookie_header_for(&insecure_chatgpt).is_none(),
            "明文 http://chatgpt.com 严禁读写 Cookie"
        );
        let third_party = Url::parse("https://app.example.co.uk/api").unwrap();
        jar.store_from_headers(
            &third_party,
            &[("set-cookie".to_owned(), "__cf_bm=other; Path=/; Secure".to_owned())],
        );
        assert!(
            jar.cookie_header_for(&third_party).is_none(),
            "非 ChatGPT 域名严禁读写 Cookie"
        );

        // 明文回环 mock 源不得写入 Secure Cookie，也不得覆写既有 Secure Cookie
        let mut secure_jar = AccountCookieJar::default();
        let loopback_https = Url::parse("https://127.0.0.1/backend-api/wham/usage").unwrap();
        let loopback_http = Url::parse("http://127.0.0.1/backend-api/wham/usage").unwrap();
        let loopback_oauth = Url::parse("http://127.0.0.1/oauth/token").unwrap();
        secure_jar.store_from_headers(
            &loopback_https,
            &[("set-cookie".to_owned(), "__cf_bm=secure_val; Path=/; Secure".to_owned())],
        );
        secure_jar.store_from_headers(
            &loopback_http,
            &[
                ("set-cookie".to_owned(), "__cf_bm=cleartext_overwrite; Path=/".to_owned()),
                ("set-cookie".to_owned(), "_cfuvid=cleartext_sec; Path=/; Secure".to_owned()),
            ],
        );
        assert_eq!(
            secure_jar.cookie_header_for(&loopback_https).as_deref(),
            Some("__cf_bm=secure_val"),
            "明文响应不得覆写既有 Secure Cookie 或注入 Secure Cookie"
        );
        secure_jar.store_from_headers(
            &loopback_oauth,
            &[("set-cookie".to_owned(), "__cf_bm=oauth_no; Path=/".to_owned())],
        );
        assert!(
            secure_jar.cookie_header_for(&loopback_oauth).is_none(),
            "即便是回环 /oauth/token 也不得读写 Cookie"
        );

        // 畸形 Domain（尾随点、双前导点、空标签、非法连字符）必须整条拒绝，绝不静默清洗
        let mut malformed_jar = AccountCookieJar::default();
        malformed_jar.store_from_headers(
            &url,
            &[
                (
                    "set-cookie".to_owned(),
                    "__cf_bm=1; Domain=chatgpt.com.; Path=/; Secure".to_owned(),
                ),
                (
                    "set-cookie".to_owned(),
                    "__cflb=1; Domain=..chatgpt.com; Path=/; Secure".to_owned(),
                ),
                (
                    "set-cookie".to_owned(),
                    "_cfuvid=1; Domain=a..chatgpt.com; Path=/; Secure".to_owned(),
                ),
                (
                    "set-cookie".to_owned(),
                    "__oailb=1; Domain=-chatgpt.com; Path=/; Secure".to_owned(),
                ),
            ],
        );
        assert!(
            malformed_jar.cookie_header_for(&url).is_none(),
            "畸形 Domain 属性必须整条拒绝"
        );

        // 多级云/托管平台公共后缀必须拒绝
        let aws_url = Url::parse("https://bucket.s3.amazonaws.com/key").unwrap();
        malformed_jar.store_from_headers(
            &aws_url,
            &[
                (
                    "set-cookie".to_owned(),
                    "bad_s3=1; Domain=s3.amazonaws.com; Path=/; Secure".to_owned(),
                ),
                (
                    "set-cookie".to_owned(),
                    "bad_aws=1; Domain=amazonaws.com; Path=/; Secure".to_owned(),
                ),
            ],
        );
        assert!(malformed_jar.cookie_header_for(&aws_url).is_none());

        let reg_aws_url = Url::parse("https://bucket.s3.us-east-1.amazonaws.com/key").unwrap();
        malformed_jar.store_from_headers(
            &reg_aws_url,
            &[(
                "set-cookie".to_owned(),
                "bad_reg_s3=1; Domain=s3.us-east-1.amazonaws.com; Path=/; Secure".to_owned(),
            )],
        );
        assert!(malformed_jar.cookie_header_for(&reg_aws_url).is_none());

        let workers_url = Url::parse("https://my-app.workers.dev/").unwrap();
        malformed_jar.store_from_headers(
            &workers_url,
            &[(
                "set-cookie".to_owned(),
                "bad_workers=1; Domain=workers.dev; Path=/; Secure".to_owned(),
            )],
        );
        assert!(malformed_jar.cookie_header_for(&workers_url).is_none());

        // 官方 Mozilla PSL 多级公共后缀校验（单标签、workers.dev、k12.ca.us 判公共后缀，chatgpt.com 与 school.k12.ca.us 可注册）
        assert!(is_public_suffix_or_single_label("com"));
        assert!(is_public_suffix_or_single_label("co.uk"));
        assert!(is_public_suffix_or_single_label("workers.dev"));
        assert!(is_public_suffix_or_single_label("k12.ca.us"));
        assert!(!is_public_suffix_or_single_label("chatgpt.com"));
        assert!(!is_public_suffix_or_single_label("school.k12.ca.us"));
        // 第三方域名即便可注册，也绝不允许通过 AccountCookieJar 存取 Cookie
        let k12_url = Url::parse("https://portal.school.k12.ca.us/login").unwrap();
        malformed_jar.store_from_headers(
            &k12_url,
            &[(
                "set-cookie".to_owned(),
                "__cf_bm=1; Domain=.school.k12.ca.us; Path=/; Secure".to_owned(),
            )],
        );
        assert!(
            malformed_jar.cookie_header_for(&k12_url).is_none(),
            "非 ChatGPT 域名绝不允许读写 Cookie"
        );
    }

    #[test]
    fn reset_account_state_clears_cookies_even_when_proxy_unchanged() {
        let pool = AccountTransportPool::new();
        let cfg = TransportConfig {
            account_id: Some("acct-rebind".to_owned()),
            ..TransportConfig::default()
        };
        let state = pool.state_for("acct-rebind", &cfg).unwrap();
        let url = Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap();
        state.cookies.lock().store_from_headers(
            &url,
            &[("set-cookie".to_owned(), "__cf_bm=old_cred_cookie; Path=/; Secure".to_owned())],
        );
        assert_eq!(
            state.cookies.lock().cookie_header_for(&url).as_deref(),
            Some("__cf_bm=old_cred_cookie")
        );

        // 模拟同代理原地换绑新凭据：reset_account_state 必须立即清空旧 Cookie / TLS 状态
        pool.reset_account_state("acct-rebind");
        let fresh = pool.state_for("acct-rebind", &cfg).unwrap();
        assert!(
            fresh.cookies.lock().cookie_header_for(&url).is_none(),
            "原地换绑凭据后绝不能残留旧号 Cloudflare/LB Cookie"
        );
    }
}
