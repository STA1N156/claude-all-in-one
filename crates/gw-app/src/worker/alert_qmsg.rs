//! 号池熔断与预警的 Qmsg 酱（QQ 推送）独立并行告警通道。
//!
//! 与 Webhook（`notify.rs` / `settings.pool_breaker_notify_url`）和 SMTP 邮件
//! （`alert_email.rs` / `GW_ALERT_SMTP_*`）完全独立、失败隔离：三条通道可同时配置、
//! 各自在独立后台任务中发送，任一通道未配置或发送失败绝不影响另外两条通道或熔断本身。
//!
//! 配置只从环境变量读取（worker 启动时读一次），不进库 / 热设置（地址内含 Qmsg 密钥）：
//!
//! | 变量 | 说明 |
//! |---|---|
//! | `GW_ALERT_QMSG_URL` | Qmsg 推送完整 URL（如 `https://qmsg.zendee.cn/send/<key>` 或 `/group/<key>`） |
//! | `GW_ALERT_QMSG_QQ` | 可选，逗号分隔的接收 QQ 号（留空则使用 Qmsg 后台默认接收者） |

use std::sync::OnceLock;

use super::pool_breaker::{notify_text, Trip};

const ENV_URL: &str = "GW_ALERT_QMSG_URL";
const ENV_QQ: &str = "GW_ALERT_QMSG_QQ";

/// Qmsg 告警配置。`Debug` 手写：完整 URL（含密钥）永远打码，只保留 host。
#[derive(Clone)]
pub struct QmsgConfig {
    url: String,
    host: String,
    qq: Option<String>,
}

impl std::fmt::Debug for QmsgConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QmsgConfig")
            .field("host", &self.host)
            .field("url", &"***")
            .field("has_qq", &self.qq.is_some())
            .finish()
    }
}

impl QmsgConfig {
    /// 从「键 → 值」查表构造。生产传 `std::env::var`，测试传假表（不碰进程环境变量）。
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let Some(url) = get(ENV_URL)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        else {
            return Err(format!("缺少环境变量 {ENV_URL}"));
        };
        let parsed = reqwest::Url::parse(&url).map_err(|_| format!("{ENV_URL} 不是合法 URL"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!("{ENV_URL} 仅支持 http/https"));
        }
        let host = parsed
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| format!("{ENV_URL} 缺少主机名"))?
            .to_ascii_lowercase();
        let is_loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]");
        if parsed.scheme() != "https" && !is_loopback {
            return Err(format!("{ENV_URL} 非本机回环地址必须使用 https"));
        }
        let qq = get(ENV_QQ)
            .map(|v| {
                v.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .filter(|v| !v.is_empty());
        Ok(Self { url, host, qq })
    }
}

/// 进程级配置：启动时 [`init_from_env`] 写一次；`None` = Qmsg 通道关闭。
static CONFIG: OnceLock<Option<QmsgConfig>> = OnceLock::new();

/// 读取独立 Qmsg 通道已配置的推送地址（仅用于同端点跨通道去重，绝不写入日志）。
pub(crate) fn configured_url() -> Option<String> {
    CONFIG.get().and_then(Option::as_ref).map(|c| c.url.clone())
}

/// worker 启动时调用一次（在启用号池熔断生命周期的 worker 上）。打一行日志说明开没开。
pub fn init_from_env() {
    let cfg = match QmsgConfig::from_lookup(|k| std::env::var(k).ok()) {
        Ok(c) => {
            tracing::info!(
                host = %c.host,
                has_qq = c.qq.is_some(),
                "号池熔断 Qmsg 并行告警通道已启用"
            );
            Some(c)
        }
        Err(e) => {
            tracing::info!("号池熔断 Qmsg 并行告警通道未启用:{e}");
            None
        }
    };
    if CONFIG.set(cfg).is_err() {
        tracing::debug!("号池熔断 Qmsg 告警配置已初始化过,忽略重复调用");
    }
}

/// 熔断告警：已配置时在独立后台任务发送，立即返回；未配置或无 tokio 运行时则静默跳过。
pub fn spawn_trip_alert(trip: &Trip) {
    spawn_text(notify_text(trip), "号池熔断");
}

/// 单号异常预警（供后续号池预警路径复用）：独立后台任务发送，失败只记日志。
#[allow(dead_code)]
pub fn spawn_warning(text: String) {
    spawn_text(text, "号池预警");
}

fn spawn_text(text: String, tag: &'static str) {
    let Some(cfg) = CONFIG.get().and_then(Option::as_ref).cloned() else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        match send(&cfg, &text).await {
            Ok(()) => tracing::info!(host = %cfg.host, "{tag}:Qmsg 告警已发送"),
            // `send_qmsg` 已剥离 URL（含密钥），日志只留脱敏后的错误。
            Err(e) => tracing::warn!(host = %cfg.host, "{tag}:Qmsg 告警发送失败: {e}"),
        }
    });
}

async fn send(cfg: &QmsgConfig, text: &str) -> Result<(), String> {
    let http = crate::notify::build_qmsg_http_client()
        .map_err(|e| format!("Qmsg HTTP 客户端构造失败: {e}"))?;
    crate::notify::send_qmsg(&http, &cfg.url, text, cfg.qq.as_deref()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn missing_blank_or_invalid_url_disables_without_leaking_values() {
        let err = QmsgConfig::from_lookup(env(&[])).unwrap_err();
        assert!(err.contains(ENV_URL), "{err}");

        let err = QmsgConfig::from_lookup(env(&[(ENV_URL, "   ")])).unwrap_err();
        assert!(err.contains(ENV_URL), "{err}");

        let err = QmsgConfig::from_lookup(env(&[(ENV_URL, "not-a-url-secret123")])).unwrap_err();
        assert!(err.contains(ENV_URL) && !err.contains("secret123"), "{err}");

        let err = QmsgConfig::from_lookup(env(&[(ENV_URL, "ftp://qmsg.zendee.cn/send/secret")]))
            .unwrap_err();
        assert!(err.contains(ENV_URL) && !err.contains("secret"), "{err}");

        let err = QmsgConfig::from_lookup(env(&[(ENV_URL, "http://qmsg.zendee.cn/send/secret")]))
            .unwrap_err();
        assert!(err.contains("https") && !err.contains("secret"), "{err}");
    }

    #[test]
    fn valid_config_normalizes_qq_and_masks_secret_url_in_debug() {
        let cfg = QmsgConfig::from_lookup(env(&[
            (ENV_URL, "  https://qmsg.zendee.cn/v3/send/my-secret-key-999  "),
            (ENV_QQ, " 10001 , , 10002 "),
        ]))
        .unwrap();
        assert_eq!(cfg.host, "qmsg.zendee.cn");
        assert_eq!(cfg.qq.as_deref(), Some("10001,10002"));
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("my-secret-key-999"), "{dbg}");
        assert!(dbg.contains("***") && dbg.contains("qmsg.zendee.cn"), "{dbg}");
    }

    #[tokio::test]
    async fn send_posts_sanitized_form_and_checks_app_level_receipt() {
        async fn run_stub(raw_response: &'static str) -> (String, Result<(), String>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut tmp = [0u8; 1024];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&raw[..pos]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if raw.len() >= end + content_len {
                            break;
                        }
                    }
                }
                sock.write_all(raw_response.as_bytes()).await.unwrap();
                String::from_utf8_lossy(&raw).to_string()
            });

            let cfg = QmsgConfig::from_lookup(env(&[
                (ENV_URL, &format!("http://{addr}/send/secret-token")),
                (ENV_QQ, "123456"),
            ]))
            .unwrap();
            let res = send(
                &cfg,
                "🚨 AGY agy-1-32463494 https://secret.example/x IP 10.0.0.1",
            )
            .await;
            let raw_req = tokio::time::timeout(std::time::Duration::from_secs(5), server)
                .await
                .expect("stub server timeout")
                .unwrap();
            (raw_req, res)
        }

        let ok_resp = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 39\r\nConnection: close\r\n\r\n",
            r#"{"success":true,"reason":"ok","code":0}"#
        );
        let (raw_req, res) = run_stub(ok_resp).await;
        assert!(res.is_ok(), "{res:?}");
        let lower = raw_req.to_ascii_lowercase();
        assert!(
            lower.contains("content-type: application/x-www-form-urlencoded"),
            "{raw_req}"
        );
        assert!(raw_req.contains("qq=123456"), "{raw_req}");
        assert!(raw_req.contains("agy-1-3246-3494"), "长数字应清洗分段: {raw_req}");
        assert!(!raw_req.contains("secret.example"), "URL 须剥离: {raw_req}");
        assert!(!raw_req.contains("10.0.0.1"), "IP 须替换: {raw_req}");

        let err_body = r#"{"success":false,"reason":"包含敏感信息","code":0}"#;
        let err_resp = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                err_body.len(),
                err_body
            )
            .into_boxed_str(),
        );
        let (_, err_res) = run_stub(err_resp).await;
        let err = err_res.unwrap_err();
        assert!(err.contains("包含敏感信息"), "{err}");

        // 200 HTML 网关错误页不得被误判为成功
        let html_resp = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 23\r\nConnection: close\r\n\r\n<html>error page</html>";
        let (_, html_res) = run_stub(html_resp).await;
        assert!(html_res.is_err(), "HTML 200 不得判成功: {html_res:?}");

        // 302 重定向不得自动跟随（避免推送密钥泄露）
        let redir_resp = "HTTP/1.1 302 Found\r\nLocation: https://evil.example/leak\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (_, redir_res) = run_stub(redir_resp).await;
        assert!(redir_res.is_err(), "302 重定向不得跟随或判成功: {redir_res:?}");
    }
}
