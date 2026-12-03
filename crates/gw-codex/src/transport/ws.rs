// 来源：openai/codex codex-api/src/endpoint/responses_websocket.rs、websocket-client/src/{lib.rs,dialer.rs}，tag rust-v0.170.0。
// 已修改：按账号传入身份、代理和 CA；Upgrade 报文用有序原文保证头序，帧和 deflate 仍由 fork 处理。

use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{timeout, Instant};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;
use tokio_tungstenite::tungstenite::protocol::frame::{Fragment, Frame};
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, Role, WebSocketConfig};
use tokio_tungstenite::WebSocketStream;
use tungstenite::extensions::compression::deflate::DeflateConfig;
use tungstenite::extensions::ExtensionsConfig;
use url::Url;
use uuid::Uuid;

use super::net::{
    connect_tcp, connect_tunnel, rustls_connect, rustls_connect_stream, AsyncIo, Destination,
    ProxyEndpoint,
};
use super::{TransportConfig, TransportError};

type InnerStream = WebSocketStream<Box<dyn AsyncIo>>;

pub struct WsConnection {
    stream: InnerStream,
    pub response_headers: Vec<(String, String)>,
    pub turn_state: Option<String>,
    pub last_used: Instant,
    closed: bool,
}

impl WsConnection {
    pub async fn connect(
        url: &str,
        headers: Vec<(String, String)>,
        config: &TransportConfig,
    ) -> Result<Self, TransportError> {
        timeout(
            config.connect_timeout,
            Self::connect_inner(url, headers, config),
        )
        .await
        .map_err(|_| TransportError::Timeout)?
    }

    async fn connect_inner(
        url: &str,
        headers: Vec<(String, String)>,
        config: &TransportConfig,
    ) -> Result<Self, TransportError> {
        let url = Url::parse(url).map_err(|error| TransportError::Url(error.to_string()))?;
        if !matches!(url.scheme(), "ws" | "wss") {
            return Err(TransportError::Url(
                "WebSocket 目标必须使用 ws/wss".to_owned(),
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
            Some(proxy) if proxy.tls => {
                rustls_connect(tcp, &proxy.destination.host, config).await?
            }
            _ => Box::new(tcp) as Box<dyn AsyncIo>,
        };
        if let Some(proxy) = &proxy {
            connect_tunnel(&mut stream, &target, proxy).await?;
        }
        if url.scheme() == "wss" {
            stream = rustls_connect_stream(stream, &target.host, config).await?;
        }
        let websocket_config = websocket_config();
        let response_headers = ordered_handshake(&mut stream, &url, &target, headers).await?;
        let turn_state = response_headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-codex-turn-state"))
            .map(|(_, value)| value.clone());
        let stream =
            WebSocketStream::from_raw_socket(stream, Role::Client, Some(websocket_config)).await;
        Ok(Self {
            stream,
            response_headers,
            turn_state,
            last_used: Instant::now(),
            closed: false,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub async fn send_text(
        &mut self,
        text: String,
        idle_timeout: Duration,
    ) -> Result<(), TransportError> {
        let result = timeout(idle_timeout, send_message(&mut self.stream, text)).await;
        self.last_used = Instant::now();
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.closed = true;
                Err(TransportError::WebSocket(error.to_string()))
            }
            Err(_) => {
                self.closed = true;
                Err(TransportError::Timeout)
            }
        }
    }

    pub async fn next_text(
        &mut self,
        idle_timeout: Duration,
    ) -> Result<Option<String>, TransportError> {
        let next = timeout(idle_timeout, self.stream.next()).await;
        self.last_used = Instant::now();
        let message = match next {
            Ok(Some(Ok(message))) => message,
            Ok(Some(Err(error))) => {
                self.closed = true;
                return Err(TransportError::WebSocket(error.to_string()));
            }
            Ok(None) => {
                self.closed = true;
                return Ok(None);
            }
            Err(_) => {
                self.closed = true;
                return Err(TransportError::Timeout);
            }
        };
        match message {
            Message::Text(text) => Ok(Some(text.to_string())),
            Message::Ping(payload) => {
                self.stream
                    .send(Message::Pong(payload))
                    .await
                    .map_err(|error| TransportError::WebSocket(error.to_string()))?;
                Ok(Some(String::new()))
            }
            Message::Pong(_) => Ok(Some(String::new())),
            Message::Close(_) => {
                self.closed = true;
                Ok(None)
            }
            Message::Binary(_) | Message::Frame(_) => Err(TransportError::Protocol(
                "Responses WebSocket 收到非文本消息".to_owned(),
            )),
        }
    }

    pub async fn close(&mut self) {
        let _ = self
            .stream
            .send(Message::Close(Some(CloseFrame {
                code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal,
                reason: String::new().into(),
            })))
            .await;
        self.closed = true;
    }
}

fn websocket_config() -> WebSocketConfig {
    let mut extensions = ExtensionsConfig::default();
    extensions.permessage_deflate = Some(DeflateConfig::default());
    let mut config = WebSocketConfig::default();
    config.extensions = extensions;
    config
}

async fn ordered_handshake(
    stream: &mut Box<dyn AsyncIo>,
    url: &Url,
    target: &Destination,
    headers: Vec<(String, String)>,
) -> Result<Vec<(String, String)>, TransportError> {
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let key = BASE64.encode(Uuid::new_v4().as_bytes());
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {}\r\n", target.authority());
    for (index, (name, value)) in headers.into_iter().enumerate() {
        if index == 3 {
            request.push_str(&format!("Sec-WebSocket-Key: {key}\r\n"));
        }
        if name.bytes().any(|byte| byte == b'\r' || byte == b'\n')
            || value.bytes().any(|byte| byte == b'\r' || byte == b'\n')
        {
            return Err(TransportError::Protocol(
                "WebSocket 握手头包含换行".to_owned(),
            ));
        }
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;

    let mut response = Vec::new();
    let mut byte = [0_u8; 1];
    while !response.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await?;
        response.push(byte[0]);
        if response.len() > 64 * 1024 {
            return Err(TransportError::Protocol(
                "WebSocket 握手响应头过大".to_owned(),
            ));
        }
    }
    let response =
        String::from_utf8(response).map_err(|error| TransportError::Protocol(error.to_string()))?;
    let mut lines = response.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .ok_or_else(|| TransportError::Protocol("握手响应缺少状态码".to_owned()))?;
    let headers = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.to_owned(), value.trim_start().to_owned()))
        })
        .collect::<Vec<_>>();
    if status != 101 {
        return Err(TransportError::UpstreamStatus {
            status,
            message: format!("WebSocket 握手返回状态 {status}"),
        });
    }
    let expected_accept = derive_accept_key(key.as_bytes());
    let accept = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-accept"))
        .map(|(_, value)| value.as_str());
    if accept != Some(expected_accept.as_str()) {
        return Err(TransportError::Protocol(
            "WebSocket Sec-WebSocket-Accept 校验失败".to_owned(),
        ));
    }
    Ok(headers)
}

async fn send_message(
    stream: &mut InnerStream,
    text: String,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    const FRAGMENT_SIZE: usize = 1024 * 1024;
    if text.len() <= FRAGMENT_SIZE {
        return stream.send(Message::Text(text.into())).await;
    }
    let mut data = Bytes::from(text);
    let mut opcode = Data::Text;
    while !data.is_empty() {
        let payload = data.split_to(data.len().min(FRAGMENT_SIZE));
        let fragment = if data.is_empty() {
            Fragment::Final
        } else {
            Fragment::More
        };
        stream
            .send(Message::Frame(Frame::message_fragment(
                payload, opcode, fragment,
            )))
            .await?;
        opcode = Data::Continue;
    }
    Ok(())
}
