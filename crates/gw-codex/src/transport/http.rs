// 来源：openai/codex core/src/client.rs、http-client/src/custom_ca.rs，tag rust-v0.170.0。
// 已修改：不经 reqwest，使用 hyper 1 和 vendored OpenSSL，避免改变其他上游的 TLS 后端；代理和 CA 按账号显式传入。

use std::pin::Pin;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use http::{HeaderName, HeaderValue};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use tokio::time::timeout;
use url::Url;

use super::net::{
    connect_tcp, connect_tunnel, native_tls_connector, openssl_connect, AsyncIo, Destination,
    ProxyEndpoint,
};
use super::{TransportConfig, TransportError};

pub type HttpBodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, TransportError>> + Send>>;

pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: HttpBodyStream,
}

impl HttpResponse {
    pub fn turn_state(&self) -> Option<&str> {
        self.headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-codex-turn-state"))
            .map(|(_, value)| value.as_str())
    }

    pub async fn into_bytes(self) -> Result<Vec<u8>, TransportError> {
        let mut body = self.body;
        let mut output = Vec::new();
        while let Some(chunk) = body.next().await {
            output.extend_from_slice(&chunk?);
        }
        Ok(output)
    }
}

pub async fn post(
    url: &str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    config: &TransportConfig,
) -> Result<HttpResponse, TransportError> {
    request(http::Method::POST, url, headers, body, config).await
}

pub async fn get(
    url: &str,
    headers: Vec<(String, String)>,
    config: &TransportConfig,
) -> Result<HttpResponse, TransportError> {
    request(http::Method::GET, url, headers, Vec::new(), config).await
}

async fn request(
    method: http::Method,
    url: &str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    config: &TransportConfig,
) -> Result<HttpResponse, TransportError> {
    timeout(
        config.connect_timeout,
        request_inner(method, url, headers, body, config),
    )
    .await
    .map_err(|_| TransportError::Timeout)?
}

async fn request_inner(
    method: http::Method,
    url: &str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    config: &TransportConfig,
) -> Result<HttpResponse, TransportError> {
    let url = Url::parse(url).map_err(|error| TransportError::Url(error.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(TransportError::Url(
            "HTTP 目标必须使用 http/https".to_owned(),
        ));
    }
    let target = Destination::from_url(&url)?;
    let proxy = ProxyEndpoint::from_config(config)?;
    let tcp = connect_tcp(
        proxy
            .as_ref()
            .map(|proxy| &proxy.destination)
            .unwrap_or(&target),
    )
    .await?;
    let mut stream = match &proxy {
        Some(proxy) if proxy.tls => openssl_connect(tcp, &proxy.destination.host, config).await?,
        _ => Box::new(tcp) as Box<dyn AsyncIo>,
    };
    if let Some(proxy) = &proxy {
        connect_tunnel(&mut stream, &target, proxy).await?;
    }
    let stream = if url.scheme() == "https" {
        openssl_connect_stream(stream, &target.host, config).await?
    } else {
        stream
    };

    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|error| TransportError::Http(error.to_string()))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let body_len = body.len();
    let mut request = http::Request::new(Full::new(Bytes::from(body)));
    *request.method_mut() = method.clone();
    *request.uri_mut() = path
        .parse()
        .map_err(|error| TransportError::Url(format!("请求路径无效：{error}")))?;
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| TransportError::Protocol(error.to_string()))?;
        let value = HeaderValue::from_str(&value)
            .map_err(|error| TransportError::Protocol(error.to_string()))?;
        request.headers_mut().insert(name, value);
    }
    request.headers_mut().insert(
        http::header::HOST,
        HeaderValue::from_str(&target.authority())
            .map_err(|error| TransportError::Protocol(error.to_string()))?,
    );
    if method != http::Method::GET {
        request.headers_mut().insert(
            http::header::CONTENT_LENGTH,
            HeaderValue::from_str(&body_len.to_string())
                .map_err(|error| TransportError::Protocol(error.to_string()))?,
        );
    }
    let response = sender
        .send_request(request)
        .await
        .map_err(|error| TransportError::Http(error.to_string()))?;
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    let body = response
        .into_body()
        .into_data_stream()
        .map(|result| result.map_err(|error| TransportError::Http(error.to_string())));
    Ok(HttpResponse {
        status,
        headers,
        body: Box::pin(body),
    })
}

async fn openssl_connect_stream(
    stream: Box<dyn AsyncIo>,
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
