// 来源：openai/codex codex-api/src/endpoint/responses_websocket.rs、websocket-client/src/{lib.rs,dialer.rs}，tag rust-v0.177.3。
// 已修改：复用按账号隔离的 rustls-aws ClientConfig（空 ALPN + TLS 1.3 票据复用）与 Cookie Jar；
// 修复 Host 默认端口省略、CSPRNG Sec-WebSocket-Key、按 101 协商 permessage-deflate、
// 读取非 101 错误体与 cf-mitigated 头，并通过后台 WS 驱动实现空闲期 Ping/Pong 与 Close 及时感知。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http::header::{HeaderName, HeaderValue};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{timeout, timeout_at, Instant};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{CloseCode, Data};
use tokio_tungstenite::tungstenite::protocol::frame::{Fragment, Frame};
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, Role, WebSocketConfig};
use tokio_tungstenite::WebSocketStream;
use tungstenite::extensions::compression::deflate::DeflateConfig;
use tungstenite::extensions::ExtensionsConfig;
use url::Url;

use super::http::decode_bytes;
use super::net::{
    build_rustls_config, dial_transport_stream, random_bytes, read_http_head,
    rustls_connect_with_config, AsyncIo, Destination, ProxyEndpoint, PROXY_CONNECT_ALPN, WS_ALPN,
};
use super::{resolve_account_state, AccountTransportState, TransportConfig, TransportError};

type InnerStream = WebSocketStream<Box<dyn AsyncIo>>;

const INCOMING_CHANNEL_CAPACITY: usize = 256;
const NON_101_BODY_MAX_BYTES: usize = 64 * 1024;
const NON_101_BODY_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_ACK_TIMEOUT: Duration = Duration::from_secs(2);
const PONG_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

enum WsCommand {
    SendText {
        text: String,
        deadline: Instant,
        reply: oneshot::Sender<Result<(), TransportError>>,
    },
    Close(oneshot::Sender<()>),
}

pub struct WsConnection {
    cmd_tx: mpsc::Sender<WsCommand>,
    incoming_rx: mpsc::Receiver<Result<String, TransportError>>,
    closed: Arc<AtomicBool>,
    pub response_headers: Vec<(String, String)>,
    pub turn_state: Option<String>,
    pub last_used: Instant,
}

impl WsConnection {
    pub async fn connect(
        url: &str,
        headers: Vec<(String, String)>,
        config: &TransportConfig,
    ) -> Result<Self, TransportError> {
        let state = resolve_account_state(config)?;
        Self::connect_with_state(url, headers, config, state).await
    }

    pub(crate) async fn connect_with_state(
        url: &str,
        headers: Vec<(String, String)>,
        config: &TransportConfig,
        state: Option<Arc<AccountTransportState>>,
    ) -> Result<Self, TransportError> {
        timeout(
            config.connect_timeout,
            Self::connect_inner(url, headers, config, state),
        )
        .await
        .map_err(|_| TransportError::ConnectTimeout)?
    }

    async fn connect_inner(
        url: &str,
        mut headers: Vec<(String, String)>,
        config: &TransportConfig,
        state: Option<Arc<AccountTransportState>>,
    ) -> Result<Self, TransportError> {
        let url = Url::parse(url).map_err(|error| TransportError::Url(error.to_string()))?;
        if !matches!(url.scheme(), "ws" | "wss") {
            return Err(TransportError::Url(
                "WebSocket 目标必须使用 ws/wss".to_owned(),
            ));
        }
        let target = Destination::from_url(&url)?;
        let proxy = ProxyEndpoint::from_config(config)?;
        let tls_config = match &state {
            Some(s) => Arc::clone(&s.ws_tls_config),
            None => build_rustls_config(config.ca_certificate.as_deref(), WS_ALPN)?,
        };
        let proxy_tls = match (&proxy, &state) {
            (Some(p), Some(s)) if p.tls => Some(Arc::clone(&s.proxy_tls_config)),
            (Some(p), None) if p.tls => Some(build_rustls_config(
                config.ca_certificate.as_deref(),
                PROXY_CONNECT_ALPN,
            )?),
            _ => None,
        };

        let mut stream = dial_transport_stream(&target, proxy.as_ref(), proxy_tls).await?;
        if url.scheme() == "wss" {
            let (tls_stream, _) =
                rustls_connect_with_config(stream, &target.host, tls_config).await?;
            stream = tls_stream;
        }

        // 若按账号 Cookie Jar 中已有匹配 cookie（如 __cf_bm / _cfuvid），自动附带。
        // 对齐官方 `codex-cli 0.178.0` 实包头序：`cookie` 紧跟 `Sec-WebSocket-Key`（位于 `Sec-WebSocket-Version` 后、
        // `chatgpt-account-id` 前，即线序 #6）。
        if let Some(s) = &state {
            let caller_has_cookie = headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("cookie"));
            if !caller_has_cookie {
                if let Some(cookie) = s.cookies.lock().cookie_header_for(&url) {
                    let insert_pos = headers
                        .iter()
                        .position(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-version"))
                        .map(|idx| idx + 1)
                        .unwrap_or_else(|| headers.len().min(3));
                    headers.insert(insert_pos, ("cookie".to_owned(), cookie));
                }
            }
        }

        let (response_headers, stream) =
            ordered_handshake(stream, &url, &target, headers, state.as_deref()).await?;

        let websocket_config = negotiate_websocket_config(&response_headers);
        let turn_state = response_headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-codex-turn-state"))
            .map(|(_, value)| value.clone());

        let ws_stream =
            WebSocketStream::from_raw_socket(stream, Role::Client, Some(websocket_config)).await;

        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (incoming_tx, incoming_rx) = mpsc::channel(INCOMING_CHANNEL_CAPACITY);
        let closed = Arc::new(AtomicBool::new(false));
        let actor_closed = Arc::clone(&closed);
        tokio::spawn(async move {
            ws_actor_loop(ws_stream, cmd_rx, incoming_tx, actor_closed).await;
        });

        Ok(Self {
            cmd_tx,
            incoming_rx,
            closed,
            response_headers,
            turn_state,
            last_used: Instant::now(),
        })
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.cmd_tx.is_closed()
    }

    pub async fn send_text(
        &mut self,
        text: String,
        idle_timeout: Duration,
    ) -> Result<(), TransportError> {
        self.send_text_with_deadline(text, Instant::now() + idle_timeout)
            .await
    }

    /// 使用单个绝对截止时间发送 WS 文本帧（供预热阶段在发送与接收间共享同一绝对 deadline）。
    pub async fn send_text_with_deadline(
        &mut self,
        text: String,
        deadline: Instant,
    ) -> Result<(), TransportError> {
        if Instant::now() >= deadline {
            self.closed.store(true, Ordering::Release);
            return Err(TransportError::Timeout);
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        let send_fut = async {
            self.cmd_tx
                .send(WsCommand::SendText {
                    text,
                    deadline,
                    reply: reply_tx,
                })
                .await
                .map_err(|_| TransportError::WebSocket("WebSocket 连接已关闭".to_owned()))?;
            reply_rx
                .await
                .map_err(|_| TransportError::WebSocket("WebSocket 发送前连接已关闭".to_owned()))?
        };
        let result = timeout_at(deadline, send_fut).await;
        self.last_used = Instant::now();
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.closed.store(true, Ordering::Release);
                Err(error)
            }
            Err(_) => {
                self.closed.store(true, Ordering::Release);
                Err(TransportError::Timeout)
            }
        }
    }

    /// 100% cancel-safe：底层仅轮询 `mpsc::Receiver::recv`，即便被 `SessionStream::poll_next`
    /// 中途 drop 重建也不会丢帧或破坏 Ping/Pong 响应。
    pub async fn next_text(
        &mut self,
        idle_timeout: Duration,
    ) -> Result<Option<String>, TransportError> {
        let next = timeout(idle_timeout, self.incoming_rx.recv()).await;
        self.last_used = Instant::now();
        match next {
            Ok(Some(Ok(text))) => Ok(Some(text)),
            Ok(Some(Err(error))) => {
                self.closed.store(true, Ordering::Release);
                Err(error)
            }
            Ok(None) => {
                self.closed.store(true, Ordering::Release);
                Ok(None)
            }
            Err(_) => {
                self.closed.store(true, Ordering::Release);
                Err(TransportError::Timeout)
            }
        }
    }

    pub async fn close(&mut self) {
        self.closed.store(true, Ordering::Release);
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.cmd_tx.send(WsCommand::Close(ack_tx)).await.is_ok() {
            let _ = timeout(CLOSE_ACK_TIMEOUT, ack_rx).await;
        }
    }
}

async fn handle_actor_command(stream: &mut InnerStream, cmd: WsCommand) -> bool {
    match cmd {
        WsCommand::SendText {
            text,
            deadline,
            reply,
        } => {
            // 调用方已放弃等待或绝对截止时间已过：立即丢弃，绝不向底层 socket 写出任何字节。
            if reply.is_closed() || Instant::now() >= deadline {
                let _ = reply.send(Err(TransportError::Timeout));
                return false;
            }
            let res = match timeout_at(deadline, send_message(stream, text)).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(TransportError::WebSocket(error.to_string())),
                Err(_) => Err(TransportError::Timeout),
            };
            let failed = res.is_err();
            let _ = reply.send(res);
            !failed
        }
        WsCommand::Close(ack) => {
            let _ = timeout(CLOSE_ACK_TIMEOUT, async {
                let _ = stream
                    .send(Message::Close(Some(CloseFrame {
                        code: CloseCode::Normal,
                        reason: String::new().into(),
                    })))
                    .await;
                let _ = stream.flush().await;
            })
            .await;
            let _ = ack.send(());
            false
        }
    }
}

async fn ws_actor_loop(
    mut stream: InnerStream,
    mut cmd_rx: mpsc::Receiver<WsCommand>,
    incoming_tx: mpsc::Sender<Result<String, TransportError>>,
    closed: Arc<AtomicBool>,
) {
    loop {
        // 先获取一个背压许可：空闲与正常流式消费期立即就绪，保证服务端 Ping/Close 零延迟响应。
        let permit = tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(cmd) => {
                        if !handle_actor_command(&mut stream, cmd).await {
                            break;
                        }
                        continue;
                    }
                    None => break,
                }
            }
            reserved = incoming_tx.reserve() => {
                match reserved {
                    Ok(permit) => permit,
                    Err(_) => break,
                }
            }
        };

        tokio::select! {
            cmd = cmd_rx.recv() => {
                drop(permit);
                match cmd {
                    Some(cmd) => {
                        if !handle_actor_command(&mut stream, cmd).await {
                            break;
                        }
                    }
                    None => break,
                }
            }
            next = stream.next() => {
                match next {
                    Some(Ok(Message::Text(text))) => {
                        permit.send(Ok(text.to_string()));
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        drop(permit);
                        match timeout(PONG_WRITE_TIMEOUT, stream.send(Message::Pong(payload))).await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => {
                                let _ = incoming_tx
                                    .try_send(Err(TransportError::WebSocket(error.to_string())));
                                break;
                            }
                            Err(_) => {
                                let _ = incoming_tx.try_send(Err(TransportError::Timeout));
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        drop(permit);
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        drop(permit);
                        let _ = timeout(CLOSE_ACK_TIMEOUT, stream.flush()).await;
                        break;
                    }
                    Some(Ok(Message::Binary(_) | Message::Frame(_))) => {
                        permit.send(Err(TransportError::Protocol(
                            "Responses WebSocket 收到非文本消息".to_owned(),
                        )));
                        break;
                    }
                    Some(Err(error)) => {
                        permit.send(Err(TransportError::WebSocket(error.to_string())));
                        break;
                    }
                }
            }
        }
    }
    closed.store(true, Ordering::Release);
    // 退出前若仍有排队中的 Close 指令，及时回执避免调用方空等 CLOSE_ACK_TIMEOUT。
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            WsCommand::Close(ack) => {
                let _ = ack.send(());
            }
            WsCommand::SendText { reply, .. } => {
                let _ = reply.send(Err(TransportError::WebSocket(
                    "WebSocket 连接已关闭".to_owned(),
                )));
            }
        }
    }
}

/// 生成 RFC 6455 合规的 16 字节 CSPRNG `Sec-WebSocket-Key`（彻底消除 UUIDv4 固定位特征）。
pub(crate) fn generate_websocket_key() -> Result<String, TransportError> {
    let bytes = random_bytes::<16>()?;
    Ok(BASE64.encode(bytes))
}

/// 依据服务端 101 响应的 `Sec-WebSocket-Extensions` 头动态协商 `permessage-deflate` 配置。
pub(crate) fn negotiate_websocket_config(response_headers: &[(String, String)]) -> WebSocketConfig {
    let mut extensions = ExtensionsConfig::default();
    let negotiated = response_headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-extensions"))
        .find_map(|(_, value)| parse_negotiated_deflate(value));
    extensions.permessage_deflate = negotiated;
    let mut config = WebSocketConfig::default();
    config.extensions = extensions;
    config
}

fn parse_negotiated_deflate(header_value: &str) -> Option<DeflateConfig> {
    for element in header_value.split(',') {
        let mut params = element.split(';').map(str::trim).filter(|s| !s.is_empty());
        let Some(ext_name) = params.next() else {
            continue;
        };
        if !ext_name.eq_ignore_ascii_case("permessage-deflate") {
            continue;
        }
        let mut cfg = DeflateConfig::default();
        for param in params {
            if param.eq_ignore_ascii_case("server_no_context_takeover") {
                cfg.server_no_context_takeover = true;
            } else if param.eq_ignore_ascii_case("client_no_context_takeover") {
                cfg.client_no_context_takeover = true;
            } else if let Some((key, val)) = param.split_once('=') {
                let key = key.trim();
                let val = val.trim().trim_matches('"');
                if let Ok(bits) = val.parse::<u8>() {
                    if key.eq_ignore_ascii_case("server_max_window_bits") {
                        if let Ok(updated) = cfg.set_max_window_bits(Role::Server, bits) {
                            cfg = updated;
                        }
                    } else if key.eq_ignore_ascii_case("client_max_window_bits") {
                        if let Ok(updated) = cfg.set_max_window_bits(Role::Client, bits) {
                            cfg = updated;
                        }
                    }
                }
            }
        }
        return Some(cfg);
    }
    None
}

fn validate_ws_header(name: &str, value: &str) -> Result<(), TransportError> {
    HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
        TransportError::Protocol(format!("WebSocket 握手头名无效 ({name:?})：{error}"))
    })?;
    HeaderValue::from_str(value).map_err(|error| {
        TransportError::Protocol(format!("WebSocket 握手头值无效 ({name})：{error}"))
    })?;
    Ok(())
}

async fn ordered_handshake(
    mut stream: Box<dyn AsyncIo>,
    url: &Url,
    target: &Destination,
    headers: Vec<(String, String)>,
    state: Option<&AccountTransportState>,
) -> Result<(Vec<(String, String)>, Box<dyn AsyncIo>), TransportError> {
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    if path
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(TransportError::Protocol(
            "WebSocket 握手路径包含非法控制或空白字节".to_owned(),
        ));
    }
    let host_header = target.host_header();
    validate_ws_header("Host", &host_header)?;
    let key = generate_websocket_key()?;
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {host_header}\r\n");
    let mut key_written = false;
    for (index, (name, value)) in headers.into_iter().enumerate() {
        if index == 3 {
            request.push_str(&format!("Sec-WebSocket-Key: {key}\r\n"));
            key_written = true;
        }
        validate_ws_header(&name, &value)?;
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if !key_written {
        request.push_str(&format!("Sec-WebSocket-Key: {key}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;

    let (head_bytes, mut stream) = read_http_head(
        stream,
        64 * 1024,
        "WebSocket 握手响应提前关闭",
        "WebSocket 握手响应头过大",
    )
    .await?;

    let response = String::from_utf8(head_bytes)
        .map_err(|error| TransportError::Protocol(error.to_string()))?;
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

    if let Some(s) = state {
        s.cookies.lock().store_from_headers(url, &headers);
    }

    if status != 101 {
        let raw_body = read_non_101_body(&mut stream, &headers).await;
        let encoding = find_header(&headers, "content-encoding");
        let decoded = decode_bytes(raw_body, encoding);
        let body_text = String::from_utf8_lossy(&decoded).trim().to_owned();
        let cf_mitigated = find_header(&headers, "cf-mitigated").map(str::trim);
        let message = format_non_101_message(status, &body_text, cf_mitigated);
        return Err(TransportError::UpstreamStatus { status, message });
    }

    let expected_accept = derive_accept_key(key.as_bytes());
    let accept = find_header(&headers, "sec-websocket-accept");
    if accept != Some(expected_accept.as_str()) {
        return Err(TransportError::Protocol(
            "WebSocket Sec-WebSocket-Accept 校验失败".to_owned(),
        ));
    }
    Ok((headers, stream))
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn format_non_101_message(status: u16, body: &str, cf_mitigated: Option<&str>) -> String {
    match (cf_mitigated.filter(|v| !v.is_empty()), body.is_empty()) {
        (Some(cf), true) => format!("cloudflare cf-mitigated={cf} (status {status})"),
        (Some(cf), false) => {
            let lower = body.to_ascii_lowercase();
            if lower.contains("cf-mitigated") || lower.contains("cloudflare") || lower.contains("cf-ray") {
                body.to_owned()
            } else {
                format!("cloudflare cf-mitigated={cf}; {body}")
            }
        }
        (None, false) => body.to_owned(),
        (None, true) => format!("WebSocket 握手返回状态 {status}"),
    }
}

async fn read_non_101_body(stream: &mut Box<dyn AsyncIo>, headers: &[(String, String)]) -> Vec<u8> {
    let is_chunked = find_header(headers, "transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let content_length = find_header(headers, "content-length")
        .and_then(|v| v.trim().parse::<usize>().ok());

    let read_fut = async {
        if let Some(0) = content_length {
            return Vec::new();
        }
        if let Some(len) = content_length {
            let to_read = len.min(NON_101_BODY_MAX_BYTES);
            let mut out = vec![0_u8; to_read];
            let mut filled = 0;
            while filled < to_read {
                match stream.read(&mut out[filled..]).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => filled += n,
                }
            }
            out.truncate(filled);
            return out;
        }
        if is_chunked {
            return read_chunked_body(stream, NON_101_BODY_MAX_BYTES).await;
        }
        // 无 Content-Length 且非 chunked：仅在短超时内读至 EOF（避免对端保活挂起）。
        let mut out = Vec::new();
        let mut buf = [0_u8; 4096];
        while out.len() < NON_101_BODY_MAX_BYTES {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let take = n.min(NON_101_BODY_MAX_BYTES - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
            }
        }
        out
    };

    timeout(NON_101_BODY_TIMEOUT, read_fut)
        .await
        .unwrap_or_default()
}

async fn read_chunked_body(stream: &mut Box<dyn AsyncIo>, max_bytes: usize) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut buf = [0_u8; 4096];
    let mut decoded = Vec::new();
    let mut cursor = 0usize;
    loop {
        while raw.len() - cursor < 2 || !raw[cursor..].windows(2).any(|w| w == b"\r\n") {
            if raw.len() > max_bytes * 2 {
                return decoded;
            }
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return decoded,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
            }
        }
        let Some(rel_end) = raw[cursor..].windows(2).position(|w| w == b"\r\n") else {
            return decoded;
        };
        let line = String::from_utf8_lossy(&raw[cursor..cursor + rel_end]);
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let Ok(chunk_size) = usize::from_str_radix(size_hex, 16) else {
            return decoded;
        };
        cursor += rel_end + 2;
        if chunk_size == 0 {
            return decoded;
        }
        while raw.len() - cursor < chunk_size + 2 {
            if raw.len() > max_bytes * 2 {
                return decoded;
            }
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return decoded,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
            }
        }
        let avail = max_bytes.saturating_sub(decoded.len());
        let take = chunk_size.min(avail);
        decoded.extend_from_slice(&raw[cursor..cursor + take]);
        cursor += chunk_size + 2;
        if decoded.len() >= max_bytes {
            return decoded;
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn websocket_key_uses_csprng_without_uuidv4_fixed_bits() {
        let mut idx8_chars = HashSet::new();
        let mut non_uuid_v4_version = 0usize;
        let mut non_uuid_v4_variant = 0usize;

        for _ in 0..256 {
            let key = generate_websocket_key().unwrap();
            assert_eq!(key.len(), 24);
            assert!(key.ends_with("=="));
            let decoded = BASE64.decode(&key).unwrap();
            assert_eq!(decoded.len(), 16);
            idx8_chars.insert(key.as_bytes()[8] as char);
            if (decoded[6] & 0xf0) != 0x40 {
                non_uuid_v4_version += 1;
            }
            if (decoded[8] & 0xc0) != 0x80 {
                non_uuid_v4_variant += 1;
            }
        }

        // UUIDv4 会把 index 8 锁死在 Q/R/S/T 四个字符；真 CSPRNG 256 次采样必然覆盖远超 4 个字符。
        assert!(
            idx8_chars.len() > 16,
            "Sec-WebSocket-Key index 8 分布异常窄：{idx8_chars:?}"
        );
        assert!(
            idx8_chars.iter().any(|ch| !matches!(ch, 'Q' | 'R' | 'S' | 'T')),
            "Sec-WebSocket-Key 疑似仍带 UUIDv4 固定位：{idx8_chars:?}"
        );
        assert!(non_uuid_v4_version > 150, "byte 6 高 4 位不应固定为 0x40");
        assert!(non_uuid_v4_variant > 100, "byte 8 高 2 位不应固定为 0x80");
    }

    #[test]
    fn negotiate_websocket_config_respects_server_101_extensions() {
        let without = negotiate_websocket_config(&[]);
        assert!(without.extensions.permessage_deflate.is_none());

        let with_params = negotiate_websocket_config(&[(
            "Sec-WebSocket-Extensions".to_owned(),
            "permessage-deflate; server_no_context_takeover; client_no_context_takeover; server_max_window_bits=12; client_max_window_bits=11"
                .to_owned(),
        )]);
        let deflate = with_params
            .extensions
            .permessage_deflate
            .expect("应启用 permessage-deflate");
        assert!(deflate.server_no_context_takeover);
        assert!(deflate.client_no_context_takeover);
        assert_eq!(deflate.server_max_window_bits().get(), 12);
        assert_eq!(deflate.client_max_window_bits().get(), 11);
    }

    #[test]
    fn non_101_message_preserves_json_and_cf_mitigated() {
        let json = r#"{"error":{"code":"deactivated_workspace"}}"#;
        assert_eq!(format_non_101_message(402, json, None), json);

        let cf_empty = format_non_101_message(403, "", Some("challenge"));
        assert!(cf_empty.contains("cf-mitigated=challenge"));
        assert!(cf_empty.contains("cloudflare"));
    }

    #[test]
    fn ws_header_validation_rejects_nul_and_control_bytes() {
        assert!(validate_ws_header("session-id", "clean-id-123").is_ok());
        assert!(
            validate_ws_header("session-id", "group\0session").is_err(),
            "含 NUL 字节的 WS 握手头必须被拒绝"
        );
        assert!(validate_ws_header("session-id", "a\r\nb").is_err());
        assert!(validate_ws_header("bad header", "val").is_err());
    }

    #[tokio::test]
    async fn ws_actor_write_timeout_terminates_stalled_actor_cleanly() {
        // 极小 duplex 缓冲区且对端永不读取：大帧写出必定阻塞，验证 actor 内部超时并自行退出。
        let (client_io, _stalled_server_io) = tokio::io::duplex(64);
        let ws_stream =
            WebSocketStream::from_raw_socket(Box::new(client_io) as Box<dyn AsyncIo>, Role::Client, None)
                .await;
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (incoming_tx, incoming_rx) = mpsc::channel(16);
        let closed = Arc::new(AtomicBool::new(false));
        let actor_closed = Arc::clone(&closed);
        let handle = tokio::spawn(async move {
            ws_actor_loop(ws_stream, cmd_rx, incoming_tx, actor_closed).await;
        });

        let mut conn = WsConnection {
            cmd_tx,
            incoming_rx,
            closed,
            response_headers: Vec::new(),
            turn_state: None,
            last_used: Instant::now(),
        };
        let payload = "x".repeat(4096);
        let err = conn
            .send_text(payload, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::Timeout));
        assert!(conn.is_closed());
        // actor 必须在短时间内退出（不会挂起）
        timeout(Duration::from_secs(1), handle)
            .await
            .expect("WS actor 写超时后必须自行终止")
            .unwrap();
    }

    #[tokio::test]
    async fn ws_actor_discards_expired_or_abandoned_queued_write_without_sending_bytes() {
        // 场景 1：排队中的 SendText 绝对截止时间已过期 -> 返回 Timeout，actor 退出，底层 socket 写出 0 字节
        {
            let (client_io, mut server_io) = tokio::io::duplex(4096);
            let ws_stream = WebSocketStream::from_raw_socket(
                Box::new(client_io) as Box<dyn AsyncIo>,
                Role::Client,
                None,
            )
            .await;
            let (cmd_tx, cmd_rx) = mpsc::channel(16);
            let (incoming_tx, _incoming_rx) = mpsc::channel(16);
            let closed = Arc::new(AtomicBool::new(false));
            let (reply_tx, reply_rx) = oneshot::channel();
            cmd_tx
                .send(WsCommand::SendText {
                    text: r#"{"type":"response.create","should_never_be_written":true}"#.to_owned(),
                    deadline: Instant::now() - Duration::from_millis(5),
                    reply: reply_tx,
                })
                .await
                .unwrap();

            let actor_closed = Arc::clone(&closed);
            let handle = tokio::spawn(async move {
                ws_actor_loop(ws_stream, cmd_rx, incoming_tx, actor_closed).await;
            });

            let err = reply_rx.await.unwrap().unwrap_err();
            assert!(matches!(err, TransportError::Timeout));
            timeout(Duration::from_secs(1), handle)
                .await
                .expect("过期写入丢弃后 actor 应立即退出")
                .unwrap();
            assert!(closed.load(Ordering::Acquire));

            let mut received = Vec::new();
            server_io.read_to_end(&mut received).await.unwrap();
            assert!(
                received.is_empty(),
                "已过期排队的 WS 写命令绝不能向 socket 写出任何字节，实际写出 {} 字节",
                received.len()
            );
        }

        // 场景 2：调用方已 drop reply receiver（放弃等待）但 deadline 仍在未来 -> 同样写出 0 字节
        {
            let (client_io, mut server_io) = tokio::io::duplex(4096);
            let ws_stream = WebSocketStream::from_raw_socket(
                Box::new(client_io) as Box<dyn AsyncIo>,
                Role::Client,
                None,
            )
            .await;
            let (cmd_tx, cmd_rx) = mpsc::channel(16);
            let (incoming_tx, _incoming_rx) = mpsc::channel(16);
            let closed = Arc::new(AtomicBool::new(false));
            let (reply_tx, reply_rx) = oneshot::channel();
            drop(reply_rx);
            cmd_tx
                .send(WsCommand::SendText {
                    text: r#"{"type":"response.create","abandoned":true}"#.to_owned(),
                    deadline: Instant::now() + Duration::from_secs(30),
                    reply: reply_tx,
                })
                .await
                .unwrap();

            let actor_closed = Arc::clone(&closed);
            let handle = tokio::spawn(async move {
                ws_actor_loop(ws_stream, cmd_rx, incoming_tx, actor_closed).await;
            });

            timeout(Duration::from_secs(1), handle)
                .await
                .expect("已放弃写入丢弃后 actor 应立即退出")
                .unwrap();
            assert!(closed.load(Ordering::Acquire));

            let mut received = Vec::new();
            server_io.read_to_end(&mut received).await.unwrap();
            assert!(
                received.is_empty(),
                "调用方已放弃的 WS 写命令绝不能向 socket 写出任何字节，实际写出 {} 字节",
                received.len()
            );
        }

        // 场景 3：send_text_with_deadline 传入已过期 deadline -> 立即拒绝并写出 0 字节
        {
            let (client_io, mut server_io) = tokio::io::duplex(4096);
            let ws_stream = WebSocketStream::from_raw_socket(
                Box::new(client_io) as Box<dyn AsyncIo>,
                Role::Client,
                None,
            )
            .await;
            let (cmd_tx, cmd_rx) = mpsc::channel(16);
            let (incoming_tx, incoming_rx) = mpsc::channel(16);
            let closed = Arc::new(AtomicBool::new(false));
            let actor_closed = Arc::clone(&closed);
            let handle = tokio::spawn(async move {
                ws_actor_loop(ws_stream, cmd_rx, incoming_tx, actor_closed).await;
            });

            let mut conn = WsConnection {
                cmd_tx,
                incoming_rx,
                closed,
                response_headers: Vec::new(),
                turn_state: None,
                last_used: Instant::now(),
            };
            let err = conn
                .send_text_with_deadline(
                    r#"{"type":"response.create","expired_before_enqueue":true}"#.to_owned(),
                    Instant::now() - Duration::from_millis(1),
                )
                .await
                .unwrap_err();
            assert!(matches!(err, TransportError::Timeout));
            assert!(conn.is_closed());
            drop(conn);
            timeout(Duration::from_secs(1), handle)
                .await
                .expect("drop 连接后 actor 应退出")
                .unwrap();

            let mut received = Vec::new();
            server_io.read_to_end(&mut received).await.unwrap();
            assert!(received.is_empty());
        }
    }
}
