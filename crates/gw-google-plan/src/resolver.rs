//! 按账号出口代理的 `reqwest::Client` 解析与缓存。
//!
//! 保证同一账号的首次 OAuth 换码、后续 DPoP 刷新、推理请求全程走同一个出口代理 IP，
//! 且绝不跨账号复用 TCP/TLS/H2 连接池（包括回落 worker 级出口及批量 OAuth 换码场景）。

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gw_core::account::Account;
use gw_core::error::{RequestDelivery, UpstreamError, UpstreamErrorKind};
use parking_lot::{Mutex, RwLock};
use regex::Regex;

const MAX_PROXY_CACHE_ENTRIES: usize = 256;
const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Worker 级出口形态，用于在未配置单号代理时依然按 `account_id` 独立构建隔离连接池。
#[derive(Clone, PartialEq, Eq)]
pub enum WorkerEgress {
    /// 仅传入不透明 `base_client`（未声明底层代理/绑定 IP，用于向后兼容旧构造方）。
    OpaqueClient,
    /// 显式宿主机直连：为每个账号构建带 `.no_proxy()` 的独立连接池。
    Direct,
    /// 显式绑定本机源 IP：为每个账号构建带 `.no_proxy().local_address(ip)` 的独立连接池。
    LocalIp(IpAddr),
    /// 显式 worker 级代理 URL：为每个账号构建带独立代理连接池的 client。
    Proxy(String),
}

/// L3: 手写 `Debug` 隐藏 `WorkerEgress::Proxy` 中的明文凭据与 query token。
impl std::fmt::Debug for WorkerEgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OpaqueClient => f.write_str("OpaqueClient"),
            Self::Direct => f.write_str("Direct"),
            Self::LocalIp(ip) => f.debug_tuple("LocalIp").field(ip).finish(),
            Self::Proxy(url) => f.debug_tuple("Proxy").field(&redact_proxy_url(url)).finish(),
        }
    }
}

#[derive(Default)]
struct BoundedProxyCache {
    map: HashMap<(String, String), reqwest::Client>,
    /// LRU 序：队首为最久未使用（优先淘汰），队尾为最近使用。
    order: VecDeque<(String, String)>,
}

impl BoundedProxyCache {
    fn get(&mut self, key: &(String, String)) -> Option<reqwest::Client> {
        let client = self.map.get(key).cloned()?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            if pos + 1 < self.order.len() {
                if let Some(k) = self.order.remove(pos) {
                    self.order.push_back(k);
                }
            }
        }
        Some(client)
    }

    fn insert(&mut self, key: (String, String), client: reqwest::Client) -> reqwest::Client {
        if let Some(existing) = self.get(&key) {
            return existing;
        }
        while self.map.len() >= MAX_PROXY_CACHE_ENTRIES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, client.clone());
        client
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    #[cfg(test)]
    fn contains_key(&self, key: &(String, String)) -> bool {
        self.map.contains_key(key)
    }
}

pub struct EgressResolver {
    base_client: reqwest::Client,
    worker_egress: WorkerEgress,
    default_proxy: RwLock<Option<String>>,
    upstream_timeout_secs: AtomicU64,
    proxy_cache: Mutex<BoundedProxyCache>,
}

impl EgressResolver {
    /// 使用调用方提供的 `base_client`（应配置 `connect_timeout(15s)`、`no_proxy()` 与 `redirect::Policy::none()`）创建解析器。
    pub fn new(base_client: reqwest::Client, initial_default_proxy: Option<String>) -> Arc<Self> {
        Self::with_timeout(
            base_client,
            initial_default_proxy,
            gw_core::config::DEFAULT_UPSTREAM_TIMEOUT_SECS,
        )
    }

    /// 同 [`EgressResolver::new`]，并指定初始上游推理超时秒数。
    pub fn with_timeout(
        base_client: reqwest::Client,
        initial_default_proxy: Option<String>,
        upstream_timeout_secs: u64,
    ) -> Arc<Self> {
        Self::with_egress(
            base_client,
            WorkerEgress::OpaqueClient,
            initial_default_proxy,
            upstream_timeout_secs,
        )
    }

    /// 指定 worker 级出口形态创建解析器：当回落 worker 级出口（`Direct`/`LocalIp`/`Proxy`）时，
    /// 仍按 `account_id` 独立隔离连接池，绝不跨账号共享单一 `base_client`。
    pub fn with_egress(
        base_client: reqwest::Client,
        worker_egress: WorkerEgress,
        initial_default_proxy: Option<String>,
        upstream_timeout_secs: u64,
    ) -> Arc<Self> {
        let worker_egress = match worker_egress {
            WorkerEgress::Proxy(raw) => match normalize(Some(raw)) {
                Some(p) => WorkerEgress::Proxy(p),
                None => WorkerEgress::Direct,
            },
            other => other,
        };
        Arc::new(Self {
            base_client,
            worker_egress,
            default_proxy: RwLock::new(normalize(initial_default_proxy)),
            upstream_timeout_secs: AtomicU64::new(normalize_timeout(upstream_timeout_secs)),
            proxy_cache: Mutex::new(BoundedProxyCache::default()),
        })
    }

    pub fn upstream_timeout_secs(&self) -> u64 {
        self.upstream_timeout_secs.load(Ordering::Acquire)
    }

    /// 热更新上游推理超时秒数（由每次请求通过 `.timeout(...)` 下发，保持注入的 worker `base_client` / `EgressConfig` 不可变）。
    pub fn update_upstream_timeout_secs(&self, upstream_timeout_secs: u64) {
        let normalized = normalize_timeout(upstream_timeout_secs);
        self.upstream_timeout_secs
            .store(normalized, Ordering::Release);
    }

    /// 按账号解析 HTTP client：`account.extra["proxy"]` → `default_proxy` → `worker_egress` → `base_client`。
    /// 按 `(account_id, egress_key)` 隔离连接池，防止不同账号复用同一条 HTTP/2 / TLS 连接。
    /// 显式代理构建失败时 fail-closed 返回 `Err`，绝不回退宿主机直连 IP。
    pub fn client_for(&self, account: &Account) -> Result<reqwest::Client, UpstreamError> {
        self.resolve_client(Some(&account.account_id), account.extra_str("proxy"))
    }

    /// 构造一次性、不入缓存的 HTTP client（专供 `oauth_exchange` 批量上号/续签使用），
    /// 彻底杜绝多个账号在 OAuth 换码时共享 `("", proxy_url)` 的 H2/TLS 连接池。
    pub fn one_shot_client_for_proxy(
        &self,
        explicit_proxy: Option<&str>,
    ) -> Result<reqwest::Client, UpstreamError> {
        let proxy_url = explicit_proxy
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| self.default_proxy.read().clone())
            .or_else(|| match &self.worker_egress {
                WorkerEgress::Proxy(url) => Some(url.clone()),
                _ => None,
            });

        match proxy_url {
            Some(url) => self.build_proxy_client_checked(&url),
            None => match &self.worker_egress {
                WorkerEgress::Direct => build_direct_client().map_err(|e| {
                    UpstreamError::new(
                        UpstreamErrorKind::Other,
                        format!("google-plan 构建直连一次性 client 失败: {}", scrub_error_message(&e.to_string(), &[])),
                    )
                    .with_delivery(RequestDelivery::NotSubmitted)
                }),
                WorkerEgress::LocalIp(ip) => build_local_ip_client(*ip).map_err(|e| {
                    UpstreamError::new(
                        UpstreamErrorKind::Other,
                        format!("google-plan 构建源 IP 一次性 client 失败: {}", scrub_error_message(&e.to_string(), &[])),
                    )
                    .with_delivery(RequestDelivery::NotSubmitted)
                }),
                WorkerEgress::Proxy(_) => unreachable!("handled above"),
                WorkerEgress::OpaqueClient => Ok(self.base_client.clone()),
            },
        }
    }

    /// 按显式 `proxy` 字符串解析 HTTP client（兼容入口；`oauth_exchange` 应优先使用 [`Self::one_shot_client_for_proxy`]）。
    /// 显式代理或默认代理构建失败时 fail-closed 返回 `Err`，绝不回退 `base_client`。
    pub fn client_for_proxy(
        &self,
        explicit_proxy: Option<&str>,
    ) -> Result<reqwest::Client, UpstreamError> {
        self.one_shot_client_for_proxy(explicit_proxy)
    }

    fn resolve_client(
        &self,
        account_id: Option<&str>,
        explicit_proxy: Option<&str>,
    ) -> Result<reqwest::Client, UpstreamError> {
        let proxy_url = explicit_proxy
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| self.default_proxy.read().clone())
            .or_else(|| match &self.worker_egress {
                WorkerEgress::Proxy(url) => Some(url.clone()),
                _ => None,
            });

        if let Some(url) = proxy_url {
            return match account_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(aid) => self.cached_proxy_client(aid, &url),
                None => self.build_proxy_client_checked(&url),
            };
        }

        let aid = account_id.map(str::trim).filter(|s| !s.is_empty());
        match (&self.worker_egress, aid) {
            (WorkerEgress::Direct, Some(aid)) => {
                let cache_key = (aid.to_string(), "__direct__".to_string());
                if let Some(c) = self.proxy_cache.lock().get(&cache_key) {
                    return Ok(c);
                }
                let built = build_direct_client().map_err(|e| {
                    UpstreamError::new(
                        UpstreamErrorKind::Other,
                        format!(
                            "google-plan 构建账号隔离直连 client 失败: {}",
                            scrub_error_message(&e.to_string(), &[])
                        ),
                    )
                    .with_delivery(RequestDelivery::NotSubmitted)
                })?;
                Ok(self.proxy_cache.lock().insert(cache_key, built))
            }
            (WorkerEgress::LocalIp(ip), Some(aid)) => {
                let cache_key = (aid.to_string(), format!("__local_ip:{ip}"));
                if let Some(c) = self.proxy_cache.lock().get(&cache_key) {
                    return Ok(c);
                }
                let built = build_local_ip_client(*ip).map_err(|e| {
                    UpstreamError::new(
                        UpstreamErrorKind::Other,
                        format!(
                            "google-plan 构建账号隔离源 IP client 失败: {}",
                            scrub_error_message(&e.to_string(), &[])
                        ),
                    )
                    .with_delivery(RequestDelivery::NotSubmitted)
                })?;
                Ok(self.proxy_cache.lock().insert(cache_key, built))
            }
            (WorkerEgress::Direct, None) => build_direct_client().map_err(|e| {
                UpstreamError::new(
                    UpstreamErrorKind::Other,
                    format!(
                        "google-plan 构建直连 client 失败: {}",
                        scrub_error_message(&e.to_string(), &[])
                    ),
                )
                .with_delivery(RequestDelivery::NotSubmitted)
            }),
            (WorkerEgress::LocalIp(ip), None) => build_local_ip_client(*ip).map_err(|e| {
                UpstreamError::new(
                    UpstreamErrorKind::Other,
                    format!(
                        "google-plan 构建源 IP client 失败: {}",
                        scrub_error_message(&e.to_string(), &[])
                    ),
                )
                .with_delivery(RequestDelivery::NotSubmitted)
            }),
            (WorkerEgress::Proxy(_), _) => unreachable!("handled above"),
            (WorkerEgress::OpaqueClient, _) => Ok(self.base_client.clone()),
        }
    }

    /// 热更新默认代理：校验合法性（scheme 白名单 + host + reqwest 校验），非法时拒绝并保留旧值。
    pub fn update_default_proxy(&self, proxy: Option<String>) -> Result<(), String> {
        let normalized = normalize(proxy);
        if let Some(ref p) = normalized {
            let norm_url = normalize_proxy_url(p);
            validate_proxy_url(&norm_url)?;
        }
        *self.default_proxy.write() = normalized;
        Ok(())
    }

    fn build_proxy_client_checked(&self, url: &str) -> Result<reqwest::Client, UpstreamError> {
        let normalized_url = normalize_proxy_url(url);
        build_proxy_client(&normalized_url).map_err(|e| {
            let safe_url = redact_proxy_url(&normalized_url);
            let safe_err = scrub_error_message(&e.to_string(), &[url, &normalized_url]);
            tracing::warn!(
                url = %safe_url,
                error = %safe_err,
                "google-plan 构建代理 client 失败，fail-closed 拒绝回退 base 出口"
            );
            UpstreamError::new(
                UpstreamErrorKind::Other,
                format!("google-plan 构建代理 client 失败 ({safe_url}): {safe_err}"),
            )
            .with_delivery(RequestDelivery::NotSubmitted)
        })
    }

    fn cached_proxy_client(
        &self,
        account_id: &str,
        url: &str,
    ) -> Result<reqwest::Client, UpstreamError> {
        let normalized_url = normalize_proxy_url(url);
        let cache_key = (account_id.to_string(), normalized_url.clone());
        if let Some(c) = self.proxy_cache.lock().get(&cache_key) {
            return Ok(c);
        }
        let built = self.build_proxy_client_checked(&normalized_url)?;
        let mut cache = self.proxy_cache.lock();
        Ok(cache.insert(cache_key, built))
    }
}

/// 将 `socks5://` 规范化为 `socks5h://`（由代理端解析远端 DNS，避免宿主机本地 DNS 泄露）。
pub(crate) fn normalize_proxy_url(url: &str) -> String {
    let trimmed = url.trim();
    if let Some(rest) = trimmed
        .get(..9)
        .filter(|prefix| prefix.eq_ignore_ascii_case("socks5://"))
        .map(|_| &trimmed[9..])
    {
        let normalized = format!("socks5h://{rest}");
        tracing::debug!(
            proxy = %redact_proxy_url(&normalized),
            "google-plan 将 socks5:// 规范化为 socks5h:// 以避免本地 DNS 泄露"
        );
        normalized
    } else {
        trimmed.to_string()
    }
}

/// 校验代理 URL 格式（严格 scheme 白名单 `http`/`https`/`socks5`/`socks5h` + 非空 host + `reqwest::Proxy::all`）。
/// 返回的错误文案经过凭据脱敏，绝不回显代理密码或令牌。
pub fn validate_proxy_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| format!("代理 URL 解析失败: {}", scrub_error_message(&e.to_string(), &[trimmed])))?;
    match parsed.scheme().to_ascii_lowercase().as_str() {
        "http" | "https" | "socks5" | "socks5h" => {}
        other => {
            return Err(format!(
                "不支持的代理协议 '{other}'（仅允许 http / https / socks5 / socks5h）"
            ));
        }
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("代理 URL 缺少主机名".to_string());
    }
    let normalized = normalize_proxy_url(trimmed);
    reqwest::Proxy::all(&normalized).map_err(|e| {
        format!(
            "代理配置无效: {}",
            scrub_error_message(&e.to_string(), &[trimmed, &normalized])
        )
    })?;
    Ok(())
}

fn redact_query_string(q: &str) -> String {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, _)) if !k.is_empty() => format!("{k}=***"),
            _ => "***".to_string(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// 脱敏代理 URL 中的全部凭据（L3 统一对裸 query token 与 `key=val` 一视同仁）：
/// - `user:pass@host` → `user:***@host`
/// - 无冒号单令牌 `token@host` → `***@host`
/// - query 参数 `?auth=secret&k=v` → `?auth=***&k=***`，裸令牌 `?opaqueTicket` → `?***`（并剥除 fragment）
pub fn redact_proxy_url(raw: &str) -> String {
    match reqwest::Url::parse(raw) {
        Ok(mut u) => {
            if u.password().is_some() {
                let _ = u.set_password(Some("***"));
            } else if !u.username().is_empty() {
                // 单令牌无冒号形态（如 socks5://<token>@host）同样必须脱敏
                let _ = u.set_username("***");
            }
            if let Some(q) = u.query().map(str::to_string) {
                let redacted = redact_query_string(&q);
                if redacted.is_empty() {
                    u.set_query(None);
                } else {
                    u.set_query(Some(&redacted));
                }
            }
            if u.fragment().is_some() {
                u.set_fragment(None);
            }
            u.to_string()
        }
        Err(_) => redact_malformed_proxy_url(raw),
    }
}

fn redact_malformed_proxy_url(raw: &str) -> String {
    // 先剥离 fragment 并脱敏 query
    let without_frag = raw.split('#').next().unwrap_or(raw);
    let (base, query_suffix) = match without_frag.split_once('?') {
        Some((b, q)) => {
            let redacted_q = redact_query_string(q);
            let suffix = if redacted_q.is_empty() {
                String::new()
            } else {
                format!("?{redacted_q}")
            };
            (b, suffix)
        }
        None => (without_frag, String::new()),
    };

    let mask_creds = |creds: &str| -> String {
        match creds.split_once(':') {
            Some((u, _)) => format!("{u}:***"),
            None => "***".to_string(),
        }
    };

    if let Some((prefix, rest)) = base.split_once("://") {
        if let Some((creds, host)) = rest.rsplit_once('@') {
            return format!("{prefix}://{}@{host}{query_suffix}", mask_creds(creds));
        }
    }
    if let Some((creds, host)) = base.rsplit_once('@') {
        return format!("{}@{host}{query_suffix}", mask_creds(creds));
    }
    format!("{base}{query_suffix}")
}

/// 对任意底层错误文案做二次脱敏，防止 `reqwest`/`url` 错误体回显原始代理 URL、userinfo 或 query 凭据。
pub(crate) fn scrub_error_message(raw_err: &str, sensitive_urls: &[&str]) -> String {
    let mut out = raw_err.to_string();
    for &raw_url in sensitive_urls {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() {
            continue;
        }
        let safe = redact_proxy_url(trimmed);
        out = out.replace(trimmed, &safe);
        // 额外清扫可能被错误体单独截取的 userinfo / query 片段
        if let Some((_, rest)) = trimmed.split_once("://") {
            let no_frag = rest.split('#').next().unwrap_or(rest);
            let (before_q, q_opt) = match no_frag.split_once('?') {
                Some((b, q)) => (b, Some(q)),
                None => (no_frag, None),
            };
            if let Some((creds, _)) = before_q.rsplit_once('@') {
                if let Some((_, pw)) = creds.split_once(':') {
                    if !pw.is_empty() {
                        out = out.replace(pw, "***");
                    }
                } else if !creds.is_empty() {
                    out = out.replace(creds, "***");
                }
            }
            if let Some(q) = q_opt {
                for pair in q.split('&') {
                    if let Some((_, val)) = pair.split_once('=') {
                        if !val.is_empty() {
                            out = out.replace(val, "***");
                        }
                    }
                }
            }
        }
    }
    // 通用扫一遍错误文本中内嵌的 URL
    static URL_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = URL_RE.get_or_init(|| Regex::new(r"[a-zA-Z][a-zA-Z0-9+.-]*://[^\s)\]'`]+").unwrap());
    re.replace_all(&out, |caps: &regex::Captures<'_>| {
        redact_proxy_url(&caps[0])
    })
    .into_owned()
}

fn normalize(proxy: Option<String>) -> Option<String> {
    proxy.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn normalize_timeout(secs: u64) -> u64 {
    if secs == 0 {
        gw_core::config::DEFAULT_UPSTREAM_TIMEOUT_SECS
    } else {
        secs
    }
}

/// 构造直连 HTTP client：强制 `.no_proxy()` 防宿主机环境变量劫持、15s 连接超时并禁用 3xx 自动跳转，
/// 避免携带 Bearer / DPoP 凭据的请求在未配置账号代理时跟随重定向泄漏。
pub fn build_direct_client() -> anyhow::Result<reqwest::Client> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(PROXY_CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(60))
        .build()?;
    Ok(client)
}

fn build_local_ip_client(ip: IpAddr) -> anyhow::Result<reqwest::Client> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .local_address(ip)
        .connect_timeout(PROXY_CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(60))
        .build()?;
    Ok(client)
}

fn build_proxy_client(url: &str) -> anyhow::Result<reqwest::Client> {
    let normalized = normalize_proxy_url(url);
    validate_proxy_url(&normalized).map_err(|e| anyhow::anyhow!("{e}"))?;
    let proxy = reqwest::Proxy::all(&normalized)
        .map_err(|e| anyhow::anyhow!("{}", scrub_error_message(&e.to_string(), &[url, &normalized])))?;
    let client = reqwest::Client::builder()
        .connect_timeout(PROXY_CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(60))
        .proxy(proxy)
        .build()
        .map_err(|e| anyhow::anyhow!("{}", scrub_error_message(&e.to_string(), &[url, &normalized])))?;
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn account_with_id_and_proxy(account_id: &str, proxy: Option<&str>) -> Account {
        let mut extra = BTreeMap::new();
        if let Some(p) = proxy {
            extra.insert("proxy".into(), serde_json::json!(p));
        }
        Account {
            account_id: account_id.into(),
            provider: "google-plan".into(),
            max_concurrency: 2,
            disabled: false,
            created_at: 0,
            extra,
        }
    }

    fn account_with_proxy(proxy: Option<&str>) -> Account {
        account_with_id_and_proxy("gp-1", proxy)
    }

    #[test]
    fn redact_proxy_url_masks_password_token_only_userinfo_and_query_creds() {
        assert_eq!(
            redact_proxy_url("http://alice:super_secret@127.0.0.1:8080"),
            "http://alice:***@127.0.0.1:8080/"
        );
        // Token-only userinfo without colon MUST be masked!
        let token_only = redact_proxy_url("socks5://tok_secret_999@127.0.0.1:1080");
        assert!(!token_only.contains("tok_secret_999"), "token-only userinfo leaked: {token_only}");
        assert!(token_only.contains("***@127.0.0.1:1080"));

        // Query credentials MUST be masked!
        let with_query = redact_proxy_url("http://127.0.0.1:8080?auth=my_api_secret&session=s1#frag");
        assert!(!with_query.contains("my_api_secret"), "query secret leaked: {with_query}");
        assert!(!with_query.contains("s1"), "query param leaked: {with_query}");
        assert!(!with_query.contains("frag"));

        // Malformed URLs with password, token-only userinfo, or query MUST be masked!
        assert_eq!(
            redact_proxy_url("socks5://user:p@ss@bad host:1080"),
            "socks5://user:***@bad host:1080"
        );
        let bad_token = redact_proxy_url("socks5://solo_token_xyz@bad host:1080?key=leak99");
        assert!(!bad_token.contains("solo_token_xyz"), "malformed token leaked: {bad_token}");
        assert!(!bad_token.contains("leak99"), "malformed query leaked: {bad_token}");
        assert_eq!(
            redact_proxy_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080/"
        );
    }

    #[test]
    fn validate_proxy_url_enforces_scheme_allowlist_and_redacts_errors() {
        assert!(validate_proxy_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_proxy_url("https://proxy.example.com:8443").is_ok());
        assert!(validate_proxy_url("socks5://127.0.0.1:1080").is_ok());
        assert!(validate_proxy_url("socks5h://127.0.0.1:1080").is_ok());

        for bad_scheme in [
            "ftp://127.0.0.1:21",
            "file:///etc/passwd",
            "socks4://127.0.0.1:1080",
            "gopher://127.0.0.1:70",
        ] {
            let err = validate_proxy_url(bad_scheme).expect_err("disallowed scheme must fail");
            assert!(err.contains("不支持的代理协议"), "unexpected err for {bad_scheme}: {err}");
        }

        let err_secret = validate_proxy_url("http://solo_secret_tok@bad host:8080?auth=qsecret")
            .expect_err("malformed proxy must fail");
        assert!(!err_secret.contains("solo_secret_tok"));
        assert!(!err_secret.contains("qsecret"));
    }

    #[test]
    fn invalid_proxy_fails_closed_and_redacts_password() {
        let r = EgressResolver::new(reqwest::Client::new(), None);
        let acc = account_with_proxy(Some("http://alice:my_secret_pw@"));
        let err = r.client_for(&acc).expect_err("invalid proxy must fail closed");
        assert_eq!(err.delivery, RequestDelivery::NotSubmitted);
        assert!(
            !err.message.contains("my_secret_pw"),
            "error must not leak password: {}",
            err.message
        );
        assert!(r.proxy_cache.lock().is_empty());

        let err2 = r
            .one_shot_client_for_proxy(Some("not-a-valid-proxy"))
            .expect_err("malformed proxy must fail closed");
        assert_eq!(err2.delivery, RequestDelivery::NotSubmitted);
    }

    #[test]
    fn valid_proxy_cached_default_proxy_validated_and_one_shot_uncached() {
        let r = EgressResolver::new(reqwest::Client::new(), Some("http://127.0.0.1:8080".into()));
        assert!(r.client_for(&account_with_proxy(None)).is_ok());
        assert_eq!(r.proxy_cache.lock().len(), 1);

        // Rejecting invalid hot default_proxy keeps previous valid default_proxy intact!
        assert!(r.update_default_proxy(Some("ftp://127.0.0.1:21".into())).is_err());
        assert!(r.update_default_proxy(Some("http://bad host".into())).is_err());
        assert_eq!(
            r.default_proxy.read().as_deref(),
            Some("http://127.0.0.1:8080")
        );

        // Clearing default proxy works cleanly.
        assert!(r.update_default_proxy(None).is_ok());
        assert!(r.client_for(&account_with_proxy(None)).is_ok());
        assert_eq!(r.proxy_cache.lock().len(), 1);

        // one_shot_client_for_proxy NEVER populates proxy_cache (eliminates ("", proxy) H2 pool sharing)
        assert!(r
            .one_shot_client_for_proxy(Some("http://127.0.0.1:9090"))
            .is_ok());
        assert!(r
            .one_shot_client_for_proxy(Some("http://127.0.0.1:9090"))
            .is_ok());
        assert_eq!(r.proxy_cache.lock().len(), 1);

        // Explicit account proxy caches cleanly.
        assert!(r
            .client_for(&account_with_proxy(Some("socks5://127.0.0.1:1080")))
            .is_ok());
        assert_eq!(r.proxy_cache.lock().len(), 2);
    }

    #[test]
    fn worker_egress_isolates_clients_per_account_and_cache_uses_lru_eviction() {
        // 1) WorkerEgress::Direct isolates clients per account_id
        let r_direct = EgressResolver::with_egress(
            reqwest::Client::new(),
            WorkerEgress::Direct,
            None,
            120,
        );
        assert!(r_direct.client_for(&account_with_id_and_proxy("acc-a", None)).is_ok());
        assert!(r_direct.client_for(&account_with_id_and_proxy("acc-b", None)).is_ok());
        assert_eq!(
            r_direct.proxy_cache.lock().len(),
            2,
            "direct worker egress must isolate clients per account"
        );

        // 2) WorkerEgress::Proxy isolates clients per account_id
        let r_wproxy = EgressResolver::with_egress(
            reqwest::Client::new(),
            WorkerEgress::Proxy("socks5://127.0.0.1:1080".into()),
            None,
            120,
        );
        assert!(r_wproxy.client_for(&account_with_id_and_proxy("acc-a", None)).is_ok());
        assert!(r_wproxy.client_for(&account_with_id_and_proxy("acc-b", None)).is_ok());
        {
            let cache = r_wproxy.proxy_cache.lock();
            assert_eq!(cache.len(), 2);
            assert!(cache.contains_key(&("acc-a".into(), "socks5h://127.0.0.1:1080".into())));
            assert!(cache.contains_key(&("acc-b".into(), "socks5h://127.0.0.1:1080".into())));
        }

        // 3) LRU eviction preserves recently accessed entry (acc-0) and evicts LRU (acc-1)
        let r_bound = EgressResolver::new(reqwest::Client::new(), Some("http://127.0.0.1:8080".into()));
        for i in 0..MAX_PROXY_CACHE_ENTRIES {
            let acc = account_with_id_and_proxy(&format!("acc-{i}"), None);
            assert!(r_bound.client_for(&acc).is_ok());
        }
        // Touch acc-0 to make it MRU
        assert!(r_bound.client_for(&account_with_id_and_proxy("acc-0", None)).is_ok());
        // Insert one more entry -> acc-1 (LRU) must be evicted, acc-0 must survive!
        assert!(r_bound
            .client_for(&account_with_id_and_proxy("acc-new", None))
            .is_ok());
        let cache = r_bound.proxy_cache.lock();
        assert_eq!(cache.len(), MAX_PROXY_CACHE_ENTRIES);
        assert!(
            cache.contains_key(&("acc-0".into(), "http://127.0.0.1:8080".into())),
            "MRU entry acc-0 must survive LRU eviction"
        );
        assert!(
            !cache.contains_key(&("acc-1".into(), "http://127.0.0.1:8080".into())),
            "LRU entry acc-1 must be evicted first"
        );
        assert!(cache.contains_key(&("acc-new".into(), "http://127.0.0.1:8080".into())));
    }

    #[test]
    fn per_account_proxy_pool_isolation_socks5h_normalization_and_timeout_update() {
        let r_default = EgressResolver::with_timeout(reqwest::Client::new(), None, 0);
        assert_eq!(
            r_default.upstream_timeout_secs(),
            gw_core::config::DEFAULT_UPSTREAM_TIMEOUT_SECS
        );

        let r = EgressResolver::with_timeout(
            reqwest::Client::new(),
            Some("http://127.0.0.1:8080".into()),
            120,
        );
        assert_eq!(r.upstream_timeout_secs(), 120);

        let acc_a = account_with_id_and_proxy("acc-a", None);
        let acc_b = account_with_id_and_proxy("acc-b", None);
        assert!(r.client_for(&acc_a).is_ok());
        assert!(r.client_for(&acc_b).is_ok());
        assert_eq!(r.proxy_cache.lock().len(), 2);

        r.update_upstream_timeout_secs(300);
        assert_eq!(r.upstream_timeout_secs(), 300);
        assert!(r.client_for(&acc_a).is_ok());
        assert_eq!(r.proxy_cache.lock().len(), 2);

        assert_eq!(
            normalize_proxy_url("socks5://user:pw@127.0.0.1:1080"),
            "socks5h://user:pw@127.0.0.1:1080"
        );
        assert_eq!(
            normalize_proxy_url("SOCKS5://127.0.0.1:1080"),
            "socks5h://127.0.0.1:1080"
        );
        assert_eq!(
            normalize_proxy_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080"
        );
        assert!(r
            .client_for(&account_with_id_and_proxy("acc-s5", Some("socks5://127.0.0.1:1080")))
            .is_ok());
        assert!(r
            .client_for(&account_with_id_and_proxy("acc-s5", Some("socks5h://127.0.0.1:1080")))
            .is_ok());
        assert_eq!(r.proxy_cache.lock().len(), 3);
        assert!(r
            .proxy_cache
            .lock()
            .contains_key(&("acc-s5".into(), "socks5h://127.0.0.1:1080".into())));
    }

    #[tokio::test]
    async fn base_client_preserved_across_timeout_update_and_proxy_disables_redirects() {
        use axum::http::HeaderMap;
        use axum::routing::get;
        use axum::Router;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let app = Router::new()
            .route(
                "/echo-hdr",
                get(|headers: HeaderMap| async move {
                    headers
                        .get("x-worker-egress")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("missing")
                        .to_string()
                }),
            )
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    "ok"
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut default_headers = reqwest::header::HeaderMap::new();
        default_headers.insert(
            "x-worker-egress",
            reqwest::header::HeaderValue::from_static("preserved"),
        );
        let base = reqwest::Client::builder()
            .no_proxy()
            .default_headers(default_headers)
            .build()
            .unwrap();
        let r = EgressResolver::new(base, None);
        r.update_upstream_timeout_secs(1);
        assert_eq!(r.upstream_timeout_secs(), 1);

        let direct = r.client_for_proxy(None).expect("direct client");
        let hdr_body = direct
            .get(format!("http://{addr}/echo-hdr"))
            .send()
            .await
            .expect("echo ok")
            .text()
            .await
            .unwrap();
        assert_eq!(
            hdr_body, "preserved",
            "update_upstream_timeout_secs must preserve injected worker base_client"
        );

        let err = direct
            .get(format!("http://{addr}/slow"))
            .timeout(Duration::from_secs(r.upstream_timeout_secs()))
            .send()
            .await
            .expect_err("per-request 1s timeout must abort 3s slow response");
        assert!(err.is_timeout(), "expected timeout error, got: {err}");

        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = proxy_listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/should-not-follow\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await;
            }
        });
        let proxied = build_proxy_client(&format!("http://{proxy_addr}")).expect("proxy client");
        let resp = proxied
            .get("http://example.invalid/test")
            .send()
            .await
            .expect("302 response must be returned without following redirect");
        assert_eq!(resp.status().as_u16(), 302);
    }

    #[tokio::test]
    async fn build_direct_client_disables_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/should-not-follow\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await;
            }
        });

        let direct = build_direct_client().expect("direct client");
        let resp = direct
            .get(format!("http://{addr}/redirect"))
            .send()
            .await
            .expect("302 response must be returned without following redirect");
        assert_eq!(resp.status().as_u16(), 302);
    }

    #[test]
    fn redact_bare_query_tokens_and_worker_egress_debug() {
        let bare = redact_proxy_url("http://1.2.3.4:8080?opaqueTicket");
        assert!(!bare.contains("opaqueTicket"), "bare query token leaked: {bare}");
        assert!(bare.ends_with("?***"), "expected ?*** suffix: {bare}");

        let mixed = redact_proxy_url("socks5://host:1080?auth=mysecret&opaqueTicket&k=v#frag");
        assert!(!mixed.contains("mysecret"));
        assert!(!mixed.contains("opaqueTicket"));
        assert_eq!(mixed, "socks5://host:1080?auth=***&***&k=***");

        let dbg = format!(
            "{:?}",
            WorkerEgress::Proxy("http://u:super_secret@1.2.3.4:8080?opaqueTok".into())
        );
        assert!(!dbg.contains("super_secret"), "WorkerEgress Debug leaked password: {dbg}");
        assert!(!dbg.contains("opaqueTok"), "WorkerEgress Debug leaked query token: {dbg}");
    }
}
