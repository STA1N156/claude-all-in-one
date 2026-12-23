//! 纯 Rust Bun 1.4.4 HTTP/1.1 传输层与按账号严格隔离连接池。
//!
//! 审计加固要点（C1 / C5 / H1 / M2 / M6 / L2）：
//! - 精确混合大小写 HTTP/1.1 请求写入，禁止 `\0`/空白头名，强制按实际 `body.len()` 写 `Content-Length`，零 Cookie；
//! - 严格 RFC 9112 响应解析：拒绝 CL+TE 走私与重复 TE、拒绝非纯数字 CL/非纯十六进制 chunk size、拒绝头名空白、
//!   禁止覆写 `Connection: close`、仅跳过非 101 的 `1xx`（上限 4 次）、聚合全部 `Content-Encoding` 头 fail-closed；
//! - `Arc<ClientConfig>` 独立缓存于锁外构建，绝不在 `AccountTransportPool` 全局锁内做磁盘/证书 I/O；
//! - 权威同步在锁内生成单调 `pool_revision`，数据面严格校验 `config.proxy_url == slot.effective_proxy` 绝不覆写；
//! - 严格区分提交前错误（`NotSubmitted`）与提交后错误（`RequestWritten`），`GET` 仅对旧连接瞬断重试一次。

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use bytes::{Buf, Bytes};
use futures::Stream;
use parking_lot::{Mutex, RwLock};
use rustls_aws::pki_types::ServerName;
use rustls_aws::{ClientConfig, RootCertStore};
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::timeout;
use tokio_rustls_aws::TlsConnector;
use url::Url;

use crate::compression::BodyDecoder;
use crate::identity::ACCEPT_ENCODING_BUN;
use crate::tls::{build_bun144_tls_config, build_bun144_tls_config_with_roots};

pub const POOL_IDLE_TTL: Duration = Duration::from_secs(20);
pub const MAX_IDLE_H1_PER_ORIGIN: usize = 4;
const MAX_HTTP_HEAD_BYTES: usize = 64 * 1024;
const MAX_HTTP_HEADERS: usize = 256;
const MAX_BUFFERED_BODY_BYTES: usize = 32 * 1024 * 1024;
const STREAM_READ_BUF_BYTES: usize = 16 * 1024;
const MAX_INTERIM_1XX_RESPONSES: usize = 4;

pub type HttpBodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, TransportError>> + Send>>;

pub(crate) trait AsyncIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T> AsyncIo for T where T: AsyncRead + AsyncWrite + Send + Unpin {}

pub(crate) struct PrefixedIo {
    prefix: Bytes,
    inner: Box<dyn AsyncIo>,
}

impl PrefixedIo {
    pub(crate) fn wrap(prefix: Vec<u8>, inner: Box<dyn AsyncIo>) -> Box<dyn AsyncIo> {
        if prefix.is_empty() {
            inner
        } else {
            Box::new(Self {
                prefix: Bytes::from(prefix),
                inner,
            })
        }
    }
}

impl AsyncRead for PrefixedIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.prefix.is_empty() {
            let take = self.prefix.len().min(buf.remaining());
            buf.put_slice(&self.prefix[..take]);
            self.prefix.advance(take);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut *self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PrefixedIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

#[derive(Clone)]
pub struct TransportConfig {
    pub proxy_url: Option<String>,
    pub local_ip: Option<IpAddr>,
    pub ca_certificate: Option<PathBuf>,
    pub tls_roots_override: Option<RootCertStore>,
    pub connect_timeout: Duration,
    pub ttfb_timeout: Duration,
    pub body_read_timeout: Duration,
    pub idle_timeout: Duration,
    pub account_id: Option<String>,
    pub pool: Option<Arc<AccountTransportPool>>,
    pub proxy_generation: Option<u64>,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            proxy_url: None,
            local_ip: None,
            ca_certificate: None,
            tls_roots_override: None,
            connect_timeout: Duration::from_secs(15),
            ttfb_timeout: Duration::from_secs(120),
            body_read_timeout: Duration::from_secs(60),
            idle_timeout: Duration::from_secs(300),
            account_id: None,
            pool: None,
            proxy_generation: None,
        }
    }
}

impl std::fmt::Debug for TransportConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let proxy_redacted = self.proxy_url.as_deref().map(redact_proxy_url);
        f.debug_struct("TransportConfig")
            .field("proxy_url", &proxy_redacted)
            .field("local_ip", &self.local_ip)
            .field("connect_timeout", &self.connect_timeout)
            .field("ttfb_timeout", &self.ttfb_timeout)
            .field("account_id", &self.account_id)
            .field("proxy_generation", &self.proxy_generation)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("建立连接超时")]
    ConnectTimeout,
    #[error("连接或响应等待超时")]
    Timeout,
    #[error("网络 I/O：{0}")]
    Io(#[from] io::Error),
    #[error("URL 或代理配置无效：{0}")]
    Url(String),
    #[error("TLS 配置或握手失败：{0}")]
    Tls(String),
    #[error("代理隧道握手失败：{0}")]
    Proxy(String),
    #[error("账号代理已变更或已退役：{0}")]
    StaleProxy(String),
    #[error("HTTP 传输协议错误：{0}")]
    Protocol(String),
    #[error("正式请求已写出：{0}")]
    RequestWritten(Box<TransportError>),
}

impl TransportError {
    /// 除显式 `RequestWritten(_)` 与提交后 `Timeout` 外，其余建连/代理/TLS/权威代际错误均发生在首字节写出之前（`NotSubmitted`）。
    pub fn is_pre_submit(&self) -> bool {
        !matches!(self, Self::RequestWritten(_) | Self::Timeout)
    }

    /// 仅当错误为复用旧 keep-alive 连接时的底层瞬断/提前关闭（非超时、非超大响应头）时返回 `true`。
    pub(crate) fn is_stale_keepalive_retryable(&self) -> bool {
        match self {
            Self::RequestWritten(inner) => match inner.as_ref() {
                Self::Io(_) => true,
                Self::Protocol(msg) => msg.contains("返回响应头前关闭连接"),
                _ => false,
            },
            _ => false,
        }
    }
}

pub fn redact_proxy_url(raw: &str) -> String {
    let Ok(url) = Url::parse(raw.trim()) else {
        return "<invalid-proxy-url>".to_owned();
    };
    let host = url.host_str().unwrap_or("<no-host>");
    let auth = if !url.username().is_empty() || url.password().is_some() {
        "***@"
    } else {
        ""
    };
    match url.port() {
        Some(port) => format!("{}://{auth}{host}:{port}", url.scheme()),
        None => format!("{}://{auth}{host}", url.scheme()),
    }
}

pub fn validate_proxy_url(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    let url = Url::parse(trimmed).map_err(|_| "代理 URL 格式无效".to_owned())?;
    let scheme = url.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "socks5" | "socks5h") {
        return Err(format!("不支持的代理协议: {scheme}"));
    }
    if url.host_str().filter(|h| !h.is_empty()).is_none() {
        return Err("代理 URL 缺少主机名".to_owned());
    }
    if url.port_or_known_default().is_none() && url.port().is_none() {
        return Err("代理 URL 缺少端口".to_owned());
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Destination {
    pub(crate) scheme: String,
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl Destination {
    pub(crate) fn from_url(url: &Url) -> Result<Self, TransportError> {
        let raw_host = url
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| TransportError::Url("目标缺少主机名".to_owned()))?;
        let host = raw_host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(raw_host)
            .to_owned();
        let scheme = url.scheme().to_ascii_lowercase();
        let port = url
            .port()
            .or(match scheme.as_str() {
                "http" => Some(80),
                "https" => Some(443),
                "socks5" | "socks5h" => Some(1080),
                _ => None,
            })
            .ok_or_else(|| TransportError::Url(format!("未知协议默认端口: {scheme}")))?;
        Ok(Self { scheme, host, port })
    }

    pub(crate) fn connect_authority(&self) -> String {
        format!("{}:{}", self.formatted_host(), self.port)
    }

    pub(crate) fn host_header(&self) -> String {
        if matches!(
            (self.scheme.as_str(), self.port),
            ("https", 443) | ("http", 80)
        ) {
            self.formatted_host()
        } else {
            self.connect_authority()
        }
    }

    fn formatted_host(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProxyKind {
    HttpConnect,
    HttpsConnect,
    Socks5h,
}

#[derive(Clone)]
struct ProxyEndpoint {
    kind: ProxyKind,
    destination: Destination,
    username: Option<String>,
    password: Option<String>,
}

impl ProxyEndpoint {
    fn from_config(config: &TransportConfig) -> Result<Option<Self>, TransportError> {
        let Some(raw) = config
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let url =
            Url::parse(raw).map_err(|_| TransportError::Url("代理 URL 格式无效".to_owned()))?;
        let kind = match url.scheme().to_ascii_lowercase().as_str() {
            "http" => ProxyKind::HttpConnect,
            "https" => ProxyKind::HttpsConnect,
            "socks5" | "socks5h" => ProxyKind::Socks5h,
            other => {
                return Err(TransportError::Url(format!(
                    "不支持的代理协议: {other}"
                )))
            }
        };
        let destination = Destination::from_url(&url)?;
        let has_creds = !url.username().is_empty() || url.password().is_some();
        let (username, password) = if has_creds {
            (
                Some(percent_decode(url.username())),
                Some(percent_decode(url.password().unwrap_or(""))),
            )
        } else {
            (None, None)
        };
        Ok(Some(Self {
            kind,
            destination,
            username,
            password,
        }))
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

type OriginKey = (String, String, u16);

struct IdleConn {
    io: Box<dyn AsyncIo>,
    returned_at: Instant,
}

#[derive(Default)]
struct AccountOriginPool {
    origins: Mutex<HashMap<OriginKey, Vec<IdleConn>>>,
}

impl AccountOriginPool {
    fn pop_healthy(&self, origin: &OriginKey) -> Option<Box<dyn AsyncIo>> {
        let mut guard = self.origins.lock();
        let list = guard.get_mut(origin)?;
        while let Some(mut cand) = list.pop() {
            if cand.returned_at.elapsed() >= POOL_IDLE_TTL {
                continue;
            }
            if is_idle_socket_quiet(&mut *cand.io) {
                return Some(cand.io);
            }
        }
        None
    }

    fn push(&self, origin: OriginKey, io: Box<dyn AsyncIo>) {
        let mut guard = self.origins.lock();
        let list = guard.entry(origin).or_default();
        list.retain(|c| c.returned_at.elapsed() < POOL_IDLE_TTL);
        if list.len() < MAX_IDLE_H1_PER_ORIGIN {
            list.push(IdleConn {
                io,
                returned_at: Instant::now(),
            });
        }
    }

    fn sweep(&self, ttl: Duration) -> usize {
        let mut guard = self.origins.lock();
        let mut evicted = 0usize;
        guard.retain(|_, list| {
            let before = list.len();
            list.retain(|c| c.returned_at.elapsed() < ttl);
            evicted += before - list.len();
            !list.is_empty()
        });
        evicted
    }
}

fn is_idle_socket_quiet(io: &mut dyn AsyncIo) -> bool {
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut probe = [0u8; 1];
    let mut rb = ReadBuf::new(&mut probe);
    matches!(Pin::new(io).poll_read(&mut cx, &mut rb), Poll::Pending)
}

fn noop_waker() -> Waker {
    unsafe fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    unsafe fn wake(_: *const ()) {}
    unsafe fn wake_by_ref(_: *const ()) {}
    unsafe fn drop_waker(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop_waker);
    // SAFETY: no-op vtable never dereferences null pointer.
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

/// 进程级 Bun 1.4.4 `ClientConfig` 缓存（按自定义 CA 路径缓存，避免锁内重复加载系统证书库）。
fn cached_bun144_tls_config(config: &TransportConfig) -> Result<Arc<ClientConfig>, TransportError> {
    if let Some(roots) = &config.tls_roots_override {
        return build_bun144_tls_config_with_roots(roots.clone()).map_err(TransportError::Tls);
    }
    static CACHE: OnceLock<RwLock<HashMap<Option<PathBuf>, Arc<ClientConfig>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Some(hit) = cache.read().get(&config.ca_certificate).cloned() {
        return Ok(hit);
    }
    let built = build_bun144_tls_config(config.ca_certificate.as_deref())
        .map_err(TransportError::Tls)?;
    let mut w = cache.write();
    if w.len() >= 16 {
        w.clear();
    }
    w.insert(config.ca_certificate.clone(), Arc::clone(&built));
    Ok(built)
}

struct AccountTransportState {
    proxy_url: Option<String>,
    local_ip: Option<IpAddr>,
    ca_certificate: Option<PathBuf>,
    has_roots_override: bool,
    tls_config: Arc<ClientConfig>,
    pool: AccountOriginPool,
}

impl AccountTransportState {
    fn new(config: &TransportConfig, tls_config: Arc<ClientConfig>) -> Self {
        Self {
            proxy_url: config.proxy_url.clone(),
            local_ip: config.local_ip,
            ca_certificate: config.ca_certificate.clone(),
            has_roots_override: config.tls_roots_override.is_some(),
            tls_config,
            pool: AccountOriginPool::default(),
        }
    }

    fn matches(&self, config: &TransportConfig) -> bool {
        self.proxy_url == config.proxy_url
            && self.local_ip == config.local_ip
            && self.ca_certificate == config.ca_certificate
            && self.has_roots_override == config.tls_roots_override.is_some()
    }
}

struct AccountSlot {
    revision: u64,
    has_explicit_proxy: bool,
    effective_proxy: Option<String>,
    state: Option<Arc<AccountTransportState>>,
    retired: bool,
}

#[derive(Default)]
struct PoolInner {
    authoritative: bool,
    pool_revision: u64,
    accounts: HashMap<String, AccountSlot>,
}

/// 按账号严格隔离的传输池（零共享连接、零 Cookie Jar、锁内单调权威代际保护）。
#[derive(Default)]
pub struct AccountTransportPool {
    inner: Mutex<PoolInner>,
}

impl std::fmt::Debug for AccountTransportPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountTransportPool")
            .field("accounts", &self.inner.lock().accounts.len())
            .finish()
    }
}

impl AccountTransportPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current_revision(&self) -> u64 {
        self.inner.lock().pool_revision
    }

    /// 权威同步当前活跃账号及其代理（锁内单调递增 `pool_revision`，彻底消除并发乱序覆写，C1 审计修复）。
    ///
    /// 元组为 `(account_id, has_explicit_proxy, effective_proxy)`。返回本次分配的权威修订号。
    pub fn sync_accounts(&self, active: &[(String, bool, Option<String>)]) -> u64 {
        let mut inner = self.inner.lock();
        inner.authoritative = true;
        inner.pool_revision = inner.pool_revision.saturating_add(1);
        let rev = inner.pool_revision;
        let active_ids: HashSet<&str> = active.iter().map(|(id, _, _)| id.as_str()).collect();
        for (id, slot) in inner.accounts.iter_mut() {
            if !active_ids.contains(id.as_str()) {
                slot.retired = true;
                slot.state = None;
                slot.revision = rev;
            }
        }
        for (id, has_explicit, proxy) in active {
            let entry = inner
                .accounts
                .entry(id.clone())
                .or_insert_with(|| AccountSlot {
                    revision: rev,
                    has_explicit_proxy: *has_explicit,
                    effective_proxy: proxy.clone(),
                    state: None,
                    retired: false,
                });
            if entry.retired || entry.effective_proxy != *proxy {
                entry.state = None;
            }
            entry.retired = false;
            entry.has_explicit_proxy = *has_explicit;
            entry.effective_proxy = proxy.clone();
            entry.revision = rev;
        }
        rev
    }

    /// 热更新全局 `default_proxy` 时原子推进修订号并驱逐所有继承默认代理的账号池化连接（C1 审计修复）。
    pub fn update_default_proxy(&self, effective_default_proxy: Option<String>) -> u64 {
        let mut inner = self.inner.lock();
        inner.pool_revision = inner.pool_revision.saturating_add(1);
        let rev = inner.pool_revision;
        for slot in inner.accounts.values_mut() {
            if !slot.retired && !slot.has_explicit_proxy && slot.effective_proxy != effective_default_proxy {
                slot.effective_proxy = effective_default_proxy.clone();
                slot.state = None;
                slot.revision = rev;
            }
        }
        rev
    }

    pub fn evict_account(&self, account_id: &str) {
        let mut inner = self.inner.lock();
        inner.pool_revision = inner.pool_revision.saturating_add(1);
        let rev = inner.pool_revision;
        if let Some(slot) = inner.accounts.get_mut(account_id) {
            slot.state = None;
            slot.revision = rev;
        }
    }

    pub fn sweep_idle(&self) -> usize {
        self.sweep_idle_with_ttl(POOL_IDLE_TTL)
    }

    pub fn sweep_idle_with_ttl(&self, ttl: Duration) -> usize {
        let states: Vec<Arc<AccountTransportState>> = {
            let inner = self.inner.lock();
            inner
                .accounts
                .values()
                .filter_map(|s| s.state.as_ref().map(Arc::clone))
                .collect()
        };
        states.into_iter().map(|s| s.pool.sweep(ttl)).sum()
    }

    fn resolve_state(
        &self,
        account_id: &str,
        config: &TransportConfig,
    ) -> Result<Arc<AccountTransportState>, TransportError> {
        // 1. 快路径：锁内命中且配置一致直接返回
        {
            let inner = self.inner.lock();
            if let Some(slot) = inner.accounts.get(account_id) {
                if slot.retired {
                    return Err(TransportError::StaleProxy(format!(
                        "账号已退役，拒绝建立上游连接: {account_id}"
                    )));
                }
                if inner.authoritative && config.proxy_url != slot.effective_proxy {
                    return Err(TransportError::StaleProxy(format!(
                        "账号代理配置与权威池不一致，拒绝按旧快照建连: {account_id}"
                    )));
                }
                if let Some(req_gen) = config.proxy_generation {
                    if req_gen < slot.revision {
                        return Err(TransportError::StaleProxy(format!(
                            "账号代理代际过期: account={account_id} req={req_gen} cur={}",
                            slot.revision
                        )));
                    }
                }
                if let Some(existing) = &slot.state {
                    if existing.matches(config) {
                        return Ok(Arc::clone(existing));
                    }
                }
            } else if inner.authoritative {
                return Err(TransportError::StaleProxy(format!(
                    "账号不在当前权威池中，拒绝私自建连: {account_id}"
                )));
            }
        }

        // 2. 锁外构造/复用 Bun 1.4.4 ClientConfig（绝不在互斥锁内做磁盘证书读取，M2 审计修复）
        let tls_config = cached_bun144_tls_config(config)?;

        // 3. 回到锁内二次校验后写入槽位（权威模式下绝不从数据面覆写 `effective_proxy`！）
        let mut inner = self.inner.lock();
        let authoritative = inner.authoritative;
        if let Some(slot) = inner.accounts.get_mut(account_id) {
            if slot.retired {
                return Err(TransportError::StaleProxy(format!(
                    "账号已退役，拒绝建立上游连接: {account_id}"
                )));
            }
            if authoritative && config.proxy_url != slot.effective_proxy {
                return Err(TransportError::StaleProxy(format!(
                    "账号代理配置与权威池不一致，拒绝按旧快照建连: {account_id}"
                )));
            }
            if let Some(req_gen) = config.proxy_generation {
                if req_gen < slot.revision {
                    return Err(TransportError::StaleProxy(format!(
                        "账号代理代际过期: account={account_id} req={req_gen} cur={}",
                        slot.revision
                    )));
                }
            }
            if let Some(existing) = &slot.state {
                if existing.matches(config) {
                    return Ok(Arc::clone(existing));
                }
            }
            let created = Arc::new(AccountTransportState::new(config, tls_config));
            if !authoritative {
                slot.effective_proxy = config.proxy_url.clone();
            }
            slot.state = Some(Arc::clone(&created));
            return Ok(created);
        }
        if inner.authoritative {
            return Err(TransportError::StaleProxy(format!(
                "账号不在当前权威池中，拒绝私自建连: {account_id}"
            )));
        }
        let rev = config.proxy_generation.unwrap_or(1);
        let created = Arc::new(AccountTransportState::new(config, tls_config));
        inner.accounts.insert(
            account_id.to_owned(),
            AccountSlot {
                revision: rev,
                has_explicit_proxy: config.proxy_url.is_some(),
                effective_proxy: config.proxy_url.clone(),
                state: Some(Arc::clone(&created)),
                retired: false,
            },
        );
        Ok(created)
    }
}

async fn dial_tcp(dest: &Destination, local_ip: Option<IpAddr>) -> Result<TcpStream, TransportError> {
    let authority = dest.connect_authority();
    let stream = if let Some(bind_ip) = local_ip {
        let mut addrs = tokio::net::lookup_host(&authority).await?;
        let target_addr = addrs
            .find(|a| a.is_ipv4() == bind_ip.is_ipv4())
            .ok_or_else(|| {
                TransportError::Io(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    format!("无匹配地址族的目标地址: {authority}"),
                ))
            })?;
        let domain = if bind_ip.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        };
        let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
        sock.set_nonblocking(true)?;
        sock.bind(&SocketAddr::new(bind_ip, 0).into())?;
        let std_stream: std::net::TcpStream = sock.into();
        let tcp_sock = TcpSocket::from_std_stream(std_stream);
        tcp_sock.connect(target_addr).await?
    } else {
        TcpStream::connect(&authority).await?
    };
    stream.set_nodelay(true)?;
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    let _ = SockRef::from(&stream).set_tcp_keepalive(&keepalive);
    Ok(stream)
}

async fn tls_connect(
    io: Box<dyn AsyncIo>,
    host: &str,
    tls_config: Arc<ClientConfig>,
) -> Result<Box<dyn AsyncIo>, TransportError> {
    let sni = ServerName::try_from(host.to_owned())
        .map_err(|e| TransportError::Tls(format!("非法 SNI 主机名: {e}")))?;
    let tls_stream = TlsConnector::from(tls_config)
        .connect(sni, io)
        .await
        .map_err(|e| TransportError::Tls(format!("TLS 握手失败: {e}")))?;
    Ok(Box::new(tls_stream))
}

async fn read_head_bytes(
    mut stream: Box<dyn AsyncIo>,
    max_bytes: usize,
    eof_msg: &str,
) -> Result<(Vec<u8>, Box<dyn AsyncIo>), TransportError> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let end = pos + 4;
            if end > max_bytes {
                return Err(TransportError::Protocol("HTTP 响应头超过最大限制".to_owned()));
            }
            break end;
        }
        if buf.len() > max_bytes {
            return Err(TransportError::Protocol("HTTP 响应头超过最大限制".to_owned()));
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(TransportError::Proxy(eof_msg.to_owned()));
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let rest = buf.split_off(head_end);
    Ok((buf, PrefixedIo::wrap(rest, stream)))
}

async fn tunnel_http_connect(
    mut stream: Box<dyn AsyncIo>,
    target: &Destination,
    proxy: &ProxyEndpoint,
) -> Result<Box<dyn AsyncIo>, TransportError> {
    let auth_host = target.connect_authority();
    let mut req = format!(
        "CONNECT {auth_host} HTTP/1.1\r\nHost: {auth_host}\r\nProxy-Connection: keep-alive\r\n"
    );
    if let Some(user) = &proxy.username {
        let pass = proxy.password.as_deref().unwrap_or("");
        let creds = format!("{user}:{pass}");
        req.push_str(&format!(
            "Proxy-Authorization: Basic {}\r\n",
            BASE64.encode(creds.as_bytes())
        ));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let (head, rest) = read_head_bytes(stream, 16 * 1024, "CONNECT 代理在响应前断开").await?;
    let head_str = std::str::from_utf8(&head)
        .map_err(|_| TransportError::Proxy("CONNECT 响应头不是合法 UTF-8".to_owned()))?;
    let first_line = head_str.split("\r\n").next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let ver = parts.next().unwrap_or("");
    let status = parts.next().and_then(|s| s.parse::<u16>().ok());
    if !ver.starts_with("HTTP/1.") || status != Some(200) {
        return Err(TransportError::Proxy(format!(
            "HTTP CONNECT 代理拒绝隧道: status={status:?}"
        )));
    }
    Ok(rest)
}

async fn tunnel_socks5h(
    mut stream: Box<dyn AsyncIo>,
    target: &Destination,
    proxy: &ProxyEndpoint,
) -> Result<Box<dyn AsyncIo>, TransportError> {
    let has_auth = proxy.username.is_some();
    if has_auth {
        stream.write_all(&[0x05, 0x02, 0x00, 0x02]).await?;
    } else {
        stream.write_all(&[0x05, 0x01, 0x00]).await?;
    }
    stream.flush().await?;
    let mut resp = [0u8; 2];
    stream.read_exact(&mut resp).await?;
    if resp[0] != 0x05 {
        return Err(TransportError::Proxy(format!(
            "SOCKS5 协议版本异常: {}",
            resp[0]
        )));
    }
    match resp[1] {
        0x00 => {}
        0x02 => {
            let user = proxy.username.as_deref().unwrap_or("").as_bytes();
            let pass = proxy.password.as_deref().unwrap_or("").as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err(TransportError::Proxy(
                    "SOCKS5 用户名或密码超过 255 字节".to_owned(),
                ));
            }
            let mut sub = Vec::with_capacity(3 + user.len() + pass.len());
            sub.push(0x01);
            sub.push(user.len() as u8);
            sub.extend_from_slice(user);
            sub.push(pass.len() as u8);
            sub.extend_from_slice(pass);
            stream.write_all(&sub).await?;
            stream.flush().await?;
            let mut auth_resp = [0u8; 2];
            stream.read_exact(&mut auth_resp).await?;
            if auth_resp[1] != 0x00 {
                return Err(TransportError::Proxy("SOCKS5 认证失败".to_owned()));
            }
        }
        0xff => {
            return Err(TransportError::Proxy(
                "SOCKS5 代理不接受客户端认证方法".to_owned(),
            ))
        }
        m => {
            return Err(TransportError::Proxy(format!(
                "SOCKS5 代理返回不支持的认证方法: {m}"
            )))
        }
    }

    let mut req = Vec::with_capacity(6 + target.host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip) = target.host.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        let hb = target.host.as_bytes();
        if hb.is_empty() || hb.len() > 255 {
            return Err(TransportError::Url("SOCKS5 目标主机名长度非法".to_owned()));
        }
        req.push(0x03);
        req.push(hb.len() as u8);
        req.extend_from_slice(hb);
    }
    req.extend_from_slice(&target.port.to_be_bytes());
    stream.write_all(&req).await?;
    stream.flush().await?;

    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr).await?;
    if hdr[0] != 0x05 || hdr[1] != 0x00 {
        return Err(TransportError::Proxy(format!(
            "SOCKS5 CONNECT 失败: rep=0x{:02x}",
            hdr[1]
        )));
    }
    let skip_len = match hdr[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            len[0] as usize + 2
        }
        atyp => {
            return Err(TransportError::Proxy(format!(
                "SOCKS5 响应地址类型异常: {atyp}"
            )))
        }
    };
    let mut discard = vec![0u8; skip_len];
    stream.read_exact(&mut discard).await?;
    Ok(stream)
}

async fn dial_origin(
    dest: &Destination,
    config: &TransportConfig,
    state: Option<&AccountTransportState>,
) -> Result<Box<dyn AsyncIo>, TransportError> {
    let proxy = ProxyEndpoint::from_config(config)?;
    let tls_cfg = match state {
        Some(s) => Arc::clone(&s.tls_config),
        None => cached_bun144_tls_config(config)?,
    };

    let tcp = dial_tcp(
        proxy.as_ref().map(|p| &p.destination).unwrap_or(dest),
        config.local_ip,
    )
    .await?;
    let stream: Box<dyn AsyncIo> = match proxy {
        Some(p) => match p.kind {
            ProxyKind::HttpConnect => tunnel_http_connect(Box::new(tcp), dest, &p).await?,
            ProxyKind::HttpsConnect => {
                let outer = tls_connect(
                    Box::new(tcp),
                    &p.destination.host,
                    Arc::clone(&tls_cfg),
                )
                .await?;
                tunnel_http_connect(outer, dest, &p).await?
            }
            ProxyKind::Socks5h => tunnel_socks5h(Box::new(tcp), dest, &p).await?,
        },
        None => Box::new(tcp),
    };
    if dest.scheme == "https" {
        tls_connect(stream, &dest.host, tls_cfg).await
    } else {
        Ok(stream)
    }
}

/// 组装精确 HTTP/1.1 请求报文（逐字节保序与大小写，零 Cookie，强制按真实 `body.len()` 写 `Content-Length`）。
pub fn build_wire_http1_request(
    method: &str,
    url: &Url,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<Vec<u8>, TransportError> {
    let dest = Destination::from_url(url)?;
    let method = method.trim();
    if method.is_empty() || method.bytes().any(|b| !b.is_ascii_uppercase()) {
        return Err(TransportError::Protocol(format!("非法 HTTP 方法: {method}")));
    }
    let path_and_query = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };
    if path_and_query.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
        return Err(TransportError::Url("请求路径含非法控制字符".to_owned()));
    }

    let mut out = Vec::with_capacity(512 + body.len());
    out.extend_from_slice(method.as_bytes());
    out.push(b' ');
    out.extend_from_slice(path_and_query.as_bytes());
    out.extend_from_slice(b" HTTP/1.1\r\n");

    let mut has_host = false;
    let mut has_accept_encoding = false;

    for (name, value) in headers {
        if name.is_empty()
            || name
                .bytes()
                .any(|b| b <= 0x20 || b == 0x7f || b == b':')
            || value.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0'))
        {
            return Err(TransportError::Protocol(format!(
                "请求头含非法字符: {name}"
            )));
        }
        // 严禁发出 Cookie，并由传输层独占计算 Content-Length 防走私
        if name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        if name.eq_ignore_ascii_case("host") {
            has_host = true;
        } else if name.eq_ignore_ascii_case("accept-encoding") {
            has_accept_encoding = true;
        }
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }

    if !has_host {
        out.extend_from_slice(b"Host: ");
        out.extend_from_slice(dest.host_header().as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if !has_accept_encoding {
        out.extend_from_slice(b"Accept-Encoding: ");
        out.extend_from_slice(ACCEPT_ENCODING_BUN.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if method == "POST" || !body.is_empty() {
        out.extend_from_slice(b"Content-Length: ");
        out.extend_from_slice(body.len().to_string().as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyFraming {
    Empty,
    ContentLength(usize),
    Chunked,
    CloseDelimited,
}

struct ParsedResponseHead {
    status: u16,
    headers: Vec<(String, String)>,
    framing: BodyFraming,
    close_requested: bool,
}

fn parse_http_response_head(
    raw: &[u8],
    request_method: &str,
) -> Result<ParsedResponseHead, TransportError> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| TransportError::Protocol("HTTP 响应头不是有效 UTF-8".to_owned()))?;
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| TransportError::Protocol("HTTP 响应缺少状态行".to_owned()))?;
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| TransportError::Protocol("HTTP 状态行缺少版本".to_owned()))?;
    if !version.starts_with("HTTP/1.") {
        return Err(TransportError::Protocol(format!(
            "非 HTTP/1.x 响应版本: {version}"
        )));
    }
    let status: u16 = parts
        .next()
        .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| TransportError::Protocol(format!("非法 HTTP 状态码: {status_line}")))?;

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut saw_explicit_close = false;
    let mut saw_keep_alive = false;

    for line in lines {
        if line.is_empty() {
            break;
        }
        if headers.len() >= MAX_HTTP_HEADERS {
            return Err(TransportError::Protocol("HTTP 响应头数量超限".to_owned()));
        }
        let Some((raw_name, raw_val)) = line.split_once(':') else {
            return Err(TransportError::Protocol("HTTP 响应头缺少冒号".to_owned()));
        };
        // RFC 9112 §5.1：冒号前严禁出现空白或控制字符
        if raw_name.is_empty() || raw_name.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(TransportError::Protocol(
                "HTTP 响应头名包含非法空白或控制字符".to_owned(),
            ));
        }
        let val = raw_val.trim();
        if raw_name.eq_ignore_ascii_case("transfer-encoding") {
            if chunked {
                return Err(TransportError::Protocol(
                    "响应包含重复的 Transfer-Encoding 头".to_owned(),
                ));
            }
            if val.eq_ignore_ascii_case("chunked") {
                chunked = true;
            } else {
                return Err(TransportError::Protocol(format!(
                    "不支持的 Transfer-Encoding: {val}"
                )));
            }
        } else if raw_name.eq_ignore_ascii_case("content-length") {
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err(TransportError::Protocol(format!(
                    "非法 Content-Length: {val}"
                )));
            }
            let parsed: usize = val
                .parse()
                .map_err(|_| TransportError::Protocol(format!("非法 Content-Length: {val}")))?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err(TransportError::Protocol(
                        "响应包含冲突的多个 Content-Length".to_owned(),
                    ));
                }
            }
            content_length = Some(parsed);
        } else if raw_name.eq_ignore_ascii_case("connection") {
            for token in val.split(',').map(str::trim) {
                if token.eq_ignore_ascii_case("close") {
                    saw_explicit_close = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    saw_keep_alive = true;
                }
            }
        }
        headers.push((raw_name.to_owned(), val.to_owned()));
    }

    // RFC 9112 §6.3：严禁同时携带 Transfer-Encoding 与 Content-Length（防走私与长连接错位）
    if chunked && content_length.is_some() {
        return Err(TransportError::Protocol(
            "响应同时携带 Transfer-Encoding 与 Content-Length（fail-closed）".to_owned(),
        ));
    }

    let mut close_requested = if saw_explicit_close {
        true
    } else if version == "HTTP/1.0" {
        !saw_keep_alive
    } else {
        false
    };

    let framing = if request_method == "HEAD" || matches!(status, 100..=199 | 204 | 304) {
        BodyFraming::Empty
    } else if chunked {
        BodyFraming::Chunked
    } else if let Some(len) = content_length {
        BodyFraming::ContentLength(len)
    } else {
        close_requested = true;
        BodyFraming::CloseDelimited
    };

    Ok(ParsedResponseHead {
        status,
        headers,
        framing,
        close_requested,
    })
}

pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: HttpBodyStream,
    body_read_timeout: Duration,
}

impl HttpResponse {
    #[cfg(test)]
    pub(crate) fn from_test_parts(
        status: u16,
        headers: Vec<(String, String)>,
        body: HttpBodyStream,
    ) -> Self {
        Self {
            status,
            headers,
            body,
            body_read_timeout: Duration::from_secs(30),
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub async fn into_bytes(self) -> Result<Vec<u8>, TransportError> {
        let read_timeout = self.body_read_timeout;
        self.into_bytes_with_timeout(read_timeout).await
    }

    pub async fn into_bytes_with_timeout(
        self,
        read_timeout: Duration,
    ) -> Result<Vec<u8>, TransportError> {
        use futures::StreamExt;
        let mut body = self.body;
        timeout(read_timeout, async move {
            let mut out = Vec::new();
            while let Some(chunk) = body.next().await {
                let chunk = chunk?;
                if out.len().saturating_add(chunk.len()) > MAX_BUFFERED_BODY_BYTES {
                    return Err(TransportError::Protocol(
                        "HTTP 响应体超过最大允许体积".to_owned(),
                    ));
                }
                out.extend_from_slice(&chunk);
            }
            Ok(out)
        })
        .await
        .map_err(|_| TransportError::Timeout)?
    }
}

pub async fn get(
    url: &str,
    headers: Vec<(String, String)>,
    config: &TransportConfig,
) -> Result<HttpResponse, TransportError> {
    send_request("GET", url, headers, Vec::new(), config).await
}

pub async fn post(
    url: &str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    config: &TransportConfig,
) -> Result<HttpResponse, TransportError> {
    send_request("POST", url, headers, body, config).await
}

pub async fn send_request(
    method: &str,
    url: &str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    config: &TransportConfig,
) -> Result<HttpResponse, TransportError> {
    let parsed_url = Url::parse(url).map_err(|e| TransportError::Url(e.to_string()))?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        return Err(TransportError::Url(
            "目标 URL 仅支持 http/https".to_owned(),
        ));
    }
    let dest = Destination::from_url(&parsed_url)?;
    let origin: OriginKey = (dest.scheme.clone(), dest.host.clone(), dest.port);
    let wire_bytes = build_wire_http1_request(method, &parsed_url, &headers, &body)?;

    let state = match (&config.account_id, &config.pool) {
        (Some(acct_id), Some(pool)) => Some(pool.resolve_state(acct_id, config)?),
        _ => None,
    };

    let mut attempt_reused = false;
    let mut io = if let Some(s) = &state {
        if let Some(pooled) = s.pool.pop_healthy(&origin) {
            attempt_reused = true;
            pooled
        } else {
            timeout(
                config.connect_timeout,
                dial_origin(&dest, config, Some(s.as_ref())),
            )
            .await
            .map_err(|_| TransportError::ConnectTimeout)??
        }
    } else {
        timeout(config.connect_timeout, dial_origin(&dest, config, None))
            .await
            .map_err(|_| TransportError::ConnectTimeout)??
    };

    let mut write_and_read_res =
        write_and_read_head(&mut io, &wire_bytes, method, config.ttfb_timeout).await;

    // 仅对幂等 GET 且复用池化旧连接发生底层瞬断（非超时/非协议超限）时新连重试一次；POST 严禁静默双发！
    if let Err(ref err) = write_and_read_res {
        if attempt_reused && method == "GET" && err.is_stale_keepalive_retryable() {
            drop(io);
            io = timeout(
                config.connect_timeout,
                dial_origin(&dest, config, state.as_deref()),
            )
            .await
            .map_err(|_| TransportError::ConnectTimeout)??;
            write_and_read_res =
                write_and_read_head(&mut io, &wire_bytes, method, config.ttfb_timeout).await;
        }
    }

    let (head, leftover) = write_and_read_res?;
    let ParsedResponseHead {
        status,
        headers: resp_headers,
        framing,
        close_requested,
    } = head;

    // 聚合全部 Content-Encoding 头（若重复多层则合并为逗号分隔，交由 BodyDecoder fail-closed 拒绝，H1 修复）。
    // RFC 9110 §8.4：204/304/HEAD 或 Content-Length: 0 的空响应体可能携带 Content-Encoding 元数据，
    // 但线缆并无压缩流字节，必须跳过压缩解码器收尾校验以防误报 EOF。
    let encoding_values: Vec<&str> = resp_headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
        .collect();
    let combined_encoding = (!encoding_values.is_empty()).then(|| encoding_values.join(", "));
    let decoder = if matches!(framing, BodyFraming::Empty | BodyFraming::ContentLength(0)) {
        BodyDecoder::identity()
    } else {
        BodyDecoder::from_encoding(combined_encoding.as_deref())
            .map_err(|e| TransportError::RequestWritten(Box::new(TransportError::Protocol(e))))?
    };

    let recycle_slot = if !close_requested {
        state.map(|s| (s, origin))
    } else {
        None
    };

    let body_stream = build_body_stream(
        io,
        leftover,
        framing,
        decoder,
        config.idle_timeout,
        recycle_slot,
    );

    Ok(HttpResponse {
        status,
        headers: resp_headers,
        body: body_stream,
        body_read_timeout: config.body_read_timeout,
    })
}

async fn write_and_read_head(
    io: &mut Box<dyn AsyncIo>,
    wire_bytes: &[u8],
    method: &str,
    ttfb_timeout: Duration,
) -> Result<(ParsedResponseHead, Vec<u8>), TransportError> {
    timeout(ttfb_timeout, async {
        io.write_all(wire_bytes)
            .await
            .map_err(|e| TransportError::RequestWritten(Box::new(TransportError::Io(e))))?;
        io.flush()
            .await
            .map_err(|e| TransportError::RequestWritten(Box::new(TransportError::Io(e))))?;

        let mut buf = Vec::with_capacity(2048);
        let mut tmp = [0u8; 4096];
        let mut interim_count = 0usize;
        loop {
            let head_end = loop {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let end = pos + 4;
                    if end > MAX_HTTP_HEAD_BYTES {
                        return Err(TransportError::RequestWritten(Box::new(
                            TransportError::Protocol("上游 HTTP 响应头超过 64KiB".to_owned()),
                        )));
                    }
                    break end;
                }
                if buf.len() > MAX_HTTP_HEAD_BYTES {
                    return Err(TransportError::RequestWritten(Box::new(
                        TransportError::Protocol("上游 HTTP 响应头超过 64KiB".to_owned()),
                    )));
                }
                let n = io
                    .read(&mut tmp)
                    .await
                    .map_err(|e| TransportError::RequestWritten(Box::new(TransportError::Io(e))))?;
                if n == 0 {
                    return Err(TransportError::RequestWritten(Box::new(
                        TransportError::Protocol("上游在返回响应头前关闭连接".to_owned()),
                    )));
                }
                buf.extend_from_slice(&tmp[..n]);
            };
            let rest = buf.split_off(head_end);
            let head = parse_http_response_head(&buf, method)
                .map_err(|e| TransportError::RequestWritten(Box::new(e)))?;
            // 仅跳过非 101 的 1xx 临时响应（如 100 Continue），并设上限防无限 1xx 挂死（H1 修复）
            if (100..200).contains(&head.status) && head.status != 101 {
                interim_count += 1;
                if interim_count > MAX_INTERIM_1XX_RESPONSES {
                    return Err(TransportError::RequestWritten(Box::new(
                        TransportError::Protocol("上游连续返回过多 1xx 临时响应".to_owned()),
                    )));
                }
                buf = rest;
                continue;
            }
            return Ok((head, rest));
        }
    })
    .await
    .map_err(|_| TransportError::RequestWritten(Box::new(TransportError::Timeout)))?
}

fn build_body_stream(
    mut io: Box<dyn AsyncIo>,
    mut leftover: Vec<u8>,
    framing: BodyFraming,
    decoder: BodyDecoder,
    idle_timeout: Duration,
    recycle_slot: Option<(Arc<AccountTransportState>, OriginKey)>,
) -> HttpBodyStream {
    Box::pin(async_stream::stream! {
        let mut dec = Some(decoder);
        let clean_eof: bool;

        match framing {
            BodyFraming::Empty => {
                clean_eof = true;
            }
            BodyFraming::ContentLength(mut remaining) => {
                if !leftover.is_empty() && remaining > 0 {
                    let take = leftover.len().min(remaining);
                    let chunk: Vec<u8> = leftover.drain(..take).collect();
                    remaining -= take;
                    match dec.as_mut().unwrap().push(&chunk) {
                        Ok(out) if !out.is_empty() => yield Ok(Bytes::from(out)),
                        Ok(_) => {}
                        Err(e) => {
                            yield Err(TransportError::Protocol(format!("响应解压失败: {e}")));
                            return;
                        }
                    }
                }
                let mut tmp = vec![0u8; STREAM_READ_BUF_BYTES];
                while remaining > 0 {
                    let to_read = tmp.len().min(remaining);
                    let read_res = timeout(idle_timeout, io.read(&mut tmp[..to_read])).await;
                    let n = match read_res {
                        Ok(Ok(n)) => n,
                        Ok(Err(e)) => {
                            yield Err(TransportError::Io(e));
                            return;
                        }
                        Err(_) => {
                            yield Err(TransportError::Timeout);
                            return;
                        }
                    };
                    if n == 0 {
                        yield Err(TransportError::Protocol(
                            "响应体在 Content-Length 读完前提前 EOF".to_owned(),
                        ));
                        return;
                    }
                    remaining -= n;
                    match dec.as_mut().unwrap().push(&tmp[..n]) {
                        Ok(out) if !out.is_empty() => yield Ok(Bytes::from(out)),
                        Ok(_) => {}
                        Err(e) => {
                            yield Err(TransportError::Protocol(format!("响应解压失败: {e}")));
                            return;
                        }
                    }
                }
                clean_eof = true;
            }
            BodyFraming::CloseDelimited => {
                if !leftover.is_empty() {
                    let chunk = std::mem::take(&mut leftover);
                    match dec.as_mut().unwrap().push(&chunk) {
                        Ok(out) if !out.is_empty() => yield Ok(Bytes::from(out)),
                        Ok(_) => {}
                        Err(e) => {
                            yield Err(TransportError::Protocol(format!("响应解压失败: {e}")));
                            return;
                        }
                    }
                }
                let mut tmp = vec![0u8; STREAM_READ_BUF_BYTES];
                loop {
                    let read_res = timeout(idle_timeout, io.read(&mut tmp)).await;
                    let n = match read_res {
                        Ok(Ok(n)) => n,
                        Ok(Err(e)) => {
                            yield Err(TransportError::Io(e));
                            return;
                        }
                        Err(_) => {
                            yield Err(TransportError::Timeout);
                            return;
                        }
                    };
                    if n == 0 {
                        break;
                    }
                    match dec.as_mut().unwrap().push(&tmp[..n]) {
                        Ok(out) if !out.is_empty() => yield Ok(Bytes::from(out)),
                        Ok(_) => {}
                        Err(e) => {
                            yield Err(TransportError::Protocol(format!("响应解压失败: {e}")));
                            return;
                        }
                    }
                }
                clean_eof = true;
            }
            BodyFraming::Chunked => {
                let mut buf = std::mem::take(&mut leftover);
                let mut tmp = vec![0u8; STREAM_READ_BUF_BYTES];
                loop {
                    let line_end = loop {
                        if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                            break pos;
                        }
                        if buf.len() > 16 * 1024 {
                            yield Err(TransportError::Protocol("chunked 长度行过长".to_owned()));
                            return;
                        }
                        match timeout(idle_timeout, io.read(&mut tmp)).await {
                            Ok(Ok(0)) => {
                                yield Err(TransportError::Protocol(
                                    "chunked 响应在终结块前提前 EOF".to_owned(),
                                ));
                                return;
                            }
                            Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                            Ok(Err(e)) => {
                                yield Err(TransportError::Io(e));
                                return;
                            }
                            Err(_) => {
                                yield Err(TransportError::Timeout);
                                return;
                            }
                        }
                    };
                    let size_line = match std::str::from_utf8(&buf[..line_end]) {
                        Ok(s) => s.split(';').next().unwrap_or("").trim().to_owned(),
                        Err(_) => {
                            yield Err(TransportError::Protocol("chunked 长度行非 UTF-8".to_owned()));
                            return;
                        }
                    };
                    buf.drain(..line_end + 2);
                    // 仅接受纯 ASCII 十六进制字符（拒绝 `+10` 等非法前缀，H1 修复）
                    if size_line.is_empty() || !size_line.bytes().all(|b| b.is_ascii_hexdigit()) {
                        yield Err(TransportError::Protocol(format!(
                            "非法 chunked 长度: {size_line}"
                        )));
                        return;
                    }
                    let chunk_size = match usize::from_str_radix(&size_line, 16) {
                        Ok(sz) => sz,
                        Err(_) => {
                            yield Err(TransportError::Protocol(format!(
                                "chunked 长度溢出: {size_line}"
                            )));
                            return;
                        }
                    };

                    if chunk_size == 0 {
                        loop {
                            if buf.starts_with(b"\r\n") {
                                buf.drain(..2);
                                break;
                            }
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                buf.drain(..pos + 4);
                                break;
                            }
                            if buf.len() > MAX_HTTP_HEAD_BYTES {
                                yield Err(TransportError::Protocol("chunked trailer 过大".to_owned()));
                                return;
                            }
                            match timeout(idle_timeout, io.read(&mut tmp)).await {
                                Ok(Ok(0)) => {
                                    yield Err(TransportError::Protocol(
                                        "chunked trailer 未结束即 EOF".to_owned(),
                                    ));
                                    return;
                                }
                                Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                                Ok(Err(e)) => {
                                    yield Err(TransportError::Io(e));
                                    return;
                                }
                                Err(_) => {
                                    yield Err(TransportError::Timeout);
                                    return;
                                }
                            }
                        }
                        leftover = buf;
                        clean_eof = true;
                        break;
                    }

                    let mut rem = chunk_size;
                    while rem > 0 {
                        if !buf.is_empty() {
                            let take = buf.len().min(rem);
                            let piece: Vec<u8> = buf.drain(..take).collect();
                            rem -= take;
                            match dec.as_mut().unwrap().push(&piece) {
                                Ok(out) if !out.is_empty() => yield Ok(Bytes::from(out)),
                                Ok(_) => {}
                                Err(e) => {
                                    yield Err(TransportError::Protocol(format!(
                                        "响应解压失败: {e}"
                                    )));
                                    return;
                                }
                            }
                            continue;
                        }
                        let to_read = tmp.len().min(rem);
                        match timeout(idle_timeout, io.read(&mut tmp[..to_read])).await {
                            Ok(Ok(0)) => {
                                yield Err(TransportError::Protocol(
                                    "chunked 数据未读完即 EOF".to_owned(),
                                ));
                                return;
                            }
                            Ok(Ok(n)) => {
                                rem -= n;
                                match dec.as_mut().unwrap().push(&tmp[..n]) {
                                    Ok(out) if !out.is_empty() => yield Ok(Bytes::from(out)),
                                    Ok(_) => {}
                                    Err(e) => {
                                        yield Err(TransportError::Protocol(format!(
                                            "响应解压失败: {e}"
                                        )));
                                        return;
                                    }
                                }
                            }
                            Ok(Err(e)) => {
                                yield Err(TransportError::Io(e));
                                return;
                            }
                            Err(_) => {
                                yield Err(TransportError::Timeout);
                                return;
                            }
                        }
                    }

                    while buf.len() < 2 {
                        match timeout(idle_timeout, io.read(&mut tmp)).await {
                            Ok(Ok(0)) => {
                                yield Err(TransportError::Protocol(
                                    "chunked 缺少尾随 CRLF".to_owned(),
                                ));
                                return;
                            }
                            Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
                            Ok(Err(e)) => {
                                yield Err(TransportError::Io(e));
                                return;
                            }
                            Err(_) => {
                                yield Err(TransportError::Timeout);
                                return;
                            }
                        }
                    }
                    if &buf[..2] != b"\r\n" {
                        yield Err(TransportError::Protocol("chunked 块尾分隔符非法".to_owned()));
                        return;
                    }
                    buf.drain(..2);
                }
            }
        }

        if clean_eof {
            if let Some(d) = dec.take() {
                match d.finish() {
                    Ok(tail) if !tail.is_empty() => yield Ok(Bytes::from(tail)),
                    Ok(_) => {}
                    Err(e) => {
                        yield Err(TransportError::Protocol(format!("响应解压收尾校验失败: {e}")));
                        return;
                    }
                }
            }
            if leftover.is_empty() {
                if let Some((pool_state, pool_origin)) = recycle_slot {
                    pool_state.pool.push(pool_origin, io);
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{build_responses_headers, KiloIdentity, ResponsesHeaderContext};
    use crate::tls::{compute_ja4_from_client_hello, EXPECTED_BUN144_JA4};
    use tokio::net::TcpListener;

    #[test]
    fn wire_request_preserves_exact_mixed_case_order_and_drops_cookie() {
        let identity = KiloIdentity {
            machine_id: "11111111-2222-4333-8444-555555555555".to_owned(),
            organization_id: None,
        };
        let mut hdrs = build_responses_headers(
            "tok",
            &identity,
            &ResponsesHeaderContext {
                mode: "code",
                task_id: "ses_abcdefghijklmnopqrstuvwxyz",
                parent_task_id: None,
                project_id: None,
            },
        );
        hdrs.push(("Cookie".to_owned(), "_vcrr_deadbeef=1".to_owned()));

        let url = Url::parse("https://ai-gateway.kilo.ai/api/v1/responses").unwrap();
        let raw = build_wire_http1_request("POST", &url, &hdrs, b"{}").unwrap();
        let text = String::from_utf8(raw).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        assert_eq!(body, "{}");
        let lines: Vec<&str> = head.split("\r\n").collect();
        assert_eq!(lines[0], "POST /api/v1/responses HTTP/1.1");
        let names: Vec<&str> = lines[1..]
            .iter()
            .map(|l| l.split_once(':').unwrap().0)
            .collect();
        assert_eq!(
            names,
            vec![
                "Authorization",
                "Content-Type",
                "User-Agent",
                "X-KILOCODE-EDITORNAME",
                "X-KILOCODE-FEATURE",
                "http-referer",
                "x-kilocode-machineid",
                "x-kilocode-mode",
                "x-kilocode-taskid",
                "x-session-affinity",
                "x-session-id",
                "x-title",
                "Connection",
                "Accept",
                "Host",
                "Accept-Encoding",
                "Content-Length",
            ]
        );
        assert!(!text.to_ascii_lowercase().contains("cookie:"));
    }

    #[test]
    fn http1_response_parser_rejects_smuggling_and_malformed_headers() {
        // CL + TE 走私必须 fail-closed
        assert!(parse_http_response_head(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n",
            "POST"
        )
        .is_err());
        // 带前导 + 号的 Content-Length 必须拒绝
        assert!(parse_http_response_head(
            b"HTTP/1.1 200 OK\r\nContent-Length: +5\r\n\r\n",
            "POST"
        )
        .is_err());
        // 头名带空格必须拒绝
        assert!(parse_http_response_head(
            b"HTTP/1.1 200 OK\r\nContent-Length : 5\r\n\r\n",
            "POST"
        )
        .is_err());
        // Connection: close 后再出现 keep-alive 仍必须保持 close_requested == true
        let head = parse_http_response_head(
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nConnection: keep-alive\r\nContent-Length: 0\r\n\r\n",
            "GET",
        )
        .unwrap();
        assert!(head.close_requested);
    }

    #[test]
    fn authoritative_pool_rejects_stale_account_proxy_snapshot() {
        let pool = AccountTransportPool::new();
        let rev = pool.sync_accounts(&[(
            "acct-1".to_owned(),
            true,
            Some("http://127.0.0.1:8002".to_owned()),
        )]);
        let stale_cfg = TransportConfig {
            proxy_url: Some("http://127.0.0.1:8001".to_owned()),
            account_id: Some("acct-1".to_owned()),
            proxy_generation: Some(rev),
            ..TransportConfig::default()
        };
        let err = match pool.resolve_state("acct-1", &stale_cfg) {
            Ok(_) => panic!("旧代理快照即使带最新 revision 也必须被 fail-closed 拦截"),
            Err(e) => e,
        };
        assert!(matches!(err, TransportError::StaleProxy(_)));
        assert!(err.is_pre_submit());
    }

    #[test]
    fn redact_proxy_url_hides_credentials() {
        assert_eq!(
            redact_proxy_url("http://alice:s3cr3t@203.0.113.10:443"),
            "http://***@203.0.113.10:443"
        );
        assert_eq!(
            redact_proxy_url("socks5h://bob:pw@proxy.local:1080"),
            "socks5h://***@proxy.local:1080"
        );
        assert_eq!(
            redact_proxy_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080"
        );
    }

    #[tokio::test]
    async fn loopback_https_emits_exact_bun144_ja4_and_reuses_keepalive_pool() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let cert_der = cert.cert.der().clone();
        let key_der = rustls_aws::pki_types::PrivateKeyDer::Pkcs8(
            rustls_aws::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()),
        );
        let mut roots = RootCertStore::empty();
        roots.add(cert_der.clone()).unwrap();

        let server_cfg = Arc::new(
            rustls_aws::ServerConfig::builder_with_provider(Arc::new(
                rustls_aws::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap(),
        );
        let acceptor = tokio_rustls_aws::TlsAcceptor::from(server_cfg);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let (ja4_tx, ja4_rx) = tokio::sync::oneshot::channel::<String>();
        let (conn_count_tx, conn_count_rx) = tokio::sync::oneshot::channel::<usize>();

        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut ch = vec![0u8; 4096];
            let n = tcp.read(&mut ch).await.unwrap();
            ch.truncate(n);
            let ja4 = compute_ja4_from_client_hello(&ch).unwrap();
            let _ = ja4_tx.send(ja4);

            let prefixed = PrefixedIo::wrap(ch, Box::new(tcp));
            let mut tls = acceptor.accept(prefixed).await.unwrap();
            let mut handled = 0usize;
            for _ in 0..2 {
                let mut req_buf = vec![0u8; 4096];
                let rn = tls.read(&mut req_buf).await.unwrap();
                if rn == 0 {
                    break;
                }
                let req_str = String::from_utf8_lossy(&req_buf[..rn]);
                assert!(
                    !req_str.to_ascii_lowercase().contains("cookie:"),
                    "严禁回传 Vercel _vcrr_* Cookie: {req_str}"
                );
                handled += 1;
                let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nSet-Cookie: _vcrr_abcdef0123456789=1; Path=/; HttpOnly\r\n\r\n11\r\n{\"ok\":true,\"n\":1}\r\n0\r\n\r\n";
                tls.write_all(resp).await.unwrap();
                tls.flush().await.unwrap();
            }
            let _ = conn_count_tx.send(handled);
        });

        let pool = Arc::new(AccountTransportPool::new());
        let cfg = TransportConfig {
            tls_roots_override: Some(roots),
            account_id: Some("acct-1".to_owned()),
            pool: Some(Arc::clone(&pool)),
            ..TransportConfig::default()
        };
        let url = format!("https://localhost:{port}/api/v1/models");

        let r1 = get(&url, vec![("User-Agent".to_owned(), "opencode-kilo-provider/7.9.0".to_owned())], &cfg)
            .await
            .unwrap();
        assert_eq!(r1.status, 200);
        assert_eq!(r1.into_bytes().await.unwrap(), br#"{"ok":true,"n":1}"#);

        let r2 = get(&url, vec![("User-Agent".to_owned(), "opencode-kilo-provider/7.9.0".to_owned())], &cfg)
            .await
            .unwrap();
        assert_eq!(r2.status, 200);
        assert_eq!(r2.into_bytes().await.unwrap(), br#"{"ok":true,"n":1}"#);

        assert_eq!(ja4_rx.await.unwrap(), EXPECTED_BUN144_JA4);
        assert_eq!(conn_count_rx.await.unwrap(), 2);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn socks5h_proxy_sends_domain_atyp3_and_completes_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = listener.local_addr().unwrap().port();

        let (seen_atyp_tx, seen_atyp_rx) = tokio::sync::oneshot::channel::<(u8, String, u16)>();
        let proxy_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut g = [0u8; 4];
            sock.read_exact(&mut g).await.unwrap();
            assert_eq!(g, [0x05, 0x02, 0x00, 0x02]);
            sock.write_all(&[0x05, 0x02]).await.unwrap();
            let mut v = [0u8; 2];
            sock.read_exact(&mut v).await.unwrap();
            let mut u = vec![0u8; v[1] as usize];
            sock.read_exact(&mut u).await.unwrap();
            let mut plen = [0u8; 1];
            sock.read_exact(&mut plen).await.unwrap();
            let mut p = vec![0u8; plen[0] as usize];
            sock.read_exact(&mut p).await.unwrap();
            assert_eq!(u, b"user@1");
            assert_eq!(p, b"p:w/2");
            sock.write_all(&[0x01, 0x00]).await.unwrap();
            let mut hdr = [0u8; 4];
            sock.read_exact(&mut hdr).await.unwrap();
            assert_eq!(hdr[3], 0x03);
            let mut dlen = [0u8; 1];
            sock.read_exact(&mut dlen).await.unwrap();
            let mut dom = vec![0u8; dlen[0] as usize];
            sock.read_exact(&mut dom).await.unwrap();
            let mut port_b = [0u8; 2];
            sock.read_exact(&mut port_b).await.unwrap();
            let _ = seen_atyp_tx.send((
                hdr[3],
                String::from_utf8(dom).unwrap(),
                u16::from_be_bytes(port_b),
            ));
            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 80])
                .await
                .unwrap();
            let mut http_req = vec![0u8; 1024];
            let _ = sock.read(&mut http_req).await.unwrap();
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
        });

        let cfg = TransportConfig {
            proxy_url: Some(format!("socks5h://user%401:p%3Aw%2F2@127.0.0.1:{proxy_port}")),
            ..TransportConfig::default()
        };
        let resp = get(
            "http://ai-gateway.kilo.ai/api/v1/models",
            vec![("User-Agent".to_owned(), "opencode-kilo-provider/7.9.0".to_owned())],
            &cfg,
        )
        .await
        .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.into_bytes().await.unwrap(), b"ok");
        assert_eq!(
            seen_atyp_rx.await.unwrap(),
            (0x03, "ai-gateway.kilo.ai".to_owned(), 80)
        );
        proxy_task.await.unwrap();
    }

    #[tokio::test]
    async fn empty_204_and_zero_length_responses_with_content_encoding_succeed_without_eof_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 2048];
            let _ = s1.read(&mut buf).await.unwrap();
            s1.write_all(
                b"HTTP/1.1 204 No Content\r\nContent-Encoding: br\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = s2.read(&mut buf).await.unwrap();
            s2.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        });

        let cfg = TransportConfig::default();
        let r1 = get(&format!("http://127.0.0.1:{port}/a"), Vec::new(), &cfg)
            .await
            .unwrap();
        assert_eq!(r1.status, 204);
        assert!(r1.into_bytes().await.unwrap().is_empty());

        let r2 = get(&format!("http://127.0.0.1:{port}/b"), Vec::new(), &cfg)
            .await
            .unwrap();
        assert_eq!(r2.status, 200);
        assert!(r2.into_bytes().await.unwrap().is_empty());
        server.await.unwrap();
    }
}
