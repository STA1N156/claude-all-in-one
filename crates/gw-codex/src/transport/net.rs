// 来源：openai/codex websocket-client/src/dialer.rs、http-client/src/custom_ca.rs，tag rust-v0.170.0。
// 已修改：删除环境代理和全局 provider，按账号显式传入代理、CA 和独立 aws-lc-rs provider；HTTP 分支使用独立 OpenSSL。

use std::path::Path;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use rustls_aws as rustls;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls_aws::TlsConnector;
use url::Url;

use super::{TransportConfig, TransportError};

pub(crate) trait AsyncIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T> AsyncIo for T where T: AsyncRead + AsyncWrite + Send + Unpin {}

#[derive(Clone, Debug)]
pub(crate) struct Destination {
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl Destination {
    pub(crate) fn from_url(url: &Url) -> Result<Self, TransportError> {
        let host = url
            .host_str()
            .ok_or_else(|| TransportError::Url("目标缺少主机名".to_owned()))?;
        let port = url.port_or_known_default().ok_or_else(|| {
            TransportError::Url(format!("目标协议没有默认端口：{}", url.scheme()))
        })?;
        Ok(Self {
            host: host.to_owned(),
            port,
        })
    }

    pub(crate) fn authority(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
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
    let stream = TcpStream::connect(destination.authority()).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

pub(crate) fn rustls_config(config: &TransportConfig) -> Result<Arc<ClientConfig>, TransportError> {
    let native = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    for certificate in native.certs {
        roots
            .add(certificate)
            .map_err(|error| TransportError::Tls(error.to_string()))?;
    }
    if roots.is_empty() && !native.errors.is_empty() {
        return Err(TransportError::Tls(native.errors[0].to_string()));
    }
    if let Some(path) = &config.ca_certificate {
        add_rustls_ca(&mut roots, path)?;
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| TransportError::Tls(error.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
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

pub(crate) async fn rustls_connect(
    stream: TcpStream,
    host: &str,
    config: &TransportConfig,
) -> Result<Box<dyn AsyncIo>, TransportError> {
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|error| TransportError::Tls(error.to_string()))?;
    let stream = TlsConnector::from(rustls_config(config)?)
        .connect(server_name, stream)
        .await
        .map_err(|error| TransportError::Tls(error.to_string()))?;
    Ok(Box::new(stream))
}

pub(crate) async fn rustls_connect_stream(
    stream: Box<dyn AsyncIo>,
    host: &str,
    config: &TransportConfig,
) -> Result<Box<dyn AsyncIo>, TransportError> {
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|error| TransportError::Tls(error.to_string()))?;
    let stream = TlsConnector::from(rustls_config(config)?)
        .connect(server_name, stream)
        .await
        .map_err(|error| TransportError::Tls(error.to_string()))?;
    Ok(Box::new(stream))
}

pub(crate) async fn openssl_connect(
    stream: TcpStream,
    host: &str,
    config: &TransportConfig,
) -> Result<Box<dyn AsyncIo>, TransportError> {
    let connector = native_tls_connector(config)?;
    let stream = tokio_native_tls::TlsConnector::from(connector)
        .connect(host, stream)
        .await
        .map_err(|error| TransportError::Tls(error.to_string()))?;
    Ok(Box::new(stream))
}

pub(crate) fn native_tls_connector(
    config: &TransportConfig,
) -> Result<native_tls::TlsConnector, TransportError> {
    let mut builder = native_tls::TlsConnector::builder();
    if let Some(path) = &config.ca_certificate {
        let certificate = native_tls::Certificate::from_pem(&std::fs::read(path)?)
            .map_err(|error| TransportError::Tls(error.to_string()))?;
        builder.add_root_certificate(certificate);
    }
    builder
        .build()
        .map_err(|error| TransportError::Tls(error.to_string()))
}

pub(crate) async fn connect_tunnel(
    stream: &mut Box<dyn AsyncIo>,
    target: &Destination,
    proxy: &ProxyEndpoint,
) -> Result<(), TransportError> {
    let authority = target.authority();
    let mut request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\n"
    );
    if !proxy.url.username().is_empty() {
        let credentials = format!(
            "{}:{}",
            proxy.url.username(),
            proxy.url.password().unwrap_or("")
        );
        request.push_str(&format!(
            "Proxy-Authorization: Basic {}\r\n",
            BASE64.encode(credentials.as_bytes())
        ));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;

    let mut response = Vec::new();
    let mut buffer = [0_u8; 1024];
    while !response.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Err(TransportError::Protocol(
                "CONNECT 代理在响应前关闭连接".to_owned(),
            ));
        }
        response.extend_from_slice(&buffer[..read]);
        if response.len() > 16 * 1024 {
            return Err(TransportError::Protocol(
                "CONNECT 代理响应头过大".to_owned(),
            ));
        }
    }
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
    Ok(())
}
