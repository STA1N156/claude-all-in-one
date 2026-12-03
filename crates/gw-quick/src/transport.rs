use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use gw_core::account::Account;
use gw_core::error::{UpstreamError, UpstreamErrorKind};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::WebSocketStream;
use url::Url;

use crate::codec::{decode_output, encode_input};
use crate::config::{QuickAccount, QuickConfig};
use crate::convert;

trait AsyncIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T> AsyncIo for T where T: AsyncRead + AsyncWrite + Send + Unpin {}

type QuickWs = WebSocketStream<Box<dyn AsyncIo>>;
type QuickSink = SplitSink<QuickWs, Message>;

pub struct QuickConnection {
    sink: Arc<Mutex<QuickSink>>,
    read: SplitStream<QuickWs>,
    ping_task: JoinHandle<()>,
}

impl QuickConnection {
    pub async fn connect(account: &Account, config: &QuickConfig) -> Result<Self, UpstreamError> {
        let quick = QuickAccount::parse(account)?;
        tokio::time::timeout(
            config.connect_timeout,
            Self::connect_inner(account, quick, config),
        )
        .await
        .map_err(|_| UpstreamError::network("quick WSS 建连或 connected 等待超时"))?
    }

    async fn connect_inner(
        account: &Account,
        quick: QuickAccount<'_>,
        config: &QuickConfig,
    ) -> Result<Self, UpstreamError> {
        let working_session_id = uuid::Uuid::new_v4().to_string();
        #[cfg(not(test))]
        let raw_url = format!("wss://{}{}", quick.ws_host, quick.ws_path);
        #[cfg(test)]
        let raw_url = account
            .extra_str("test_ws_url")
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("wss://{}{}", quick.ws_host, quick.ws_path));
        let mut url = Url::parse(&raw_url)
            .map_err(|error| UpstreamError::bad_request(format!("quick WSS URL 无效：{error}")))?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("surfaceType", quick.surface)
                .append_pair("token", quick.access_token);
            if let Some(outpost_id) = quick.outpost_id {
                query.append_pair("outpostId", outpost_id);
            }
            query
                .append_pair("workingSessionId", &working_session_id)
                .append_pair("channel", "prod");
        }
        let mut ws = connect_websocket(account, &url, config).await?;
        for frame in convert::handshake_frames(&quick, account, &config.app_version) {
            send_on_ws(&mut ws, &frame).await?;
        }
        loop {
            let Some(event) = next_on_ws(&mut ws, config.read_timeout).await? else {
                return Err(UpstreamError::network("quick WSS 在 connected 之前关闭"));
            };
            reject_control_event(&event)?;
            match event.get("type").and_then(Value::as_str) {
                Some("connected") => break,
                Some("error") => return Err(upstream_event_error(&event)),
                _ => {}
            }
        }
        let (sink, read) = ws.split();
        let sink = Arc::new(Mutex::new(sink));
        let ping_task = spawn_ping(Arc::clone(&sink), config.ping_interval);
        Ok(Self {
            sink,
            read,
            ping_task,
        })
    }

    pub async fn send_event(&self, event: &Value) -> Result<(), UpstreamError> {
        let mut sink = self.sink.lock().await;
        send_on_sink(&mut sink, event).await
    }

    pub async fn next_event(
        &mut self,
        read_timeout: Duration,
    ) -> Result<Option<Value>, UpstreamError> {
        loop {
            let next = tokio::time::timeout(read_timeout, self.read.next())
                .await
                .map_err(|_| UpstreamError::network("quick WSS 读取超时"))?;
            let Some(message) = next else {
                return Ok(None);
            };
            let message = message
                .map_err(|error| UpstreamError::network(format!("quick WSS 读取失败：{error}")))?;
            match message {
                Message::Binary(bytes) => return decode_output(&bytes).map_err(codec_error),
                Message::Text(text) => {
                    return decode_output(text.as_bytes()).map_err(codec_error);
                }
                Message::Ping(payload) => {
                    self.sink
                        .lock()
                        .await
                        .send(Message::Pong(payload))
                        .await
                        .map_err(|error| {
                            UpstreamError::network(format!("quick WSS pong 失败：{error}"))
                        })?;
                }
                Message::Pong(_) | Message::Frame(_) => {}
                Message::Close(_) => return Ok(None),
            }
        }
    }

    /// 关连接最多等 3 秒：半死 TCP 上 Close 帧可能一直发不出去，别拖住调用方（它可能
    /// 正持着别的会话锁）；超时就直接丢弃，交给 OS 回收。
    pub async fn close(&mut self) {
        self.ping_task.abort();
        let sink = self.sink.clone();
        let _ = tokio::time::timeout(Duration::from_secs(3), async move {
            let _ = sink.lock().await.send(Message::Close(None)).await;
        })
        .await;
    }
}

impl Drop for QuickConnection {
    fn drop(&mut self) {
        self.ping_task.abort();
    }
}

fn spawn_ping(sink: Arc<Mutex<QuickSink>>, interval: Duration) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis() as u64)
                .unwrap_or(0);
            let event = convert::ping(timestamp);
            let result = async {
                let mut sink = sink.lock().await;
                send_on_sink(&mut sink, &event).await
            }
            .await;
            if result.is_err() {
                break;
            }
        }
    })
}

async fn send_on_ws(ws: &mut QuickWs, event: &Value) -> Result<(), UpstreamError> {
    let bytes = encode_input(event).map_err(codec_error)?;
    ws.send(Message::Binary(bytes.into()))
        .await
        .map_err(|error| UpstreamError::network(format!("quick WSS 写入失败：{error}")))
}

async fn send_on_sink(sink: &mut QuickSink, event: &Value) -> Result<(), UpstreamError> {
    let bytes = encode_input(event).map_err(codec_error)?;
    sink.send(Message::Binary(bytes.into()))
        .await
        .map_err(|error| UpstreamError::network(format!("quick WSS 写入失败：{error}")))
}

async fn next_on_ws(ws: &mut QuickWs, timeout: Duration) -> Result<Option<Value>, UpstreamError> {
    loop {
        let next = tokio::time::timeout(timeout, ws.next())
            .await
            .map_err(|_| UpstreamError::network("quick WSS 握手读取超时"))?;
        let Some(message) = next else {
            return Ok(None);
        };
        match message.map_err(|error| UpstreamError::network(error.to_string()))? {
            Message::Binary(bytes) => return decode_output(&bytes).map_err(codec_error),
            Message::Text(text) => return decode_output(text.as_bytes()).map_err(codec_error),
            Message::Ping(payload) => ws
                .send(Message::Pong(payload))
                .await
                .map_err(|error| UpstreamError::network(error.to_string()))?,
            Message::Pong(_) | Message::Frame(_) => {}
            Message::Close(_) => return Ok(None),
        }
    }
}

async fn connect_websocket(
    account: &Account,
    url: &Url,
    _config: &QuickConfig,
) -> Result<QuickWs, UpstreamError> {
    let host = url
        .host_str()
        .ok_or_else(|| UpstreamError::bad_request("quick WSS 缺少 host"))?;
    let port = url.port_or_known_default().unwrap_or(443);
    let proxy = account
        .extra_str("proxy")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(Url::parse)
        .transpose()
        .map_err(|error| UpstreamError::bad_request(format!("quick 代理 URL 无效：{error}")))?;
    let (connect_host, connect_port, proxy_tls) = match &proxy {
        Some(proxy) => (
            proxy
                .host_str()
                .ok_or_else(|| UpstreamError::bad_request("quick 代理缺少 host"))?
                .to_owned(),
            proxy.port_or_known_default().unwrap_or(8080),
            proxy.scheme() == "https",
        ),
        None => (host.to_owned(), port, false),
    };
    let tcp = TcpStream::connect((connect_host.as_str(), connect_port))
        .await
        .map_err(|error| UpstreamError::network(format!("quick TCP 建连失败：{error}")))?;
    tcp.set_nodelay(true).ok();
    let mut io: Box<dyn AsyncIo> = if proxy_tls {
        tls_connect(tcp, &connect_host).await?
    } else {
        Box::new(tcp)
    };
    if let Some(proxy) = proxy {
        if proxy.scheme() != "http" && proxy.scheme() != "https" {
            return Err(UpstreamError::bad_request(
                "quick 仅支持 http/https CONNECT 代理，禁止回退直连",
            ));
        }
        connect_tunnel(&mut io, &proxy, host, port).await?;
    }
    if url.scheme() == "wss" {
        io = tls_connect(io, host).await?;
    }
    let request = url
        .as_str()
        .into_client_request()
        .map_err(|error| UpstreamError::bad_request(format!("quick WSS 握手请求无效：{error}")))?;
    let (ws, _) = tokio_tungstenite::client_async(request, io)
        .await
        .map_err(ws_upgrade_error)?;
    Ok(ws)
}

fn ws_upgrade_error(error: tokio_tungstenite::tungstenite::Error) -> UpstreamError {
    if let tokio_tungstenite::tungstenite::Error::Http(response) = &error {
        let status = response.status().as_u16();
        let kind = match status {
            401 | 403 => UpstreamErrorKind::TokenInvalid,
            429 => UpstreamErrorKind::RateLimited,
            status if status >= 500 => UpstreamErrorKind::ServerError,
            _ => UpstreamErrorKind::Network,
        };
        return UpstreamError::new(kind, format!("quick WSS Upgrade 返回 HTTP {status}"))
            .with_status(status);
    }
    UpstreamError::network(format!("quick WSS Upgrade 失败：{error}"))
}

async fn tls_connect(
    stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    host: &str,
) -> Result<Box<dyn AsyncIo>, UpstreamError> {
    let native = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    for certificate in native.certs {
        roots
            .add(certificate)
            .map_err(|error| UpstreamError::network(format!("quick 根证书无效：{error}")))?;
    }
    if roots.is_empty() {
        return Err(UpstreamError::network("quick 没有可用 TLS 根证书"));
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| UpstreamError::network(format!("quick TLS 配置失败：{error}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|error| UpstreamError::bad_request(format!("quick TLS host 无效：{error}")))?;
    let stream = TlsConnector::from(Arc::new(tls))
        .connect(server_name, stream)
        .await
        .map_err(|error| UpstreamError::network(format!("quick TLS 握手失败：{error}")))?;
    Ok(Box::new(stream))
}

async fn connect_tunnel(
    io: &mut Box<dyn AsyncIo>,
    proxy: &Url,
    host: &str,
    port: u16,
) -> Result<(), UpstreamError> {
    let authority = format!("{host}:{port}");
    let mut request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\n"
    );
    if !proxy.username().is_empty() {
        let credentials = format!(
            "{}:{}",
            proxy.username(),
            proxy.password().unwrap_or_default()
        );
        request.push_str(&format!(
            "Proxy-Authorization: Basic {}\r\n",
            BASE64.encode(credentials.as_bytes())
        ));
    }
    request.push_str("\r\n");
    io.write_all(request.as_bytes())
        .await
        .map_err(|error| UpstreamError::network(format!("quick CONNECT 写入失败：{error}")))?;
    let mut response = Vec::new();
    let mut buffer = [0_u8; 1024];
    while !response.windows(4).any(|window| window == b"\r\n\r\n") {
        let count = io
            .read(&mut buffer)
            .await
            .map_err(|error| UpstreamError::network(format!("quick CONNECT 读取失败：{error}")))?;
        if count == 0 {
            return Err(UpstreamError::network("quick 代理在 CONNECT 响应前关闭"));
        }
        response.extend_from_slice(&buffer[..count]);
        if response.len() > 16 * 1024 {
            return Err(UpstreamError::network("quick CONNECT 响应头过大"));
        }
    }
    let status = response
        .split(|byte| *byte == b' ')
        .nth(1)
        .and_then(|raw| std::str::from_utf8(raw).ok())
        .and_then(|raw| raw.parse::<u16>().ok());
    if status != Some(200) {
        return Err(UpstreamError::network(format!(
            "quick CONNECT 代理返回状态 {status:?}"
        )));
    }
    Ok(())
}

pub fn reject_control_event(event: &Value) -> Result<(), UpstreamError> {
    let Some(kind) = event.get("type").and_then(Value::as_str) else {
        return Ok(());
    };
    if matches!(
        kind,
        "permission_request"
            | "credential_request"
            | "approval_requested"
            | "frontend_tool_call"
            | "credentials_request"
    ) {
        return Err(UpstreamError::bad_request_visible(format!(
            "Quick 请求了 {kind}；网关按 fail-closed 策略拒绝，未执行任何本地动作"
        )));
    }
    Ok(())
}

/// 上游错误文案进日志前脱敏：ARN、12 位 AWS 账号号码一律打码，最多 200 字节。
fn redact_upstream_message(message: &str) -> String {
    let mut out = String::new();
    for word in message.split_inclusive(char::is_whitespace) {
        let bare = word.trim_end();
        let digits = bare.chars().filter(char::is_ascii_digit).count();
        if bare.contains("arn:") || digits >= 12 {
            out.push_str("***");
            out.push_str(&word[bare.len()..]);
        } else {
            out.push_str(word);
        }
        if out.len() >= 200 {
            break;
        }
    }
    let mut end = out.len().min(200);
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    out.truncate(end);
    out
}

pub fn upstream_event_error(event: &Value) -> UpstreamError {
    let code = event
        .get("code")
        .or_else(|| event.pointer("/payload/code"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let raw_message = event
        .get("message")
        .or_else(|| event.pointer("/payload/message"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    // 单条消息超 64KB(text + custom_prompt 合计;附件走带外上传不算):是这条请求
    // 太大,不是号的问题 → 400 回给客户端,不计入连续失败(11-27 曾因此连败 5 次把号禁掉)。
    if code == "FrameTooLarge" {
        tracing::warn!(code, "quick 上游拒收:单条消息超 64KB");
        return UpstreamError::bad_request_visible(
            "Quick 上游单条消息上限 64KB(系统提示 + 工具说明 + 重建的历史 + 本轮文字合计,附件不算),本次超出;请缩短上下文或开新会话".to_owned(),
        );
    }
    let kind = match code {
        "IDLE_TIMEOUT" | "SESSION_STALE" | "session_stale" => UpstreamErrorKind::Network,
        // 11-26 实测：短时间内新开很多 thread 时上游回 LimitExceededException，约 1 分钟后自愈；
        // 按限流处理（冷却），不能计入连续失败把号禁掉。
        "THROTTLING" | "RATE_LIMITED" | "LimitExceededException" | "ThrottlingException"
        | "TooManyRequestsException" => UpstreamErrorKind::RateLimited,
        "UNAUTHORIZED" | "FORBIDDEN" => UpstreamErrorKind::TokenInvalid,
        // code 形状没对上时按文案兜底：连接数超限 / 限流都不能计入连续失败。
        _ if raw_message.contains("Too many active connections")
            || raw_message.to_ascii_lowercase().contains("rate exceeded") =>
        {
            UpstreamErrorKind::RateLimited
        }
        _ => UpstreamErrorKind::Other,
    };
    let message = redact_upstream_message(raw_message);
    tracing::warn!(code, message = %message, "quick 上游错误帧");
    UpstreamError::new(kind, format!("quick 上游错误帧：{code}"))
}

fn codec_error(error: crate::codec::CodecError) -> UpstreamError {
    UpstreamError::new(
        gw_core::error::UpstreamErrorKind::ServerError,
        format!("quick 编解码失败：{error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 超64k错误帧按请求错误处理不计号失败() {
        let error = upstream_event_error(&json!({"type":"error","code":"FrameTooLarge","message":"This message is over the 64 KB size limit, so it was not sent."}));
        assert_eq!(error.kind, UpstreamErrorKind::BadRequest);
        assert!(error.message.contains("64KB"));
    }

    #[test]
    fn 限流错误帧按限流处理且文案脱敏() {
        let error = upstream_event_error(&json!({"type":"error","code":"LimitExceededException","message":"Rate exceeded for arn:aws:quick:us-east-1:123456789012:user/x"}));
        assert_eq!(error.kind, UpstreamErrorKind::RateLimited);
        let nested = upstream_event_error(&json!({"type":"error","payload":{"code":"LimitExceededException"}}));
        assert_eq!(nested.kind, UpstreamErrorKind::RateLimited);
        let by_text = upstream_event_error(&json!({"type":"error","code":"X","message":"{\"Message\":\"Too many active connections. Maximum allowed: 5\"}"}));
        assert_eq!(by_text.kind, UpstreamErrorKind::RateLimited);
        assert_eq!(redact_upstream_message("limit for 123456789012 arn:aws:x now"), "limit for *** *** now");
    }

    #[test]
    fn 权限与凭据请求一律拒绝() {
        for kind in [
            "permission_request",
            "credential_request",
            "approval_requested",
            "frontend_tool_call",
        ] {
            let error = reject_control_event(&json!({"type":kind})).unwrap_err();
            assert!(error.client_message().contains("未执行任何本地动作"));
        }
    }

    fn decode_input(bytes: &[u8]) -> Value {
        let outer: Value = serde_json::from_slice(bytes).unwrap();
        let encoded = outer["payload"]["payload"].as_str().unwrap();
        serde_json::from_slice(&BASE64.decode(encoded).unwrap()).unwrap()
    }

    async fn server_event<S>(ws: &mut WebSocketStream<S>) -> Value
    where
        S: AsyncRead + AsyncWrite + Send + Unpin,
    {
        let message = ws.next().await.unwrap().unwrap();
        let Message::Binary(bytes) = message else {
            panic!("fake 服务端只应收 binary")
        };
        decode_input(&bytes)
    }

    #[tokio::test]
    async fn fake_wss验证完整握手帧序与流式下行() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            assert_eq!(server_event(&mut ws).await["type"], "session_connect");
            assert_eq!(server_event(&mut ws).await["type"], "federate_status");
            let connected =
                crate::codec::encode_raw_output(&json!({"type":"connected","payload":{}})).unwrap();
            ws.send(Message::Binary(connected.into())).await.unwrap();
            assert_eq!(server_event(&mut ws).await["type"], "get_settings");
            let user = server_event(&mut ws).await;
            assert_eq!(user["type"], "user_message");
            assert_eq!(user["payload"]["text"], "第二轮只发这一句");
            for event in [
                json!({"type":"text_delta","payload":{"delta":"流式回答"}}),
                json!({"type":"turn_usage","payload":{"input_tokens":4,"output_tokens":2}}),
                json!({"type":"message_complete","payload":{}}),
            ] {
                let bytes = crate::codec::encode_raw_output(&event).unwrap();
                ws.send(Message::Binary(bytes.into())).await.unwrap();
            }
            user
        });

        let account = crate::config::test_account();
        let quick = QuickAccount::parse(&account).unwrap();
        let config = QuickConfig::new(reqwest::Client::new());
        let url = Url::parse(&format!("ws://{address}/streaming/test")).unwrap();
        let mut ws = connect_websocket(&account, &url, &config).await.unwrap();
        for frame in convert::handshake_frames(&quick, &account, &config.app_version) {
            send_on_ws(&mut ws, &frame).await.unwrap();
        }
        assert_eq!(
            next_on_ws(&mut ws, config.read_timeout)
                .await
                .unwrap()
                .unwrap()["type"],
            "connected"
        );
        send_on_ws(&mut ws, &convert::get_settings()).await.unwrap();
        let message = convert::user_message(
            &quick,
            &config.app_version,
            "第二轮只发这一句",
            "thread-fake",
            crate::models::AgentMode::Fast,
            "off",
            None,
            &[],
        );
        send_on_ws(&mut ws, &message).await.unwrap();
        assert_eq!(
            next_on_ws(&mut ws, config.read_timeout)
                .await
                .unwrap()
                .unwrap()["payload"]["delta"],
            "流式回答"
        );
        assert_eq!(
            next_on_ws(&mut ws, config.read_timeout)
                .await
                .unwrap()
                .unwrap()["type"],
            "turn_usage"
        );
        assert_eq!(
            next_on_ws(&mut ws, config.read_timeout)
                .await
                .unwrap()
                .unwrap()["type"],
            "message_complete"
        );
        let user = server.await.unwrap();
        assert!(user["payload"].get("messages").is_none());
    }
}
