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
    /// B19：从 101 握手响应头 `x-codex-websocket-max-message-bytes` 解析的服务端单帧最大字节限制。
    pub max_message_bytes: Option<usize>,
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
        // 对齐官方 `codex-cli 0.178.0` 线缆机制（`tungstenite-rs/src/handshake/client.rs:163-213` 5 次 HeaderMap::swap_remove）：
        // - 有 `cookie` 时：`cookie` 位于第 6 位（`Sec-WebSocket-Key` 后、`chatgpt-account-id` 前），
        //   `x-codex-installation-id` 留在 `openai-beta` 与 `sec-websocket-extensions` 之间；
        // - 无 `cookie` 时（首次冷建连）：末尾 5 个头前移，`x-codex-installation-id` 紧跟 `originator`（第 10 位）。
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
        align_no_cookie_installation_id_order(&mut headers);

        let (response_headers, stream) =
            ordered_handshake(stream, &url, &target, headers, state.as_deref()).await?;

        let websocket_config = negotiate_websocket_config(&response_headers)?;
        let turn_state = response_headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-codex-turn-state"))
            .map(|(_, value)| value.clone());
        let max_message_bytes = find_header(&response_headers, "x-codex-websocket-max-message-bytes")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0);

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
            max_message_bytes,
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
        // B19：对齐官方 `responses_websocket.rs:373-378`：若帧字节数超过 101 响应声明的
        // `x-codex-websocket-max-message-bytes`，在写出任何字节前即返回 WebsocketMessageTooLarge 触发 HTTP 回退。
        if self.max_message_bytes.is_some_and(|limit| text.len() > limit) {
            return Err(TransportError::WebsocketMessageTooLarge);
        }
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
    // B19 / Round1：有界背压队列（容量上限 64）。当 incoming_tx 满载导致消息溢入 pending_incoming 时，
    // 只要队列未达高水位，仍持续与 incoming_tx.reserve() 并行 poll `stream.next()`，
    // 确保服务端 Ping/Close 控制帧不会在慢消费背压下被饿死，同时内存严格有界。
    const MAX_PENDING_INCOMING: usize = 64;
    let mut pending_incoming: std::collections::VecDeque<Result<String, TransportError>> =
        std::collections::VecDeque::new();
    let mut terminal_pending = false;

    loop {
        if terminal_pending && pending_incoming.is_empty() {
            break;
        }
        let has_pending = !pending_incoming.is_empty();
        let can_poll_stream = !terminal_pending && pending_incoming.len() < MAX_PENDING_INCOMING;

        tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(cmd) => {
                        if !handle_actor_command(&mut stream, cmd).await {
                            break;
                        }
                    }
                    None => break,
                }
            }
            reserved = incoming_tx.reserve(), if has_pending => {
                match reserved {
                    Ok(permit) => {
                        if let Some(msg) = pending_incoming.pop_front() {
                            permit.send(msg);
                        }
                    }
                    Err(_) => break,
                }
            }
            next = stream.next(), if can_poll_stream => {
                match next {
                    Some(Ok(Message::Text(text))) => {
                        let msg = Ok(text.to_string());
                        if !pending_incoming.is_empty() {
                            pending_incoming.push_back(msg);
                        } else if let Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) =
                            incoming_tx.try_send(msg)
                        {
                            pending_incoming.push_back(returned);
                        } else if incoming_tx.is_closed() {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        match timeout(PONG_WRITE_TIMEOUT, stream.send(Message::Pong(payload))).await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => {
                                let err = Err(TransportError::WebSocket(error.to_string()));
                                if !pending_incoming.is_empty() {
                                    pending_incoming.push_back(err);
                                    terminal_pending = true;
                                } else if let Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) =
                                    incoming_tx.try_send(err)
                                {
                                    pending_incoming.push_back(returned);
                                    terminal_pending = true;
                                } else {
                                    break;
                                }
                            }
                            Err(_) => {
                                let err = Err(TransportError::Timeout);
                                if !pending_incoming.is_empty() {
                                    pending_incoming.push_back(err);
                                    terminal_pending = true;
                                } else if let Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) =
                                    incoming_tx.try_send(err)
                                {
                                    pending_incoming.push_back(returned);
                                    terminal_pending = true;
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(Some(frame)))) if frame.code == CloseCode::Size => {
                        let _ = timeout(CLOSE_ACK_TIMEOUT, stream.flush()).await;
                        let err = Err(TransportError::WebsocketMessageTooLarge);
                        if !pending_incoming.is_empty() {
                            pending_incoming.push_back(err);
                            terminal_pending = true;
                        } else if let Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) =
                            incoming_tx.try_send(err)
                        {
                            pending_incoming.push_back(returned);
                            terminal_pending = true;
                        } else {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        let _ = timeout(CLOSE_ACK_TIMEOUT, stream.flush()).await;
                        if pending_incoming.is_empty() {
                            break;
                        }
                        terminal_pending = true;
                    }
                    Some(Ok(Message::Binary(_) | Message::Frame(_))) => {
                        let err = Err(TransportError::Protocol(
                            "Responses WebSocket 收到非文本消息".to_owned(),
                        ));
                        if !pending_incoming.is_empty() {
                            pending_incoming.push_back(err);
                            terminal_pending = true;
                        } else if let Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) =
                            incoming_tx.try_send(err)
                        {
                            pending_incoming.push_back(returned);
                            terminal_pending = true;
                        } else {
                            break;
                        }
                    }
                    Some(Err(error)) => {
                        let err = Err(TransportError::WebSocket(error.to_string()));
                        if !pending_incoming.is_empty() {
                            pending_incoming.push_back(err);
                            terminal_pending = true;
                        } else if let Err(tokio::sync::mpsc::error::TrySendError::Full(returned)) =
                            incoming_tx.try_send(err)
                        {
                            pending_incoming.push_back(returned);
                            terminal_pending = true;
                        } else {
                            break;
                        }
                    }
                }
            }
        }
    }
    closed.store(true, Ordering::Release);
    drain_pending_commands(&mut cmd_rx);
}

fn drain_pending_commands(cmd_rx: &mut mpsc::Receiver<WsCommand>) {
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

/// B19：无 `cookie` 首次建连时，按 `tungstenite-rs/src/handshake/client.rs:163-213` 5 次 `HeaderMap::swap_remove`
/// 真实线缆布局，将 `x-codex-installation-id` 移至 `originator` 之后（有 `cookie` 时保持在 `openai-beta` 与 `sec-websocket-extensions` 之间）。
pub(crate) fn align_no_cookie_installation_id_order(headers: &mut Vec<(String, String)>) {
    let has_cookie = headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("cookie"));
    if has_cookie {
        return;
    }
    let Some(orig_idx) = headers
        .iter()
        .position(|(name, _)| name.eq_ignore_ascii_case("originator"))
    else {
        return;
    };
    let Some(inst_idx) = headers
        .iter()
        .position(|(name, _)| name.eq_ignore_ascii_case("x-codex-installation-id"))
    else {
        return;
    };
    if inst_idx > orig_idx + 1 {
        let entry = headers.remove(inst_idx);
        headers.insert(orig_idx + 1, entry);
    }
}

/// 生成 RFC 6455 合规的 16 字节 CSPRNG `Sec-WebSocket-Key`（彻底消除 UUIDv4 固定位特征）。
pub(crate) fn generate_websocket_key() -> Result<String, TransportError> {
    let bytes = random_bytes::<16>()?;
    Ok(BASE64.encode(bytes))
}

/// 依据服务端 101 响应的 `Sec-WebSocket-Extensions` 头严格动态协商 `permessage-deflate` 配置。
/// B19：对齐 RFC 6455 §9.1 与 `tungstenite-rs/src/handshake/client.rs:254-322`：
/// 拒绝任何客户端未提议的未知扩展名、重复扩展或非法 `permessage-deflate` 参数。
pub(crate) fn negotiate_websocket_config(
    response_headers: &[(String, String)],
) -> Result<WebSocketConfig, TransportError> {
    let mut extensions = ExtensionsConfig::default();
    let mut negotiated: Option<DeflateConfig> = None;
    for (_, value) in response_headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-extensions"))
    {
        for element in value.split(',') {
            let trimmed = element.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed = parse_strict_deflate_element(trimmed)?;
            if negotiated.is_some() {
                return Err(TransportError::Protocol(
                    "WebSocket 101 响应重复返回 permessage-deflate 扩展".to_owned(),
                ));
            }
            negotiated = Some(parsed);
        }
    }
    extensions.permessage_deflate = negotiated;
    let mut config = WebSocketConfig::default();
    config.extensions = extensions;
    Ok(config)
}

fn parse_strict_deflate_element(element: &str) -> Result<DeflateConfig, TransportError> {
    let mut params = element.split(';').map(str::trim).filter(|s| !s.is_empty());
    let Some(ext_name) = params.next() else {
        return Err(TransportError::Protocol(
            "WebSocket 101 响应包含空的 Sec-WebSocket-Extensions 项".to_owned(),
        ));
    };
    if !ext_name.eq_ignore_ascii_case("permessage-deflate") {
        return Err(TransportError::Protocol(format!(
            "WebSocket 101 响应返回未提议的扩展：{ext_name}"
        )));
    }
    let mut cfg = DeflateConfig::default();
    let mut seen_server_no_ctx = false;
    let mut seen_client_no_ctx = false;
    let mut seen_server_bits = false;
    let mut seen_client_bits = false;
    for param in params {
        if param.eq_ignore_ascii_case("server_no_context_takeover") {
            if seen_server_no_ctx {
                return Err(TransportError::Protocol(
                    "WebSocket permessage-deflate 包含重复参数：server_no_context_takeover"
                        .to_owned(),
                ));
            }
            seen_server_no_ctx = true;
            cfg.server_no_context_takeover = true;
        } else if param.eq_ignore_ascii_case("client_no_context_takeover") {
            if seen_client_no_ctx {
                return Err(TransportError::Protocol(
                    "WebSocket permessage-deflate 包含重复参数：client_no_context_takeover"
                        .to_owned(),
                ));
            }
            seen_client_no_ctx = true;
            cfg.client_no_context_takeover = true;
        } else if param.eq_ignore_ascii_case("client_max_window_bits") {
            // 对齐 `tungstenite-rs/src/extensions/compression/deflate/config.rs:512-529`：
            // 服务端回显无值 `client_max_window_bits` 表示不收窄客户端窗口，保持默认 15 bits。
            if seen_client_bits {
                return Err(TransportError::Protocol(
                    "WebSocket permessage-deflate 包含重复参数：client_max_window_bits"
                        .to_owned(),
                ));
            }
            seen_client_bits = true;
        } else if let Some((key, val)) = param.split_once('=') {
            let key = key.trim();
            let val = val.trim().trim_matches('"');
            let bits = val.parse::<u8>().map_err(|_| {
                TransportError::Protocol(format!(
                    "WebSocket permessage-deflate 参数值无效：{param}"
                ))
            })?;
            if key.eq_ignore_ascii_case("server_max_window_bits") {
                if seen_server_bits {
                    return Err(TransportError::Protocol(
                        "WebSocket permessage-deflate 包含重复参数：server_max_window_bits"
                            .to_owned(),
                    ));
                }
                seen_server_bits = true;
                cfg = cfg.set_max_window_bits(Role::Server, bits).map_err(|_| {
                    TransportError::Protocol(format!(
                        "WebSocket server_max_window_bits 超出范围：{bits}"
                    ))
                })?;
            } else if key.eq_ignore_ascii_case("client_max_window_bits") {
                if seen_client_bits {
                    return Err(TransportError::Protocol(
                        "WebSocket permessage-deflate 包含重复参数：client_max_window_bits"
                            .to_owned(),
                    ));
                }
                seen_client_bits = true;
                cfg = cfg.set_max_window_bits(Role::Client, bits).map_err(|_| {
                    TransportError::Protocol(format!(
                        "WebSocket client_max_window_bits 超出范围：{bits}"
                    ))
                })?;
            } else {
                return Err(TransportError::Protocol(format!(
                    "WebSocket permessage-deflate 包含未知参数：{key}"
                )));
            }
        } else {
            return Err(TransportError::Protocol(format!(
                "WebSocket permessage-deflate 包含未知或非法参数：{param}"
            )));
        }
    }
    Ok(cfg)
}

fn header_contains_token(headers: &[(String, String)], name: &str, expected: &str) -> bool {
    headers
        .iter()
        .filter(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .any(|(_, value)| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case(expected))
        })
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

    let response = String::from_utf8_lossy(&head_bytes);
    let mut lines = response.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .ok_or_else(|| TransportError::Protocol("握手响应缺少状态码".to_owned()))?;
    let headers = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_owned(), value.trim().to_owned()))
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
        return Err(TransportError::UpstreamStatus {
            status,
            headers,
            message,
        });
    }

    // B19：对齐 RFC 6455 §4.1 & `tungstenite-rs/src/handshake/client.rs:254-322`：
    // 严格校验 101 响应必须携带 Upgrade: websocket、Connection: Upgrade 以及匹配的 Sec-WebSocket-Accept。
    if !header_contains_token(&headers, "upgrade", "websocket") {
        return Err(TransportError::Protocol(
            "WebSocket 101 响应缺少合法的 Upgrade: websocket 头".to_owned(),
        ));
    }
    if !header_contains_token(&headers, "connection", "upgrade") {
        return Err(TransportError::Protocol(
            "WebSocket 101 响应缺少合法的 Connection: Upgrade 头".to_owned(),
        ));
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
        let without = negotiate_websocket_config(&[]).unwrap();
        assert!(without.extensions.permessage_deflate.is_none());

        let with_params = negotiate_websocket_config(&[(
            "Sec-WebSocket-Extensions".to_owned(),
            "permessage-deflate; server_no_context_takeover; client_no_context_takeover; server_max_window_bits=12; client_max_window_bits=11"
                .to_owned(),
        )])
        .unwrap();
        let deflate = with_params
            .extensions
            .permessage_deflate
            .expect("应启用 permessage-deflate");
        assert!(deflate.server_no_context_takeover);
        assert!(deflate.client_no_context_takeover);
        assert_eq!(deflate.server_max_window_bits().get(), 12);
        assert_eq!(deflate.client_max_window_bits().get(), 11);

        // B19：未知扩展与非法参数必须 fail-closed 拒绝
        assert!(negotiate_websocket_config(&[(
            "Sec-WebSocket-Extensions".to_owned(),
            "x-unknown-ext".to_owned(),
        )])
        .is_err());
        assert!(negotiate_websocket_config(&[(
            "Sec-WebSocket-Extensions".to_owned(),
            "permessage-deflate; server_max_window_bits=99".to_owned(),
        )])
        .is_err());
        assert!(negotiate_websocket_config(&[(
            "Sec-WebSocket-Extensions".to_owned(),
            "permessage-deflate; foo=bar".to_owned(),
        )])
        .is_err());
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
            max_message_bytes: None,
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
                max_message_bytes: None,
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

    #[tokio::test]
    async fn slice3_b19_ws_actor_answers_ping_when_incoming_channel_is_full() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let client_ws = WebSocketStream::from_raw_socket(
            Box::new(client_io) as Box<dyn AsyncIo>,
            Role::Client,
            None,
        )
        .await;
        let mut server_ws = WebSocketStream::from_raw_socket(
            Box::new(server_io) as Box<dyn AsyncIo>,
            Role::Server,
            None,
        )
        .await;
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        // 极小容量 1：快速塞满 incoming_tx 模拟慢消费背压
        let (incoming_tx, mut incoming_rx) = mpsc::channel(1);
        let closed = Arc::new(AtomicBool::new(false));
        let actor_closed = Arc::clone(&closed);
        let handle = tokio::spawn(async move {
            ws_actor_loop(client_ws, cmd_rx, incoming_tx, actor_closed).await;
        });

        // 连发 2 条文本帧：第 1 条填满容量 1 的 incoming_tx，第 2 条真正溢入 pending_incoming 背压队列；
        // 再发 Ping：即便 pending_incoming 非空且下游尚未消费，actor 也必须立刻回复 Pong。
        server_ws.send(Message::Text("msg-1".into())).await.unwrap();
        server_ws.send(Message::Text("msg-2".into())).await.unwrap();
        server_ws
            .send(Message::Ping(Bytes::from_static(b"hb")))
            .await
            .unwrap();
        let reply = timeout(Duration::from_secs(1), server_ws.next())
            .await
            .expect("慢消费且 pending_incoming 非空时仍须及时回复 Pong")
            .unwrap()
            .unwrap();
        assert_eq!(reply, Message::Pong(Bytes::from_static(b"hb")));

        // 下游恢复消费后按原序完整收到 msg-1 与 msg-2
        assert_eq!(incoming_rx.recv().await.unwrap().unwrap(), "msg-1");
        assert_eq!(incoming_rx.recv().await.unwrap().unwrap(), "msg-2");
        drop(cmd_tx);
        drop(incoming_rx);
        let _ = timeout(Duration::from_secs(1), handle).await;
    }

    #[test]
    fn round1_deflate_accepts_bare_client_max_window_bits_and_rejects_duplicates() {
        let cfg = parse_strict_deflate_element(
            "permessage-deflate; server_no_context_takeover; client_max_window_bits",
        )
        .expect("服务端回显无值 client_max_window_bits 必须放行");
        assert!(cfg.server_no_context_takeover);

        let err = parse_strict_deflate_element(
            "permessage-deflate; server_no_context_takeover; server_no_context_takeover",
        )
        .expect_err("重复 deflate 参数必须拒绝");
        assert!(err.to_string().contains("重复参数"));
    }

    #[test]
    fn slice3_b19_no_cookie_installation_id_matches_tungstenite_swap_remove() {
        let mut no_cookie = vec![
            ("Connection".to_owned(), "Upgrade".to_owned()),
            ("Upgrade".to_owned(), "websocket".to_owned()),
            ("Sec-WebSocket-Version".to_owned(), "13".to_owned()),
            ("chatgpt-account-id".to_owned(), "acct".to_owned()),
            ("authorization".to_owned(), "Bearer t".to_owned()),
            ("user-agent".to_owned(), "ua".to_owned()),
            ("originator".to_owned(), "codex-tui".to_owned()),
            ("version".to_owned(), "0.178.0".to_owned()),
            ("openai-beta".to_owned(), "beta".to_owned()),
            ("x-codex-installation-id".to_owned(), "inst-1".to_owned()),
            ("sec-websocket-extensions".to_owned(), "permessage-deflate".to_owned()),
        ];
        align_no_cookie_installation_id_order(&mut no_cookie);
        let names: Vec<&str> = no_cookie.iter().map(|(k, _)| k.as_str()).collect();
        let orig = names.iter().position(|k| *k == "originator").unwrap();
        let inst = names.iter().position(|k| *k == "x-codex-installation-id").unwrap();
        assert_eq!(inst, orig + 1, "无 cookie 时 x-codex-installation-id 应紧跟 originator: {names:?}");

        let mut with_cookie = vec![
            ("Connection".to_owned(), "Upgrade".to_owned()),
            ("Upgrade".to_owned(), "websocket".to_owned()),
            ("Sec-WebSocket-Version".to_owned(), "13".to_owned()),
            ("cookie".to_owned(), "__cf_bm=abc".to_owned()),
            ("originator".to_owned(), "codex-tui".to_owned()),
            ("openai-beta".to_owned(), "beta".to_owned()),
            ("x-codex-installation-id".to_owned(), "inst-1".to_owned()),
            ("sec-websocket-extensions".to_owned(), "permessage-deflate".to_owned()),
        ];
        align_no_cookie_installation_id_order(&mut with_cookie);
        let wc_names: Vec<&str> = with_cookie.iter().map(|(k, _)| k.as_str()).collect();
        assert!(
            wc_names.iter().position(|k| *k == "openai-beta").unwrap()
                < wc_names.iter().position(|k| *k == "x-codex-installation-id").unwrap(),
            "有 cookie 时 x-codex-installation-id 保持在 openai-beta 之后"
        );
    }
}
