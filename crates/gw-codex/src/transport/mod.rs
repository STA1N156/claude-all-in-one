//! Codex 的 WebSocket 主传输、HTTP 回退和会话行为。

pub mod http;
mod net;
pub mod session;
pub mod stream;
pub mod ws;

use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

#[derive(Clone, Debug)]
pub struct TransportConfig {
    /// 每个账号显式指定的 HTTP/HTTPS CONNECT 代理，不读取进程代理环境。
    pub proxy_url: Option<String>,
    /// 测试或私有上游使用的额外 CA，不读取 CODEX_CA_CERTIFICATE 等环境变量。
    pub ca_certificate: Option<PathBuf>,
    pub connect_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_connections: usize,
    pub websocket_retries: usize,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            proxy_url: None,
            ca_certificate: None,
            connect_timeout: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(300),
            max_connections: 32,
            websocket_retries: 2,
        }
    }
}

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("连接或流等待超时")]
    Timeout,
    #[error("网络 I/O：{0}")]
    Io(#[from] std::io::Error),
    #[error("URL 或代理配置无效：{0}")]
    Url(String),
    #[error("TLS 配置或握手失败：{0}")]
    Tls(String),
    #[error("HTTP 传输失败：{0}")]
    Http(String),
    #[error("WebSocket 传输失败：{0}")]
    WebSocket(String),
    #[error("上游协议错误：{0}")]
    Protocol(String),
    #[error("previous_response_id 已失效，需要重发完整请求")]
    PreviousResponseNotFound,
    #[error("WebSocket 到达连接时限，需要新建连接")]
    WebSocketConnectionLimitReached,
    #[error("正式请求已写出：{0}")]
    RequestWritten(Box<TransportError>),
    #[error("上游返回状态 {status}：{message}")]
    UpstreamStatus { status: u16, message: String },
    #[error("上游错误事件：{body}")]
    UpstreamEvent { status: Option<u16>, body: String },
    #[error("JSON 解析失败：{0}")]
    Json(#[from] serde_json::Error),
    #[error("请求改写失败：{0}")]
    Rewrite(#[from] crate::rewrite::RewriteError),
}
