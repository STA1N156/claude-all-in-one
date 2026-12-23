// 来源：openai/codex websocket-client/src/dialer.rs、http-client/src/custom_ca.rs，tag rust-v0.178.0。
// 已修改：WS 保持官方同款 vendored rustls-aws（aws-lc-rs 后量子栈，空 ALPN）；
// HTTP 控制面/回退对齐官方 reqwest+native-tls（无 native-tls-alpn -> 空 ALPN / HTTP/1.1，
// 按账号 OS 精确匹配 Linux OpenSSL 3.5 / Windows SChannel / macOS SecureTransport ClientHello）；
// 修复 Host 默认端口省略、TCP keepalive、代理密码 percent-decode 与首包余量保留。

use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use bytes::{Buf, Bytes};
use rustls::client::ClientHelloProfile;
use rustls::pki_types::ServerName;
use rustls::{
    CipherSuite, ClientConfig, ExtensionType, NamedGroup, ProtocolVersion, RootCertStore,
    SignatureScheme,
};
use rustls_aws as rustls;
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls_aws::TlsConnector;
use url::Url;

use super::{TransportConfig, TransportError};

/// 官方 `codex-cli 0.178.0` 的 `reqwest` 仅启用 `default-tls`（未开 `native-tls-alpn` / `http2`），
/// 三大平台 HTTP 均发空 ALPN 并走 HTTP/1.1。
pub(crate) const HTTP_ALPN: &[&[u8]] = &[];
pub(crate) const PROXY_CONNECT_ALPN: &[&[u8]] = &[b"http/1.1"];
pub(crate) const WS_ALPN: &[&[u8]] = &[];

/// 按账号设备 OS 对应的官方 `codex-cli 0.178.0` HTTP TLS 指纹画像（纯 Rust 零 C 依赖）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum HttpTlsProfile {
    /// Linux 官方二进制内嵌 OpenSSL 3.5（实机抓包基线 `ja3_md5 = 0b85eb0d4981e69064e40753e4f0ac5f`，TLS 1.3+1.2）。
    #[default]
    LinuxOpenSsl35,
    /// Windows 官方二进制调用系统 SChannel（实机 `codex.exe 0.178.0` 抓包基线 `ja3_md5 = 6a5d235ee78c6aede6a61448b4e9ff1e`，纯 TLS 1.2）。
    WindowsSchannel,
    /// macOS 官方二进制调用 `rust-native-tls` -> `security-framework` / `SecureTransport`（`coreTLS` 官方源码基线，纯 TLS 1.2）。
    MacOsSecureTransport,
}

impl HttpTlsProfile {
    pub fn from_runtime_os(runtime_os: &str) -> Self {
        match runtime_os.trim().to_ascii_lowercase().as_str() {
            "windows" => Self::WindowsSchannel,
            "macos" => Self::MacOsSecureTransport,
            _ => Self::LinuxOpenSsl35,
        }
    }

    /// 生成各平台默认 TLS 栈（Linux OpenSSL 3.5 / Windows SChannel / macOS SecureTransport）的精确 `ClientHello` 画像。
    ///
    /// 安全说明（B19 审计记录）：为了与 Cloudflare/OpenAI 实测 JA3 字节级对齐，画像中通告了宿主原生 TLS 栈的完整套件/组/签名表，
    /// 其中部分旧式套件（如 DHE/CBC/RSA-KEX）并未由底层 `aws-lc-rs` 实现；
    /// `vendor/rustls/src/client/hs.rs:815-826` 会在 ServerHello 命中未实现套件时严格 `HandshakeFailure` fail-closed，
    /// 绝不静默降级或绕过校验。对 OpenAI/Cloudflare 现代边缘（优先协商 TLS 1.3 / ECDHE-GCM）恒定命中已实现套件。
    pub(crate) fn client_hello_profile(self) -> ClientHelloProfile {
        match self {
            Self::LinuxOpenSsl35 => ClientHelloProfile {
                initial_record_version: ProtocolVersion::TLSv1_0,
                cipher_suites: [
                    0x1302, 0x1303, 0x1301, 0xc02c, 0xc030, 0x009f, 0xcca9, 0xcca8, 0xccaa,
                    0xc02b, 0xc02f, 0x009e, 0xc024, 0xc028, 0x006b, 0xc023, 0xc027, 0x0067,
                    0xc00a, 0xc014, 0x0039, 0xc009, 0xc013, 0x0033, 0x009d, 0x009c, 0x003d,
                    0x003c, 0x0035, 0x002f,
                ]
                .into_iter()
                .map(CipherSuite::from)
                .collect(),
                named_groups: [
                    0x11ec, 0x001d, 0x0017, 0x001e, 0x0018, 0x0019, 0x0100, 0x0101,
                ]
                .into_iter()
                .map(NamedGroup::from)
                .collect(),
                signature_schemes: [
                    0x0905, 0x0906, 0x0904, 0x0403, 0x0503, 0x0603, 0x0807, 0x0808, 0x081a,
                    0x081b, 0x081c, 0x0809, 0x080a, 0x080b, 0x0804, 0x0805, 0x0806, 0x0401,
                    0x0501, 0x0601, 0x0303, 0x0301, 0x0302, 0x0402, 0x0502, 0x0602,
                ]
                .into_iter()
                .map(SignatureScheme::from)
                .collect(),
                extension_order: vec![
                    ExtensionType::RenegotiationInfo,
                    ExtensionType::ServerName,
                    ExtensionType::ECPointFormats,
                    ExtensionType::EllipticCurves,
                    ExtensionType::SessionTicket,
                    ExtensionType::EncryptThenMac,
                    ExtensionType::ExtendedMasterSecret,
                    ExtensionType::SignatureAlgorithms,
                    ExtensionType::SupportedVersions,
                    ExtensionType::PSKKeyExchangeModes,
                    ExtensionType::KeyShare,
                ],
                omit_supported_versions_on_tls12: false,
                include_status_request: false,
                include_renegotiation_info: true,
                include_encrypt_then_mac: true,
                include_sct: false,
                include_empty_session_ticket: true,
            },
            Self::WindowsSchannel => ClientHelloProfile {
                initial_record_version: ProtocolVersion::TLSv1_2,
                cipher_suites: [
                    0xc02c, 0xc02b, 0xc030, 0xc02f, 0xc024, 0xc023, 0xc028, 0xc027, 0xc00a,
                    0xc009, 0xc014, 0xc013, 0x009d, 0x009c, 0x003d, 0x003c, 0x0035, 0x002f,
                ]
                .into_iter()
                .map(CipherSuite::from)
                .collect(),
                named_groups: [0x001d, 0x0017, 0x0018]
                    .into_iter()
                    .map(NamedGroup::from)
                    .collect(),
                signature_schemes: [
                    0x0804, 0x0805, 0x0806, 0x0401, 0x0501, 0x0201, 0x0403, 0x0503, 0x0203,
                    0x0202, 0x0601, 0x0603,
                ]
                .into_iter()
                .map(SignatureScheme::from)
                .collect(),
                extension_order: vec![
                    ExtensionType::ServerName,
                    ExtensionType::EllipticCurves,
                    ExtensionType::ECPointFormats,
                    ExtensionType::SignatureAlgorithms,
                    ExtensionType::SessionTicket,
                    ExtensionType::ExtendedMasterSecret,
                    ExtensionType::RenegotiationInfo,
                ],
                omit_supported_versions_on_tls12: true,
                include_status_request: false,
                include_renegotiation_info: true,
                include_encrypt_then_mac: false,
                include_sct: false,
                include_empty_session_ticket: true,
            },
            Self::MacOsSecureTransport => ClientHelloProfile {
                initial_record_version: ProtocolVersion::TLSv1_0,
                cipher_suites: [
                    0x00ff, 0xc02c, 0xc02b, 0xc024, 0xc023, 0xc00a, 0xc009, 0xcca9, 0xc030,
                    0xc02f, 0xc028, 0xc027, 0xc014, 0xc013, 0xcca8, 0x009d, 0x009c, 0x003d,
                    0x003c, 0x0035, 0x002f,
                ]
                .into_iter()
                .map(CipherSuite::from)
                .collect(),
                named_groups: [0x001d, 0x0017, 0x0018, 0x0019]
                    .into_iter()
                    .map(NamedGroup::from)
                    .collect(),
                signature_schemes: [
                    0x0403, 0x0804, 0x0401, 0x0503, 0x0203, 0x0805, 0x0501, 0x0806, 0x0601,
                    0x0201,
                ]
                .into_iter()
                .map(SignatureScheme::from)
                .collect(),
                extension_order: vec![
                    ExtensionType::ServerName,
                    ExtensionType::EllipticCurves,
                    ExtensionType::ECPointFormats,
                    ExtensionType::SignatureAlgorithms,
                    ExtensionType::StatusRequest,
                    ExtensionType::SCT,
                    ExtensionType::ExtendedMasterSecret,
                ],
                omit_supported_versions_on_tls12: true,
                include_status_request: true,
                include_renegotiation_info: false,
                include_encrypt_then_mac: false,
                include_sct: true,
                include_empty_session_ticket: false,
            },
        }
    }
}

pub(crate) trait AsyncIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T> AsyncIo for T where T: AsyncRead + AsyncWrite + Send + Unpin {}

/// 在底层流前挂一段已预读但尚未消费的字节，避免解析 CONNECT / 101 响应头时丢弃紧随其后的首包数据。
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
            .ok_or_else(|| TransportError::Url("目标缺少主机名".to_owned()))?;
        // `Url::host_str()` 对 IPv6 字面量保留 `[...]` 方括号，而 rustls `ServerName::try_from`
        // 要求无括号的裸 IPv6 地址；这里统一存裸主机名，仅在拼 authority / Host 头时加括号。
        let host = raw_host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(raw_host)
            .to_owned();
        let port = url.port_or_known_default().ok_or_else(|| {
            TransportError::Url(format!("目标协议没有默认端口：{}", url.scheme()))
        })?;
        Ok(Self {
            scheme: url.scheme().to_ascii_lowercase(),
            host,
            port,
        })
    }

    /// 供 TCP 建连与 HTTP CONNECT 使用的完整 `host:port`（始终含端口）。
    pub(crate) fn connect_authority(&self) -> String {
        format!("{}:{}", self.formatted_host(), self.port)
    }

    /// 供 HTTP `Host` 头与 HTTP/2 `:authority` 使用的值：按 RFC 9110 §7.2 省略默认端口（443/80）。
    pub(crate) fn host_header(&self) -> String {
        if self.is_default_port() {
            self.formatted_host()
        } else {
            self.connect_authority()
        }
    }

    pub(crate) fn is_default_port(&self) -> bool {
        matches!(
            (self.scheme.as_str(), self.port),
            ("https" | "wss", 443) | ("http" | "ws", 80)
        )
    }

    fn formatted_host(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ProxyEndpoint {
    pub(crate) url: Url,
    pub(crate) destination: Destination,
    pub(crate) tls: bool,
}

impl ProxyEndpoint {
    pub(crate) fn from_config(config: &TransportConfig) -> Result<Option<Self>, TransportError> {
        let Some(raw) = config.proxy_url.as_deref() else {
            return Ok(None);
        };
        let url = Url::parse(raw).map_err(|error| TransportError::Url(error.to_string()))?;
        let tls = match url.scheme() {
            "http" => false,
            "https" => true,
            scheme => {
                return Err(TransportError::Url(format!(
                    "不支持的 CONNECT 代理协议：{scheme}"
                )));
            }
        };
        let destination = Destination::from_url(&url)?;
        Ok(Some(Self {
            url,
            destination,
            tls,
        }))
    }
}

pub(crate) async fn connect_tcp(destination: &Destination) -> Result<TcpStream, TransportError> {
    let stream = TcpStream::connect(destination.connect_authority()).await?;
    stream.set_nodelay(true)?;
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    let _ = SockRef::from(&stream).set_tcp_keepalive(&keepalive);
    Ok(stream)
}

fn base_root_certs() -> Result<RootCertStore, TransportError> {
    static BASE: OnceLock<Result<RootCertStore, String>> = OnceLock::new();
    let cached = BASE.get_or_init(|| {
        let native = rustls_native_certs::load_native_certs();
        let mut roots = RootCertStore::empty();
        for certificate in native.certs {
            let _ = roots.add(certificate);
        }
        if roots.is_empty() && !native.errors.is_empty() {
            return Err(native.errors[0].to_string());
        }
        Ok(roots)
    });
    cached.clone().map_err(TransportError::Tls)
}

pub(crate) fn build_rustls_config(
    ca_certificate: Option<&Path>,
    alpn_protocols: &[&[u8]],
) -> Result<Arc<ClientConfig>, TransportError> {
    let mut roots = base_root_certs()?;
    if let Some(path) = ca_certificate {
        add_rustls_ca(&mut roots, path)?;
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| TransportError::Tls(error.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn_protocols.iter().map(|proto| proto.to_vec()).collect();
    Ok(Arc::new(config))
}

/// 构造按账号 OS 对齐官方 `codex-cli 0.178.0` `reqwest + native-tls`（空 ALPN / HTTP/1.1）的 HTTP TLS 配置。
pub(crate) fn build_http_rustls_config(
    ca_certificate: Option<&Path>,
    profile: HttpTlsProfile,
) -> Result<Arc<ClientConfig>, TransportError> {
    let mut roots = base_root_certs()?;
    if let Some(path) = ca_certificate {
        add_rustls_ca(&mut roots, path)?;
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let versions: &[&rustls::SupportedProtocolVersion] = match profile {
        HttpTlsProfile::LinuxOpenSsl35 => &[&rustls::version::TLS13, &rustls::version::TLS12],
        HttpTlsProfile::WindowsSchannel | HttpTlsProfile::MacOsSecureTransport => {
            &[&rustls::version::TLS12]
        }
    };
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .map_err(|error| TransportError::Tls(error.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = HTTP_ALPN.iter().map(|proto| proto.to_vec()).collect();
    config.client_hello_profile = Some(profile.client_hello_profile());
    Ok(Arc::new(config))
}

fn add_rustls_ca(roots: &mut RootCertStore, path: &Path) -> Result<(), TransportError> {
    let bytes = std::fs::read(path)?;
    let mut reader = std::io::BufReader::new(bytes.as_slice());
    for certificate in rustls_pemfile::certs(&mut reader) {
        roots
            .add(certificate.map_err(|error| TransportError::Tls(error.to_string()))?)
            .map_err(|error| TransportError::Tls(error.to_string()))?;
    }
    Ok(())
}

/// 通过给定的 `ClientConfig` 建立 TLS 连接，并返回 `(TLS 流, 协商后的 ALPN)`。
pub(crate) async fn rustls_connect_with_config(
    stream: Box<dyn AsyncIo>,
    host: &str,
    tls_config: Arc<ClientConfig>,
) -> Result<(Box<dyn AsyncIo>, Option<Vec<u8>>), TransportError> {
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|error| TransportError::Tls(error.to_string()))?;
    let tls_stream = TlsConnector::from(tls_config)
        .connect(server_name, stream)
        .await
        .map_err(|error| TransportError::Tls(error.to_string()))?;
    let alpn = tls_stream
        .get_ref()
        .1
        .alpn_protocol()
        .map(|proto| proto.to_vec());
    Ok((Box::new(tls_stream), alpn))
}

/// 按 chunk 读取 HTTP 响应头（直到 `\r\n\r\n`），同时用 [`PrefixedIo`] 完整保留 `\r\n\r\n` 后的余量字节。
pub(crate) async fn read_http_head(
    mut stream: Box<dyn AsyncIo>,
    max_bytes: usize,
    eof_message: &str,
    too_large_message: &str,
) -> Result<(Vec<u8>, Box<dyn AsyncIo>), TransportError> {
    let mut response = Vec::with_capacity(1024);
    let mut buffer = [0_u8; 4096];
    let head_end = loop {
        if let Some(pos) = response.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Err(TransportError::Protocol(eof_message.to_owned()));
        }
        response.extend_from_slice(&buffer[..read]);
        if response.len() > max_bytes {
            return Err(TransportError::Protocol(too_large_message.to_owned()));
        }
    };
    let remainder = response.split_off(head_end);
    Ok((response, PrefixedIo::wrap(remainder, stream)))
}

pub(crate) async fn connect_tunnel(
    mut stream: Box<dyn AsyncIo>,
    target: &Destination,
    proxy: &ProxyEndpoint,
) -> Result<Box<dyn AsyncIo>, TransportError> {
    let authority = target.connect_authority();
    let mut request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\n"
    );
    if !proxy.url.username().is_empty() || proxy.url.password().is_some() {
        let username = percent_decode(proxy.url.username());
        let password = percent_decode(proxy.url.password().unwrap_or(""));
        let credentials = format!("{username}:{password}");
        request.push_str(&format!(
            "Proxy-Authorization: Basic {}\r\n",
            BASE64.encode(credentials.as_bytes())
        ));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;

    let (response, stream) = read_http_head(
        stream,
        16 * 1024,
        "CONNECT 代理在响应前关闭连接",
        "CONNECT 代理响应头过大",
    )
    .await?;
    let status = response
        .split(|byte| *byte == b' ')
        .nth(1)
        .and_then(|raw| std::str::from_utf8(raw).ok())
        .and_then(|raw| raw.parse::<u16>().ok());
    if status != Some(200) {
        return Err(TransportError::Protocol(format!(
            "CONNECT 代理返回状态 {status:?}"
        )));
    }
    Ok(stream)
}

/// 经可选 CONNECT 代理建立到目标的底层流（尚未做目标侧 TLS 握手）。
pub(crate) async fn dial_transport_stream(
    target: &Destination,
    proxy: Option<&ProxyEndpoint>,
    proxy_tls_config: Option<Arc<ClientConfig>>,
) -> Result<Box<dyn AsyncIo>, TransportError> {
    let tcp = connect_tcp(
        proxy
            .map(|proxy| &proxy.destination)
            .unwrap_or(target),
    )
    .await?;
    let stream: Box<dyn AsyncIo> = match proxy {
        Some(proxy) if proxy.tls => {
            let tls_cfg = proxy_tls_config.ok_or_else(|| {
                TransportError::Tls("HTTPS 代理缺少 TLS 配置".to_owned())
            })?;
            let (tls_stream, _) =
                rustls_connect_with_config(Box::new(tcp), &proxy.destination.host, tls_cfg).await?;
            tls_stream
        }
        _ => Box::new(tcp),
    };
    if let Some(proxy) = proxy {
        connect_tunnel(stream, target, proxy).await
    } else {
        Ok(stream)
    }
}

/// 生成密码学安全随机字节（直接复用 aws-lc-rs `SystemRandom`）。
pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N], TransportError> {
    let mut bytes = [0_u8; N];
    rustls::crypto::aws_lc_rs::default_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| TransportError::Tls("CSPRNG 生成随机字节失败".to_owned()))?;
    Ok(bytes)
}

pub(crate) fn percent_decode(input: &str) -> String {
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

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn host_header_omits_default_ports_and_keeps_custom_ports() {
        for (raw, expected_host, expected_connect) in [
            (
                "https://chatgpt.com/backend-api/codex/responses",
                "chatgpt.com",
                "chatgpt.com:443",
            ),
            (
                "wss://chatgpt.com/backend-api/codex/responses",
                "chatgpt.com",
                "chatgpt.com:443",
            ),
            (
                "https://auth.openai.com/oauth/token",
                "auth.openai.com",
                "auth.openai.com:443",
            ),
            (
                "https://chatgpt.com:443/backend-api/wham/usage",
                "chatgpt.com",
                "chatgpt.com:443",
            ),
            ("http://example.com/a", "example.com", "example.com:80"),
            ("ws://example.com/a", "example.com", "example.com:80"),
            (
                "https://127.0.0.1:8443/backend-api/codex/responses",
                "127.0.0.1:8443",
                "127.0.0.1:8443",
            ),
            (
                "wss://127.0.0.1:8443/backend-api/codex/responses",
                "127.0.0.1:8443",
                "127.0.0.1:8443",
            ),
            ("https://[::1]/path", "[::1]", "[::1]:443"),
            ("https://[::1]:8443/path", "[::1]:8443", "[::1]:8443"),
        ] {
            let url = Url::parse(raw).unwrap();
            let dest = Destination::from_url(&url).unwrap();
            assert_eq!(dest.host_header(), expected_host, "host_header for {raw}");
            assert_eq!(
                dest.connect_authority(),
                expected_connect,
                "connect_authority for {raw}"
            );
        }
    }

    #[test]
    fn percent_decode_handles_proxy_special_chars() {
        assert_eq!(percent_decode("user%40domain"), "user@domain");
        assert_eq!(percent_decode("p%3As%2Fw%25d%231"), "p:s/w%d#1");
        assert_eq!(percent_decode("plain-pass_123"), "plain-pass_123");
        assert_eq!(percent_decode("bad%ZZkeep"), "bad%ZZkeep");
    }

    #[tokio::test]
    async fn read_http_head_preserves_trailing_bytes_after_crlfcrlf() {
        let (client, mut server) = tokio::io::duplex(256);
        server
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\nTRAILING_BYTES")
            .await
            .unwrap();
        server.shutdown().await.unwrap();

        let (head, mut rest) =
            read_http_head(Box::new(client), 1024, "eof", "too large")
                .await
                .unwrap();
        assert_eq!(head, b"HTTP/1.1 200 Connection established\r\n\r\n");
        let mut tail = Vec::new();
        rest.read_to_end(&mut tail).await.unwrap();
        assert_eq!(tail, b"TRAILING_BYTES");
    }

    #[test]
    fn ipv6_destination_unbrackets_host_for_tls_server_name() {
        let url = Url::parse("https://[::1]:8443/backend-api/codex/responses").unwrap();
        let dest = Destination::from_url(&url).unwrap();
        assert_eq!(dest.host, "::1");
        assert_eq!(dest.host_header(), "[::1]:8443");
        assert_eq!(dest.connect_authority(), "[::1]:8443");
        let server_name = ServerName::try_from(dest.host.clone())
            .expect("裸 IPv6 地址必须能合法构造成 rustls ServerName");
        assert!(matches!(server_name, ServerName::IpAddress(_)));

        let default_port_url = Url::parse("https://[2001:db8::1]/path").unwrap();
        let default_dest = Destination::from_url(&default_port_url).unwrap();
        assert_eq!(default_dest.host, "2001:db8::1");
        assert_eq!(default_dest.host_header(), "[2001:db8::1]");
        assert_eq!(default_dest.connect_authority(), "[2001:db8::1]:443");
        assert!(ServerName::try_from(default_dest.host).is_ok());
    }

    #[test]
    fn proxy_connect_tls_config_advertises_only_http11() {
        let cfg = build_rustls_config(None, PROXY_CONNECT_ALPN).unwrap();
        assert_eq!(cfg.alpn_protocols, vec![b"http/1.1".to_vec()]);
    }

    #[derive(Debug)]
    struct ParsedClientHello {
        record_version: u16,
        record_len: usize,
        client_version: u16,
        session_id_len: usize,
        ciphers: Vec<u16>,
        extensions: Vec<(u16, Vec<u8>)>,
        alpn: Vec<String>,
        supported_groups: Vec<u16>,
        ec_point_formats: Vec<u8>,
        signature_algorithms: Vec<u16>,
        supported_versions: Option<Vec<u16>>,
        key_shares: Option<Vec<(u16, usize)>>,
        psk_modes: Option<Vec<u8>>,
        ja3_str: String,
        ja3_md5: String,
    }

    fn md5_hex(data: &[u8]) -> String {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14,
            20, 5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11,
            16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        const K: [u32; 64] = [
            0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
            0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
            0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
            0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
            0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
            0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
            0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
            0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
            0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
            0xeb86d391,
        ];
        let mut msg = data.to_vec();
        let bit_len = (data.len() as u64).wrapping_mul(8);
        msg.push(0x80);
        while msg.len() % 64 != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_le_bytes());

        let (mut a0, mut b0, mut c0, mut d0) = (
            0x67452301_u32,
            0xefcdab89_u32,
            0x98badcfe_u32,
            0x10325476_u32,
        );
        for chunk in msg.as_chunks::<64>().0 {
            let mut m = [0_u32; 16];
            for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
                m[i] = u32::from_le_bytes(*word);
            }
            let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
            for i in 0..64 {
                let (f, g) = match i {
                    0..=15 => ((b & c) | ((!b) & d), i),
                    16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                    32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                    _ => (c ^ (b | (!d)), (7 * i) % 16),
                };
                let tmp = d;
                d = c;
                c = b;
                b = b.wrapping_add(
                    a.wrapping_add(f)
                        .wrapping_add(K[i])
                        .wrapping_add(m[g])
                        .rotate_left(S[i]),
                );
                a = tmp;
            }
            a0 = a0.wrapping_add(a);
            b0 = b0.wrapping_add(b);
            c0 = c0.wrapping_add(c);
            d0 = d0.wrapping_add(d);
        }
        let mut digest = [0_u8; 16];
        digest[0..4].copy_from_slice(&a0.to_le_bytes());
        digest[4..8].copy_from_slice(&b0.to_le_bytes());
        digest[8..12].copy_from_slice(&c0.to_le_bytes());
        digest[12..16].copy_from_slice(&d0.to_le_bytes());
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn parse_client_hello(raw: &[u8]) -> ParsedClientHello {
        assert!(raw.len() >= 9 && raw[0] == 0x16, "not a TLS Handshake record");
        let record_version = u16::from_be_bytes([raw[1], raw[2]]);
        let record_len = u16::from_be_bytes([raw[3], raw[4]]) as usize;
        let rec = &raw[5..5 + record_len];
        assert_eq!(rec[0], 0x01, "not ClientHello");
        let hs_len = ((rec[1] as usize) << 16) | ((rec[2] as usize) << 8) | (rec[3] as usize);
        let body = &rec[4..4 + hs_len];

        let client_version = u16::from_be_bytes([body[0], body[1]]);
        let mut pos = 34;
        let session_id_len = body[pos] as usize;
        pos += 1 + session_id_len;

        let ciphers_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
        pos += 2;
        let mut ciphers = Vec::with_capacity(ciphers_len / 2);
        for pair in body[pos..pos + ciphers_len].as_chunks::<2>().0 {
            ciphers.push(u16::from_be_bytes(*pair));
        }
        pos += ciphers_len;

        let comp_len = body[pos] as usize;
        pos += 1 + comp_len;

        let exts_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
        pos += 2;
        let exts_end = pos + exts_len;

        let mut extensions = Vec::new();
        let mut alpn = Vec::new();
        let mut supported_groups = Vec::new();
        let mut ec_point_formats = Vec::new();
        let mut signature_algorithms = Vec::new();
        let mut supported_versions = None;
        let mut key_shares = None;
        let mut psk_modes = None;

        while pos < exts_end {
            let ext_type = u16::from_be_bytes([body[pos], body[pos + 1]]);
            let ext_len = u16::from_be_bytes([body[pos + 2], body[pos + 3]]) as usize;
            let ext_data = body[pos + 4..pos + 4 + ext_len].to_vec();
            pos += 4 + ext_len;
            match ext_type {
                0x0010 => {
                    let list_len = u16::from_be_bytes([ext_data[0], ext_data[1]]) as usize;
                    let mut p = 2;
                    while p < 2 + list_len {
                        let l = ext_data[p] as usize;
                        p += 1;
                        alpn.push(String::from_utf8_lossy(&ext_data[p..p + l]).into_owned());
                        p += l;
                    }
                }
                0x000a => {
                    let list_len = u16::from_be_bytes([ext_data[0], ext_data[1]]) as usize;
                    for pair in ext_data[2..2 + list_len].as_chunks::<2>().0 {
                        supported_groups.push(u16::from_be_bytes(*pair));
                    }
                }
                0x000b => {
                    let list_len = ext_data[0] as usize;
                    ec_point_formats.extend_from_slice(&ext_data[1..1 + list_len]);
                }
                0x000d => {
                    let list_len = u16::from_be_bytes([ext_data[0], ext_data[1]]) as usize;
                    for pair in ext_data[2..2 + list_len].as_chunks::<2>().0 {
                        signature_algorithms.push(u16::from_be_bytes(*pair));
                    }
                }
                0x002b => {
                    let list_len = ext_data[0] as usize;
                    let mut vers = Vec::new();
                    for pair in ext_data[1..1 + list_len].as_chunks::<2>().0 {
                        vers.push(u16::from_be_bytes(*pair));
                    }
                    supported_versions = Some(vers);
                }
                0x002d => {
                    let list_len = ext_data[0] as usize;
                    psk_modes = Some(ext_data[1..1 + list_len].to_vec());
                }
                0x0033 => {
                    let list_len = u16::from_be_bytes([ext_data[0], ext_data[1]]) as usize;
                    let mut p = 2;
                    let mut ks = Vec::new();
                    while p < 2 + list_len {
                        let grp = u16::from_be_bytes([ext_data[p], ext_data[p + 1]]);
                        let kl = u16::from_be_bytes([ext_data[p + 2], ext_data[p + 3]]) as usize;
                        ks.push((grp, kl));
                        p += 4 + kl;
                    }
                    key_shares = Some(ks);
                }
                _ => {}
            }
            extensions.push((ext_type, ext_data));
        }

        let join_u16 = |items: &[u16]| {
            items
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join("-")
        };
        let join_u8 = |items: &[u8]| {
            items
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join("-")
        };
        let ext_ids: Vec<u16> = extensions.iter().map(|(t, _)| *t).collect();
        let ja3_str = format!(
            "{},{},{},{},{}",
            client_version,
            join_u16(&ciphers),
            join_u16(&ext_ids),
            join_u16(&supported_groups),
            join_u8(&ec_point_formats),
        );
        let ja3_md5 = md5_hex(ja3_str.as_bytes());
        ParsedClientHello {
            record_version,
            record_len,
            client_version,
            session_id_len,
            ciphers,
            extensions,
            alpn,
            supported_groups,
            ec_point_formats,
            signature_algorithms,
            supported_versions,
            key_shares,
            psk_modes,
            ja3_str,
            ja3_md5,
        }
    }

    async fn capture_client_hello(tls_config: Arc<ClientConfig>, host: &str) -> ParsedClientHello {
        let (client, mut server) = tokio::io::duplex(8192);
        let host_owned = host.to_owned();
        let client_task = tokio::spawn(async move {
            let _ = rustls_connect_with_config(Box::new(client), &host_owned, tls_config).await;
        });
        let mut header = [0_u8; 5];
        server.read_exact(&mut header).await.unwrap();
        let len = u16::from_be_bytes([header[3], header[4]]) as usize;
        let mut record = Vec::with_capacity(5 + len);
        record.extend_from_slice(&header);
        record.resize(5 + len, 0);
        server.read_exact(&mut record[5..]).await.unwrap();
        drop(server);
        let _ = client_task.await;
        parse_client_hello(&record)
    }

    #[tokio::test]
    async fn http_tls_profiles_match_official_01780_client_hello_bytes_and_ja3() {
        // 1) Linux OpenSSL 3.5 — 100% 实机抓包逐字节对齐（yjh-jph codex-cli 0.178.0）
        let linux_cfg = build_http_rustls_config(None, HttpTlsProfile::LinuxOpenSsl35).unwrap();
        let linux_ch = capture_client_hello(linux_cfg, "chatgpt.com").await;
        assert_eq!(linux_ch.record_version, 0x0301);
        assert_eq!(
            linux_ch.record_len, 1537,
            "Linux OpenSSL 3.5 ClientHello 必须精确 1537 字节"
        );
        assert_eq!(linux_ch.client_version, 0x0303);
        assert_eq!(linux_ch.session_id_len, 32);
        assert!(linux_ch.alpn.is_empty(), "HTTP 必须空 ALPN");
        assert_eq!(linux_ch.ciphers.len(), 30);
        assert_eq!(
            linux_ch.extensions.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            vec![0xff01, 0x0000, 0x000b, 0x000a, 0x0023, 0x0016, 0x0017, 0x000d, 0x002b, 0x002d, 0x0033]
        );
        assert_eq!(linux_ch.extensions[0], (0xff01, vec![0x00]));
        assert_eq!(linux_ch.extensions[4], (0x0023, vec![]));
        assert_eq!(linux_ch.extensions[5], (0x0016, vec![]));
        assert_eq!(linux_ch.extensions[6], (0x0017, vec![]));
        assert_eq!(linux_ch.ec_point_formats, vec![0x00]);
        assert_eq!(
            linux_ch.supported_groups,
            vec![0x11ec, 0x001d, 0x0017, 0x001e, 0x0018, 0x0019, 0x0100, 0x0101]
        );
        assert_eq!(
            linux_ch.key_shares,
            Some(vec![(0x11ec, 1216), (0x001d, 32)])
        );
        assert_eq!(linux_ch.signature_algorithms.len(), 26);
        assert_eq!(
            &linux_ch.signature_algorithms[..3],
            &[0x0905, 0x0906, 0x0904],
            "OpenSSL 3.5 ML-DSA 签名算法前 3 项"
        );
        assert_eq!(linux_ch.supported_versions, Some(vec![0x0304, 0x0303]));
        assert_eq!(linux_ch.psk_modes, Some(vec![1]));
        assert_eq!(
            linux_ch.ja3_str,
            "771,4866-4867-4865-49196-49200-159-52393-52392-52394-49195-49199-158-49188-49192-107-49187-49191-103-49162-49172-57-49161-49171-51-157-156-61-60-53-47,65281-0-11-10-35-22-23-13-43-45-51,4588-29-23-30-24-25-256-257,0"
        );
        assert_eq!(linux_ch.ja3_md5, "0b85eb0d4981e69064e40753e4f0ac5f");

        // 2) Windows 11 SChannel — 100% 实机 codex.exe 0.178.0 抓包逐字节对齐
        let win_cfg = build_http_rustls_config(None, HttpTlsProfile::WindowsSchannel).unwrap();
        let win_ch = capture_client_hello(win_cfg, "chatgpt.com").await;
        assert_eq!(win_ch.record_version, 0x0303);
        assert_eq!(
            win_ch.record_len, 162,
            "Windows 11 SChannel ClientHello 必须精确 162 字节"
        );
        assert_eq!(win_ch.client_version, 0x0303);
        assert_eq!(win_ch.session_id_len, 0);
        assert!(win_ch.alpn.is_empty());
        assert_eq!(win_ch.supported_versions, None);
        assert_eq!(win_ch.key_shares, None);
        assert_eq!(win_ch.psk_modes, None);
        assert_eq!(win_ch.ciphers.len(), 18);
        assert_eq!(
            win_ch.extensions.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            vec![0x0000, 0x000a, 0x000b, 0x000d, 0x0023, 0x0017, 0xff01]
        );
        assert_eq!(win_ch.extensions[6], (0xff01, vec![0x00]));
        assert_eq!(win_ch.ec_point_formats, vec![0x00]);
        assert_eq!(win_ch.supported_groups, vec![0x001d, 0x0017, 0x0018]);
        assert_eq!(win_ch.signature_algorithms.len(), 12);
        assert_eq!(
            win_ch.ja3_str,
            "771,49196-49195-49200-49199-49188-49187-49192-49191-49162-49161-49172-49171-157-156-61-60-53-47,0-10-11-13-35-23-65281,29-23-24,0"
        );
        assert_eq!(win_ch.ja3_md5, "6a5d235ee78c6aede6a61448b4e9ff1e");

        // 3) macOS SecureTransport — 对齐 Apple Security + coreTLS 官方源码基线（纯 TLS 1.2，空 ALPN）
        let mac_cfg =
            build_http_rustls_config(None, HttpTlsProfile::MacOsSecureTransport).unwrap();
        let mac_ch = capture_client_hello(mac_cfg, "chatgpt.com").await;
        assert_eq!(mac_ch.record_version, 0x0301);
        assert_eq!(mac_ch.client_version, 0x0303);
        assert_eq!(mac_ch.session_id_len, 0);
        assert!(mac_ch.alpn.is_empty());
        assert_eq!(mac_ch.supported_versions, None);
        assert_eq!(mac_ch.key_shares, None);
        assert_eq!(mac_ch.ciphers.len(), 21);
        assert_eq!(
            mac_ch.ciphers[0], 0x00ff,
            "Apple coreTLS 必须把 TLS_EMPTY_RENEGOTIATION_INFO_SCSV 放首位"
        );
        assert_eq!(
            mac_ch.extensions.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            vec![0x0000, 0x000a, 0x000b, 0x000d, 0x0005, 0x0012, 0x0017]
        );
        assert_eq!(mac_ch.ec_point_formats, vec![0x00]);
        assert_eq!(mac_ch.supported_groups, vec![0x001d, 0x0017, 0x0018, 0x0019]);

        // 4) WS 默认栈保持原版 rustls 0.23.46 + aws-lc-rs 后量子栈，零污染
        let ws_cfg = build_rustls_config(None, WS_ALPN).unwrap();
        let ws_ch = capture_client_hello(ws_cfg, "chatgpt.com").await;
        assert!(ws_ch.alpn.is_empty());
        assert_eq!(ws_ch.supported_versions, Some(vec![0x0304, 0x0303]));
        assert_eq!(ws_ch.key_shares, Some(vec![(0x11ec, 1216), (0x001d, 32)]));
    }

    #[tokio::test]
    async fn all_http_tls_profiles_complete_real_tls_handshakes_and_resumption() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use rustls::ServerConfig;
        use tokio_rustls_aws::TlsAcceptor;

        let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["chatgpt.com".to_owned()])
            .unwrap()
            .self_signed(&key_pair)
            .unwrap();
        let cert_der = CertificateDer::from(cert.der().to_vec());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));

        let ca_path = std::env::temp_dir().join(format!(
            "gw-codex-tls-profile-ca-{}.pem",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&ca_path, cert.pem()).unwrap();

        let make_acceptor = |versions: &[&'static rustls::SupportedProtocolVersion]| {
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let mut srv_cfg = ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(versions)
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert_der.clone()], key_der.clone_key())
                .unwrap();
            srv_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            TlsAcceptor::from(Arc::new(srv_cfg))
        };

        let tls13_acceptor = make_acceptor(&[&rustls::version::TLS13]);
        let tls12_acceptor = make_acceptor(&[&rustls::version::TLS12]);

        let roundtrip = |client_cfg: Arc<ClientConfig>,
                         acceptor: TlsAcceptor,
                         expected_ver: ProtocolVersion| async move {
            let (client_io, server_io) = tokio::io::duplex(32 * 1024);
            let srv = tokio::spawn(async move {
                let mut s = acceptor.accept(server_io).await.unwrap();
                let ver = s.get_ref().1.protocol_version().unwrap();
                let srv_alpn = s.get_ref().1.alpn_protocol().map(|p| p.to_vec());
                let mut buf = [0_u8; 64];
                let n = s.read(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], b"GET /ok HTTP/1.1\r\nHost: chatgpt.com\r\n\r\n");
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
                    .await
                    .unwrap();
                s.flush().await.unwrap();
                s.shutdown().await.unwrap();
                (ver, srv_alpn)
            });

            let (mut tls_stream, client_alpn) =
                rustls_connect_with_config(Box::new(client_io), "chatgpt.com", client_cfg)
                    .await
                    .unwrap();
            assert_eq!(client_alpn, None, "空 ALPN 不得协商出 h2");
            tls_stream
                .write_all(b"GET /ok HTTP/1.1\r\nHost: chatgpt.com\r\n\r\n")
                .await
                .unwrap();
            tls_stream.flush().await.unwrap();
            let mut resp = Vec::new();
            tls_stream.read_to_end(&mut resp).await.unwrap();
            assert_eq!(resp, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");

            let (ver, srv_alpn) = srv.await.unwrap();
            assert_eq!(ver, expected_ver);
            assert_eq!(srv_alpn, None);
        };

        // 1) Linux OpenSSL 3.5：TLS 1.3 首次握手 + 二次 PSK 票据恢复 + TLS 1.2 回退均通过真实加密收发
        let linux_cfg =
            build_http_rustls_config(Some(&ca_path), HttpTlsProfile::LinuxOpenSsl35).unwrap();
        roundtrip(
            Arc::clone(&linux_cfg),
            tls13_acceptor.clone(),
            ProtocolVersion::TLSv1_3,
        )
        .await;
        roundtrip(
            Arc::clone(&linux_cfg),
            tls13_acceptor.clone(),
            ProtocolVersion::TLSv1_3,
        )
        .await;
        roundtrip(
            Arc::clone(&linux_cfg),
            tls12_acceptor.clone(),
            ProtocolVersion::TLSv1_2,
        )
        .await;

        // 2) Windows 11 SChannel：纯 TLS 1.2 首次握手 + 二次票据恢复
        let win_cfg =
            build_http_rustls_config(Some(&ca_path), HttpTlsProfile::WindowsSchannel).unwrap();
        roundtrip(
            Arc::clone(&win_cfg),
            tls12_acceptor.clone(),
            ProtocolVersion::TLSv1_2,
        )
        .await;
        roundtrip(
            Arc::clone(&win_cfg),
            tls12_acceptor.clone(),
            ProtocolVersion::TLSv1_2,
        )
        .await;

        // 3) macOS SecureTransport：纯 TLS 1.2 首次握手 + 二次握手
        let mac_cfg =
            build_http_rustls_config(Some(&ca_path), HttpTlsProfile::MacOsSecureTransport).unwrap();
        roundtrip(
            Arc::clone(&mac_cfg),
            tls12_acceptor.clone(),
            ProtocolVersion::TLSv1_2,
        )
        .await;
        roundtrip(
            Arc::clone(&mac_cfg),
            tls12_acceptor.clone(),
            ProtocolVersion::TLSv1_2,
        )
        .await;

        // 4) WS 原版 rustls 栈仍可正常完成 TLS 1.3 加密收发
        let ws_cfg = build_rustls_config(Some(&ca_path), WS_ALPN).unwrap();
        roundtrip(ws_cfg, tls13_acceptor, ProtocolVersion::TLSv1_3).await;

        let _ = std::fs::remove_file(&ca_path);
    }
}
