// 来源：openai/codex core/src/client.rs、http-client/src/custom_ca.rs，tag rust-v0.178.0。
// 已修改：移除 native-tls/OpenSSL，统一使用 vendored rustls-aws（HTTP_ALPN = []，与官方默认 native-tls 纯 HTTP/1.1 一致，
// 同时保留按账号隔离的 hyper 连接池与 H2 兼容路径）；补齐流式 zstd/gzip 解压、默认端口省略与分段超时。

use std::collections::HashMap;
use std::io::Write;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use http::{HeaderName, HeaderValue};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use parking_lot::Mutex;
use tokio::time::timeout;
use url::Url;

use super::net::{
    build_http_rustls_config, build_rustls_config, dial_transport_stream,
    rustls_connect_with_config, Destination, ProxyEndpoint, PROXY_CONNECT_ALPN,
};
use super::{resolve_account_state, AccountTransportState, TransportConfig, TransportError};

pub type HttpBodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, TransportError>> + Send>>;

const POOL_IDLE_TTL: Duration = Duration::from_secs(90);
const MAX_IDLE_H1_PER_ORIGIN: usize = 4;
const MAX_BUFFERED_BODY_BYTES: usize = 32 * 1024 * 1024;

type OriginKey = (String, String, u16);

#[derive(Default)]
pub(crate) struct AccountHttpPool {
    origins: Mutex<HashMap<OriginKey, OriginPool>>,
}

#[derive(Default)]
struct OriginPool {
    h2: Option<H2Entry>,
    h1: Vec<H1Entry>,
}

struct H2Entry {
    sender: hyper::client::conn::http2::SendRequest<Full<Bytes>>,
    last_used: Instant,
}

struct H1Entry {
    sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    last_used: Instant,
}

impl AccountHttpPool {
    fn take_h2(&self, origin: &OriginKey) -> Option<hyper::client::conn::http2::SendRequest<Full<Bytes>>> {
        let mut origins = self.origins.lock();
        let entry = origins.get_mut(origin)?;
        let h2 = entry.h2.as_mut()?;
        if h2.sender.is_closed() || h2.last_used.elapsed() >= POOL_IDLE_TTL {
            entry.h2 = None;
            return None;
        }
        h2.last_used = Instant::now();
        Some(h2.sender.clone())
    }

    fn store_h2(
        &self,
        origin: OriginKey,
        sender: hyper::client::conn::http2::SendRequest<Full<Bytes>>,
    ) {
        let mut origins = self.origins.lock();
        let entry = origins.entry(origin).or_default();
        // 并发冷启建连竞态保护：若槽位中已有健康且未过期的 H2 连接，不盲目覆写断流。
        if let Some(existing) = &entry.h2 {
            if !existing.sender.is_closed() && existing.last_used.elapsed() < POOL_IDLE_TTL {
                return;
            }
        }
        entry.h2 = Some(H2Entry {
            sender,
            last_used: Instant::now(),
        });
    }

    fn clear_h2(&self, origin: &OriginKey) {
        let mut origins = self.origins.lock();
        if let Some(entry) = origins.get_mut(origin) {
            entry.h2 = None;
        }
    }

    fn pop_h1(&self, origin: &OriginKey) -> Option<hyper::client::conn::http1::SendRequest<Full<Bytes>>> {
        let mut origins = self.origins.lock();
        let entry = origins.get_mut(origin)?;
        while let Some(candidate) = entry.h1.pop() {
            if !candidate.sender.is_closed() && candidate.last_used.elapsed() < POOL_IDLE_TTL {
                return Some(candidate.sender);
            }
        }
        None
    }

    fn push_h1(
        &self,
        origin: OriginKey,
        sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    ) {
        if sender.is_closed() {
            return;
        }
        let mut origins = self.origins.lock();
        let entry = origins.entry(origin).or_default();
        entry
            .h1
            .retain(|item| !item.sender.is_closed() && item.last_used.elapsed() < POOL_IDLE_TTL);
        if entry.h1.len() < MAX_IDLE_H1_PER_ORIGIN {
            entry.h1.push(H1Entry {
                sender,
                last_used: Instant::now(),
            });
        }
    }

    /// 主动清理所有已过期（超 TTL）或已关闭的 H2/H1 池化连接，终止空闲 H2 keepalive 任务。
    pub(crate) fn sweep_idle(&self) -> usize {
        self.sweep_idle_with_ttl(POOL_IDLE_TTL)
    }

    pub(crate) fn sweep_idle_with_ttl(&self, ttl: Duration) -> usize {
        let mut origins = self.origins.lock();
        let mut evicted = 0usize;
        origins.retain(|_, entry| {
            if let Some(h2) = &entry.h2 {
                if h2.sender.is_closed() || h2.last_used.elapsed() >= ttl {
                    entry.h2 = None;
                    evicted += 1;
                }
            }
            let before = entry.h1.len();
            entry
                .h1
                .retain(|item| !item.sender.is_closed() && item.last_used.elapsed() < ttl);
            evicted += before - entry.h1.len();
            entry.h2.is_some() || !entry.h1.is_empty()
        });
        evicted
    }

    #[cfg(test)]
    pub(crate) fn active_origin_count(&self) -> usize {
        self.origins.lock().len()
    }
}

pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: HttpBodyStream,
    body_read_timeout: Duration,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn turn_state(&self) -> Option<&str> {
        self.header("x-codex-turn-state")
    }

    pub fn cf_mitigated(&self) -> Option<&str> {
        self.header("cf-mitigated")
    }

    pub async fn into_bytes(self) -> Result<Vec<u8>, TransportError> {
        let read_timeout = self.body_read_timeout;
        self.into_bytes_with_timeout(read_timeout).await
    }

    pub async fn into_bytes_with_timeout(
        self,
        read_timeout: Duration,
    ) -> Result<Vec<u8>, TransportError> {
        let mut body = self.body;
        timeout(read_timeout, async move {
            let mut output = Vec::new();
            while let Some(chunk) = body.next().await {
                let chunk = chunk?;
                if output.len().saturating_add(chunk.len()) > MAX_BUFFERED_BODY_BYTES {
                    return Err(TransportError::Protocol(
                        "HTTP 响应体超过最大允许体积".to_owned(),
                    ));
                }
                output.extend_from_slice(&chunk);
            }
            Ok(output)
        })
        .await
        .map_err(|_| TransportError::Timeout)?
    }
}

pub async fn post(
    url: &str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    config: &TransportConfig,
) -> Result<HttpResponse, TransportError> {
    let state = resolve_account_state(config)?;
    request_with_state(http::Method::POST, url, headers, body, config, state).await
}

pub async fn get(
    url: &str,
    headers: Vec<(String, String)>,
    config: &TransportConfig,
) -> Result<HttpResponse, TransportError> {
    let state = resolve_account_state(config)?;
    request_with_state(http::Method::GET, url, headers, Vec::new(), config, state).await
}

enum HttpSender {
    H2(hyper::client::conn::http2::SendRequest<Full<Bytes>>),
    H1(hyper::client::conn::http1::SendRequest<Full<Bytes>>),
}

pub(crate) async fn request_with_state(
    method: http::Method,
    url: &str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    config: &TransportConfig,
    state: Option<Arc<AccountTransportState>>,
) -> Result<HttpResponse, TransportError> {
    let url = Url::parse(url).map_err(|error| TransportError::Url(error.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(TransportError::Url(
            "HTTP 目标必须使用 http/https".to_owned(),
        ));
    }
    let target = Destination::from_url(&url)?;
    let origin: OriginKey = (target.scheme.clone(), target.host.clone(), target.port);
    let cookie_header = state
        .as_ref()
        .and_then(|s| s.cookies.lock().cookie_header_for(&url));

    // 1. 优先复用池中已建立的 H2 / H1 连接（先 ready() 确认未失效再发包，绝不重复提交 POST）。
    let sender = match acquire_pooled_sender(state.as_deref(), &origin).await {
        Some(sender) => sender,
        None => {
            timeout(
                config.connect_timeout,
                dial_http_connection(&url, &target, &origin, config, state.as_deref()),
            )
            .await
            .map_err(|_| TransportError::ConnectTimeout)??
        }
    };

    let (response, return_h1) = match sender {
        HttpSender::H2(mut h2) => {
            let req = build_hyper_request(
                &method,
                &url,
                &target,
                headers,
                body,
                cookie_header.as_deref(),
                true,
            )?;
            let resp = timeout(config.ttfb_timeout, h2.send_request(req))
                .await
                .map_err(|_| TransportError::Timeout)?
                .map_err(|error| {
                    if let Some(s) = state.as_deref() {
                        s.http_pool.clear_h2(&origin);
                    }
                    // send_request 开始写出后发生的断连/重置无法确认上游是否已执行，按 RequestWritten 判 Unknown。
                    TransportError::RequestWritten(Box::new(TransportError::Http(
                        error.to_string(),
                    )))
                })?;
            (resp, None)
        }
        HttpSender::H1(mut h1) => {
            let req = build_hyper_request(
                &method,
                &url,
                &target,
                headers,
                body,
                cookie_header.as_deref(),
                false,
            )?;
            let resp = timeout(config.ttfb_timeout, h1.send_request(req))
                .await
                .map_err(|_| TransportError::Timeout)?
                .map_err(|error| {
                    TransportError::RequestWritten(Box::new(TransportError::Http(
                        error.to_string(),
                    )))
                })?;
            let close_requested = resp.headers().get(http::header::CONNECTION).is_some_and(|v| {
                v.to_str()
                    .is_ok_and(|s| s.to_ascii_lowercase().contains("close"))
            });
            let return_slot = if !close_requested {
                state.clone().map(|s| (s, origin.clone(), h1))
            } else {
                None
            };
            (resp, return_slot)
        }
    };

    let status = response.status().as_u16();
    let resp_headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();

    if let Some(s) = state.as_deref() {
        s.cookies.lock().store_from_headers(&url, &resp_headers);
    }

    let content_encoding = resp_headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, value)| value.trim().to_ascii_lowercase())
        .unwrap_or_default();

    let raw_stream = response
        .into_body()
        .into_data_stream()
        .map(|result| result.map_err(|error| TransportError::Http(error.to_string())));

    let recycled_stream: HttpBodyStream = match return_h1 {
        Some((pool_state, pool_origin, h1_sender)) => Box::pin(async_stream::stream! {
            let mut inner = raw_stream;
            let mut sender = Some(h1_sender);
            let mut failed = false;
            while let Some(item) = inner.next().await {
                if item.is_err() {
                    failed = true;
                }
                yield item;
            }
            if !failed {
                if let Some(s) = sender.take() {
                    pool_state.http_pool.push_h1(pool_origin, s);
                }
            }
        }),
        None => Box::pin(raw_stream),
    };

    let body = decode_body_stream(recycled_stream, &content_encoding)?;

    Ok(HttpResponse {
        status,
        headers: resp_headers,
        body,
        body_read_timeout: config.body_read_timeout,
    })
}

async fn acquire_pooled_sender(
    state: Option<&AccountTransportState>,
    origin: &OriginKey,
) -> Option<HttpSender> {
    let state = state?;
    if let Some(mut h2) = state.http_pool.take_h2(origin) {
        if h2.ready().await.is_ok() {
            return Some(HttpSender::H2(h2));
        }
        state.http_pool.clear_h2(origin);
    }
    while let Some(mut h1) = state.http_pool.pop_h1(origin) {
        if h1.ready().await.is_ok() {
            return Some(HttpSender::H1(h1));
        }
    }
    None
}

async fn dial_http_connection(
    url: &Url,
    target: &Destination,
    origin: &OriginKey,
    config: &TransportConfig,
    state: Option<&AccountTransportState>,
) -> Result<HttpSender, TransportError> {
    let proxy = ProxyEndpoint::from_config(config)?;
    let tls_config = match state {
        Some(s) => Arc::clone(&s.http_tls_config),
        None => build_http_rustls_config(config.ca_certificate.as_deref(), config.http_tls_profile)?,
    };
    // HTTPS CONNECT 外层隧道仅走 HTTP/1.1 CONNECT，绝不能向代理广告 h2 ALPN。
    let proxy_tls = match (&proxy, state) {
        (Some(p), Some(s)) if p.tls => Some(Arc::clone(&s.proxy_tls_config)),
        (Some(p), None) if p.tls => Some(build_rustls_config(
            config.ca_certificate.as_deref(),
            PROXY_CONNECT_ALPN,
        )?),
        _ => None,
    };
    let stream = dial_transport_stream(target, proxy.as_ref(), proxy_tls).await?;
    let (stream, alpn) = if url.scheme() == "https" {
        rustls_connect_with_config(stream, &target.host, tls_config).await?
    } else {
        (stream, None)
    };

    if alpn.as_deref() == Some(b"h2") {
        let (mut sender, connection) = h2_client_builder()
            .handshake(TokioIo::new(stream))
            .await
            .map_err(|error| TransportError::Http(error.to_string()))?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        sender
            .ready()
            .await
            .map_err(|error| TransportError::Http(error.to_string()))?;
        if let Some(s) = state {
            s.http_pool.store_h2(origin.clone(), sender.clone());
        }
        Ok(HttpSender::H2(sender))
    } else {
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|error| TransportError::Http(error.to_string()))?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        sender
            .ready()
            .await
            .map_err(|error| TransportError::Http(error.to_string()))?;
        Ok(HttpSender::H1(sender))
    }
}

fn h2_client_builder() -> hyper::client::conn::http2::Builder<TokioExecutor> {
    let mut builder = hyper::client::conn::http2::Builder::new(TokioExecutor::new());
    // 关闭空闲期 30s 周期性 H2 PING（官方 reqwest 默认不发空闲 PING），仅在活跃流期间保留连接探活。
    builder
        .timer(TokioTimer::new())
        .keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(15))
        .keep_alive_while_idle(false);
    builder
}

fn build_hyper_request(
    method: &http::Method,
    url: &Url,
    target: &Destination,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    cookie_header: Option<&str>,
    is_h2: bool,
) -> Result<http::Request<Full<Bytes>>, TransportError> {
    let path_and_query = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let uri_str = if is_h2 {
        format!("{}://{}{}", url.scheme(), target.host_header(), path_and_query)
    } else {
        path_and_query
    };
    let body_len = body.len();
    let mut request = http::Request::new(Full::new(Bytes::from(body)));
    *request.method_mut() = method.clone();
    *request.uri_mut() = uri_str
        .parse()
        .map_err(|error| TransportError::Url(format!("请求路径无效：{error}")))?;

    let mut caller_has_cookie = false;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("cookie") {
            caller_has_cookie = true;
        }
        // RFC 9113 §8.2.2：HTTP/2 禁止连接级伪头与重复 host 头（由 :authority 表达）。
        if is_h2
            && (name.eq_ignore_ascii_case("host")
                || name.eq_ignore_ascii_case("connection")
                || name.eq_ignore_ascii_case("keep-alive")
                || name.eq_ignore_ascii_case("proxy-connection")
                || name.eq_ignore_ascii_case("transfer-encoding")
                || name.eq_ignore_ascii_case("upgrade"))
        {
            continue;
        }
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|error| TransportError::Protocol(error.to_string()))?;
        let header_value = HeaderValue::from_str(&value)
            .map_err(|error| TransportError::Protocol(error.to_string()))?;
        request.headers_mut().insert(header_name, header_value);
    }

    if !caller_has_cookie {
        if let Some(cookie) = cookie_header {
            if let Ok(value) = HeaderValue::from_str(cookie) {
                request.headers_mut().insert(http::header::COOKIE, value);
            }
        }
    }

    if !is_h2 {
        request.headers_mut().insert(
            http::header::HOST,
            HeaderValue::from_str(&target.host_header())
                .map_err(|error| TransportError::Protocol(error.to_string()))?,
        );
    }
    if *method != http::Method::GET {
        request.headers_mut().insert(
            http::header::CONTENT_LENGTH,
            HeaderValue::from_str(&body_len.to_string())
                .map_err(|error| TransportError::Protocol(error.to_string()))?,
        );
    }
    Ok(request)
}

pub(crate) fn decode_body_stream(
    stream: HttpBodyStream,
    content_encoding: &str,
) -> Result<HttpBodyStream, TransportError> {
    let encoding = content_encoding
        .split(',')
        .next()
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    match encoding.as_str() {
        "" | "identity" => Ok(stream),
        "zstd" => {
            let mut decoder = zstd::stream::write::Decoder::new(Vec::<u8>::new())
                .map_err(|error| TransportError::Http(format!("初始化 zstd 解压器失败：{error}")))?;
            Ok(Box::pin(async_stream::try_stream! {
                let mut inner = stream;
                while let Some(chunk) = inner.next().await {
                    let chunk = chunk?;
                    if chunk.is_empty() {
                        continue;
                    }
                    decoder
                        .write_all(&chunk)
                        .map_err(|e| TransportError::Http(format!("zstd 响应解压失败：{e}")))?;
                    decoder
                        .flush()
                        .map_err(|e| TransportError::Http(format!("zstd 响应刷新失败：{e}")))?;
                    let out = std::mem::take(decoder.get_mut());
                    if !out.is_empty() {
                        yield Bytes::from(out);
                    }
                }
                let tail = decoder
                    .finish()
                    .map_err(|e| TransportError::Http(format!("zstd 响应不完整或收尾失败：{e}")))?;
                if !tail.is_empty() {
                    yield Bytes::from(tail);
                }
            }))
        }
        "gzip" | "x-gzip" => {
            let mut decoder = flate2::write::GzDecoder::new(Vec::<u8>::new());
            Ok(Box::pin(async_stream::try_stream! {
                let mut inner = stream;
                while let Some(chunk) = inner.next().await {
                    let chunk = chunk?;
                    if chunk.is_empty() {
                        continue;
                    }
                    decoder
                        .write_all(&chunk)
                        .map_err(|e| TransportError::Http(format!("gzip 响应解压失败：{e}")))?;
                    decoder
                        .flush()
                        .map_err(|e| TransportError::Http(format!("gzip 响应刷新失败：{e}")))?;
                    let out = std::mem::take(decoder.get_mut());
                    if !out.is_empty() {
                        yield Bytes::from(out);
                    }
                }
                let tail = decoder
                    .finish()
                    .map_err(|e| TransportError::Http(format!("gzip 响应收尾失败：{e}")))?;
                if !tail.is_empty() {
                    yield Bytes::from(tail);
                }
            }))
        }
        other => Err(TransportError::Protocol(format!(
            "不支持的响应 Content-Encoding：{other}"
        ))),
    }
}

/// 同步解压完整字节（供 WS 非 101 错误响应体复用）。
pub(crate) fn decode_bytes(bytes: Vec<u8>, content_encoding: Option<&str>) -> Vec<u8> {
    let encoding = content_encoding
        .and_then(|v| v.split(',').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match encoding.as_str() {
        "zstd" => {
            let mut out = Vec::new();
            if let Ok(mut dec) = zstd::stream::read::Decoder::new(bytes.as_slice()) {
                if std::io::Read::read_to_end(&mut dec, &mut out).is_ok() {
                    return out;
                }
            }
            bytes
        }
        "gzip" | "x-gzip" => {
            let mut out = Vec::new();
            let mut dec = flate2::read::GzDecoder::new(bytes.as_slice());
            if std::io::Read::read_to_end(&mut dec, &mut out).is_ok() {
                return out;
            }
            bytes
        }
        _ => bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn streaming_zstd_and_gzip_decode_round_trip() {
        let sse = b"event: response.created\ndata: {\"type\":\"response.created\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\"}\n\n";

        // zstd multi-chunk
        let zstd_bytes = zstd::bulk::compress(sse, 3).unwrap();
        let mid = zstd_bytes.len() / 2;
        let chunks = vec![
            Ok(Bytes::copy_from_slice(&zstd_bytes[..mid])),
            Ok(Bytes::copy_from_slice(&zstd_bytes[mid..])),
        ];
        let mut decoded_stream =
            decode_body_stream(Box::pin(futures::stream::iter(chunks)), "zstd").unwrap();
        let mut out = Vec::new();
        while let Some(part) = decoded_stream.next().await {
            out.extend_from_slice(&part.unwrap());
        }
        assert_eq!(out, sse);

        // gzip multi-chunk
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(sse).unwrap();
        let gzip_bytes = encoder.finish().unwrap();
        let mid = gzip_bytes.len() / 2;
        let chunks = vec![
            Ok(Bytes::copy_from_slice(&gzip_bytes[..mid])),
            Ok(Bytes::copy_from_slice(&gzip_bytes[mid..])),
        ];
        let mut decoded_stream =
            decode_body_stream(Box::pin(futures::stream::iter(chunks)), "gzip").unwrap();
        let mut out = Vec::new();
        while let Some(part) = decoded_stream.next().await {
            out.extend_from_slice(&part.unwrap());
        }
        assert_eq!(out, sse);
    }

    #[test]
    fn h1_and_h2_requests_omit_default_443_port() {
        let url = Url::parse("https://chatgpt.com/backend-api/codex/responses?a=1").unwrap();
        let target = Destination::from_url(&url).unwrap();

        let h1 = build_hyper_request(
            &http::Method::POST,
            &url,
            &target,
            vec![("accept-encoding".to_owned(), "zstd,gzip".to_owned())],
            b"{}".to_vec(),
            Some("__cf_bm=tok"),
            false,
        )
        .unwrap();
        assert_eq!(h1.uri().to_string(), "/backend-api/codex/responses?a=1");
        assert_eq!(h1.headers()["host"], "chatgpt.com");
        assert_eq!(h1.headers()["cookie"], "__cf_bm=tok");
        assert_eq!(h1.headers()["content-length"], "2");

        let h2 = build_hyper_request(
            &http::Method::POST,
            &url,
            &target,
            vec![
                ("host".to_owned(), "chatgpt.com:443".to_owned()),
                ("accept-encoding".to_owned(), "zstd,gzip".to_owned()),
            ],
            b"{}".to_vec(),
            Some("__cf_bm=tok"),
            true,
        )
        .unwrap();
        assert_eq!(
            h2.uri().to_string(),
            "https://chatgpt.com/backend-api/codex/responses?a=1"
        );
        assert!(h2.headers().get("host").is_none());
        assert_eq!(h2.headers()["cookie"], "__cf_bm=tok");
    }

    #[tokio::test]
    async fn h2_multiplexed_requests_reuse_connection_and_omit_443_authority() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let seen_authorities = Arc::new(Mutex::new(Vec::<String>::new()));
        let auth_srv = Arc::clone(&seen_authorities);

        let server_task = tokio::spawn(async move {
            let service = hyper::service::service_fn(move |req: http::Request<hyper::body::Incoming>| {
                let auth_srv = Arc::clone(&auth_srv);
                async move {
                    assert_eq!(req.version(), http::Version::HTTP_2);
                    assert!(req.headers().get(http::header::HOST).is_none());
                    auth_srv
                        .lock()
                        .push(req.uri().authority().map(|a| a.to_string()).unwrap_or_default());
                    let body = zstd::bulk::compress(br#"{"h2":"ok"}"#, 3).unwrap();
                    let resp = http::Response::builder()
                        .status(200)
                        .header("content-encoding", "zstd")
                        .body(Full::new(Bytes::from(body)))
                        .unwrap();
                    Ok::<_, std::convert::Infallible>(resp)
                }
            });
            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(server_io), service)
                .await;
        });

        let (sender, conn) = h2_client_builder()
            .handshake(TokioIo::new(client_io))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let pool = AccountHttpPool::default();
        let origin: OriginKey = ("https".to_owned(), "chatgpt.com".to_owned(), 443);
        pool.store_h2(origin.clone(), sender.clone());

        let url = Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap();
        let target = Destination::from_url(&url).unwrap();

        // 连续两次复用同一个 H2 SendRequest
        for _ in 0..2 {
            let mut pooled = pool.take_h2(&origin).expect("H2 连接应被池化复用");
            pooled.ready().await.unwrap();
            let req = build_hyper_request(
                &http::Method::POST,
                &url,
                &target,
                vec![("accept-encoding".to_owned(), "zstd,gzip".to_owned())],
                b"{}".to_vec(),
                Some("__cf_bm=h2"),
                true,
            )
            .unwrap();
            let resp = pooled.send_request(req).await.unwrap();
            assert_eq!(resp.status().as_u16(), 200);
            let raw = resp
                .into_body()
                .into_data_stream()
                .map(|r| r.map_err(|e| TransportError::Http(e.to_string())));
            let mut decoded = decode_body_stream(Box::pin(raw), "zstd").unwrap();
            let mut out = Vec::new();
            while let Some(chunk) = decoded.next().await {
                out.extend_from_slice(&chunk.unwrap());
            }
            assert_eq!(out, br#"{"h2":"ok"}"#);
        }

        drop(pool);
        drop(sender);
        let _ = server_task.await;
        assert_eq!(
            *seen_authorities.lock(),
            vec!["chatgpt.com".to_owned(), "chatgpt.com".to_owned()]
        );
    }

    #[tokio::test]
    async fn truncated_zstd_stream_returns_error() {
        let payload = b"event: response.completed\ndata: {\"type\":\"response.completed\"}\n\n";
        let compressed = zstd::bulk::compress(payload, 3).unwrap();
        assert!(compressed.len() > 6);
        let truncated = Bytes::copy_from_slice(&compressed[..compressed.len() - 5]);
        let mut decoded =
            decode_body_stream(Box::pin(futures::stream::iter(vec![Ok(truncated)])), "zstd")
                .unwrap();
        let mut saw_error = false;
        while let Some(item) = decoded.next().await {
            if item.is_err() {
                saw_error = true;
                break;
            }
        }
        assert!(saw_error, "截断的 zstd 流在 EOF 时必须返回错误");
    }

    #[tokio::test]
    async fn sweep_idle_evicts_expired_h2_connection_and_stops_background_task() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let service = hyper::service::service_fn(|_req: http::Request<hyper::body::Incoming>| async {
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(200)
                        .body(Full::new(Bytes::from_static(b"ok")))
                        .unwrap(),
                )
            });
            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(server_io), service)
                .await;
        });

        let (sender, conn) = h2_client_builder()
            .handshake(TokioIo::new(client_io))
            .await
            .unwrap();
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });

        let pool = AccountHttpPool::default();
        let origin: OriginKey = ("https".to_owned(), "chatgpt.com".to_owned(), 443);
        pool.store_h2(origin, sender);
        assert_eq!(pool.active_origin_count(), 1);
        assert_eq!(pool.sweep_idle_with_ttl(Duration::from_secs(60)), 0);
        assert_eq!(pool.active_origin_count(), 1);

        // TTL 到期后主动驱逐：必须释放 H2 SendRequest，使后台连接与 keepalive 任务及时退出。
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert_eq!(pool.sweep_idle_with_ttl(Duration::from_millis(5)), 1);
        assert_eq!(pool.active_origin_count(), 0);
        timeout(Duration::from_secs(1), conn_task)
            .await
            .expect("驱逐后 H2 后台连接任务应立即退出")
            .unwrap();
        let _ = timeout(Duration::from_secs(1), server_task).await;
    }

    #[tokio::test]
    async fn store_h2_does_not_overwrite_live_non_expired_sender() {
        async fn spawn_tag_h2(
            tag: &'static [u8],
        ) -> (
            hyper::client::conn::http2::SendRequest<Full<Bytes>>,
            tokio::task::JoinHandle<()>,
            tokio::task::JoinHandle<()>,
        ) {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let srv = tokio::spawn(async move {
                let service =
                    hyper::service::service_fn(move |_req: http::Request<hyper::body::Incoming>| async move {
                        Ok::<_, std::convert::Infallible>(
                            http::Response::builder()
                                .status(200)
                                .body(Full::new(Bytes::from_static(tag)))
                                .unwrap(),
                        )
                    });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(server_io), service)
                    .await;
            });
            let (sender, conn) = h2_client_builder()
                .handshake(TokioIo::new(client_io))
                .await
                .unwrap();
            let conn_task = tokio::spawn(async move {
                let _ = conn.await;
            });
            (sender, conn_task, srv)
        }

        let (sender1, conn1, srv1) = spawn_tag_h2(b"first").await;
        let (sender2, conn2, srv2) = spawn_tag_h2(b"second").await;
        let pool = AccountHttpPool::default();
        let origin: OriginKey = ("https".to_owned(), "chatgpt.com".to_owned(), 443);

        pool.store_h2(origin.clone(), sender1);
        // 并发冷启第二条连接试图写入同一 origin：绝不覆写健康且未过期的首条 H2 连接。
        pool.store_h2(origin.clone(), sender2.clone());

        let url = Url::parse("https://chatgpt.com/backend-api/codex/models").unwrap();
        let target = Destination::from_url(&url).unwrap();
        let mut taken = pool.take_h2(&origin).unwrap();
        taken.ready().await.unwrap();
        let req = build_hyper_request(&http::Method::GET, &url, &target, vec![], vec![], None, true)
            .unwrap();
        let resp = taken.send_request(req).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"first", "已有健康 H2 连接不得被并发冷启覆写");

        // 清理首条并写入第二条后应能正常替换。
        pool.clear_h2(&origin);
        pool.store_h2(origin.clone(), sender2);
        let mut taken2 = pool.take_h2(&origin).unwrap();
        taken2.ready().await.unwrap();
        let req2 =
            build_hyper_request(&http::Method::GET, &url, &target, vec![], vec![], None, true)
                .unwrap();
        let resp2 = taken2.send_request(req2).await.unwrap();
        let bytes2 = resp2.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes2[..], b"second");

        drop(taken);
        drop(taken2);
        drop(pool);
        let _ = timeout(Duration::from_secs(1), conn1).await;
        let _ = timeout(Duration::from_secs(1), conn2).await;
        let _ = timeout(Duration::from_secs(1), srv1).await;
        let _ = timeout(Duration::from_secs(1), srv2).await;
    }
}
