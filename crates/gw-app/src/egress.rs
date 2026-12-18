//! 出口绑定 —— 多进程防关联的核心(🟣自创,三参考项目都不做源IP绑定)。
//!
//! 每个 worker 进程按 [`EgressConfig`] 构造一个**固定出口**的 HTTP client:
//! - `Direct`:系统默认出口
//! - `LocalIp`:reqwest `local_address` 绑定本机源 IP(单机双 IPv4)
//! - `Proxy`:走外部代理(固定 IP 代理池)
//!
//! ⚠️ Phase 3 待实测:`local_address` 对 Kiro 上游(纯 IPv4)是否生效。

use std::net::IpAddr;
use std::time::Duration;

use gw_core::config::EgressConfig;
use reqwest::Client;

/// 按 egress 配置构造 HTTP client。
///
/// 整个 worker 进程的上游请求(发包/刷新/usage)都用这个 client,
/// 保证同出口一致性(static_flow 的代理一致性铁律,见 IMPROVEMENTS §2.3)。
pub fn build_client(egress: &EgressConfig, timeout_secs: u64) -> anyhow::Result<Client> {
    build_client_inner(egress, timeout_secs, false, false)
}

/// 严格安全版出口 HTTP client（供 `google-plan` 独立与嵌入式 3P 通道使用）：
/// 在保留全部 [`EgressConfig`] 出口绑定语义的同时，显式施加 15s `connect_timeout`
/// 与 `redirect::Policy::none()`（禁止自动跟随 3xx 跳转泄漏 Bearer / DPoP 鉴权头）。
pub fn build_strict_client(egress: &EgressConfig, timeout_secs: u64) -> anyhow::Result<Client> {
    build_client_inner(egress, timeout_secs, true, false)
}

/// Kiro 组使用独立 client，出口配置不变，仅固定 HTTP/1.1。
pub fn build_kiro_client(egress: &EgressConfig, timeout_secs: u64) -> anyhow::Result<Client> {
    build_client_inner(egress, timeout_secs, false, true)
}

fn build_client_inner(
    egress: &EgressConfig,
    timeout_secs: u64,
    strict: bool,
    http1_only: bool,
) -> anyhow::Result<Client> {
    // 0(含 SystemConfig::default() 给的零值)视为未设,回落默认(2026-11-24 起 3600s)——见
    // DEFAULT_UPSTREAM_TIMEOUT_SECS。绝不让 timeout(0)（reqwest 语义=瞬时超时）落地。
    let timeout_secs = if timeout_secs == 0 {
        gw_core::config::DEFAULT_UPSTREAM_TIMEOUT_SECS
    } else {
        timeout_secs
    };
    let mut builder = Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(60));

    builder = if strict {
        builder
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
    } else {
        // box 网关携带独立网络 token，禁止该域的跳转泄漏自定义鉴权头。
        builder.redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt
                .previous()
                .last()
                .and_then(|u| u.host_str())
                .is_some_and(|h| h.ends_with(".cursorvm.com"))
            {
                attempt.stop()
            } else {
                reqwest::redirect::Policy::default().redirect(attempt)
            }
        }))
    };
    if http1_only {
        builder = builder.http1_only();
    }

    match egress {
        EgressConfig::Direct => {
            if strict {
                // 仅 google-plan 严格客户端关闭环境变量代理，不改变其他既有 provider 出口语义。
                builder = builder.no_proxy();
            }
        }
        EgressConfig::LocalIp { address } => {
            let ip: IpAddr = address
                .parse()
                .map_err(|e| anyhow::anyhow!("egress local_ip 地址非法 '{address}': {e}"))?;
            if strict {
                builder = builder.no_proxy().local_address(ip);
            } else {
                builder = builder.local_address(ip);
            }
            tracing::info!(%ip, "egress 绑定本机源 IP");
        }
        EgressConfig::Proxy {
            url,
            username,
            password,
        } => {
            let effective_url = if strict {
                normalize_proxy_url(url)
            } else {
                url.to_string()
            };
            let redacted = redact_proxy_url(&effective_url);
            let mut secrets: Vec<&str> = Vec::new();
            if let Some(u) = username.as_deref().filter(|s| !s.is_empty()) {
                secrets.push(u);
            }
            if let Some(p) = password.as_deref().filter(|s| !s.is_empty()) {
                secrets.push(p);
            }
            let mut proxy = reqwest::Proxy::all(&effective_url).map_err(|e| {
                let msg = scrub_error_message(&e.to_string(), &[url, &effective_url], &secrets);
                anyhow::anyhow!("egress 代理 URL 非法 '{redacted}': {msg}")
            })?;
            if let (Some(u), Some(p)) = (username, password) {
                proxy = proxy.basic_auth(u, p);
            }
            builder = builder.proxy(proxy);
            tracing::info!(url = %redacted, "egress 走外部代理");
        }
    }

    builder.build().map_err(|e| {
        let msg = match egress {
            EgressConfig::Proxy {
                url,
                username,
                password,
            } => {
                let effective_url = if strict {
                    normalize_proxy_url(url)
                } else {
                    url.to_string()
                };
                let mut secrets: Vec<&str> = Vec::new();
                if let Some(u) = username.as_deref().filter(|s| !s.is_empty()) {
                    secrets.push(u);
                }
                if let Some(p) = password.as_deref().filter(|s| !s.is_empty()) {
                    secrets.push(p);
                }
                scrub_error_message(&e.to_string(), &[url, &effective_url], &secrets)
            }
            _ => e.to_string(),
        };
        anyhow::anyhow!("egress HTTP client 构造失败: {msg}")
    })
}

/// 将 `socks5://`（不区分大小写）规范化为 `socks5h://`，确保 DNS 解析在代理端执行，
/// 防止本机出口直连 DNS 泄漏真实源 IP。
pub fn normalize_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("socks5://"))
    {
        format!("socks5h://{}", &trimmed[9..])
    } else {
        trimmed.to_string()
    }
}

/// 剥离代理 URL 中的 `user:pass@` / token-only `token@` 凭据段、脱敏查询参数值并剥离 `#fragment`，
/// 防止日志、报错与健康快照泄漏明文密码或代理令牌。
pub fn redact_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let no_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let (base, query_opt) = match no_frag.find('?') {
        Some(q) => (&no_frag[..q], Some(&no_frag[q + 1..])),
        None => (no_frag, None),
    };
    let redacted_base = if let Some(scheme_end) = base.find("://") {
        let after_scheme = &base[scheme_end + 3..];
        let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            format!(
                "{}://{}{}",
                &base[..scheme_end],
                &authority[at_pos + 1..],
                &after_scheme[authority_end..]
            )
        } else {
            base.to_string()
        }
    } else if let Some(at_pos) = base.rfind('@') {
        base[at_pos + 1..].to_string()
    } else {
        base.to_string()
    };
    match query_opt {
        Some(query) if !query.is_empty() => {
            let masked = query
                .split('&')
                .map(|part| match part.split_once('=') {
                    Some((k, _)) if !k.is_empty() => format!("{k}=***"),
                    _ => "***".to_string(),
                })
                .collect::<Vec<_>>()
                .join("&");
            format!("{redacted_base}?{masked}")
        }
        _ => redacted_base,
    }
}

/// 清理错误消息中可能携带的代理 URL 凭据（含 `user:pass@`、token-only `token@`、查询参数、片段）
/// 与独立传入的凭据字面量。
pub fn scrub_error_message(
    raw_err: &str,
    sensitive_urls: &[&str],
    extra_secrets: &[&str],
) -> String {
    let mut out = raw_err.to_string();
    let mut extracted_secrets: Vec<String> = Vec::new();
    for raw in sensitive_urls {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let redacted = redact_proxy_url(trimmed);
        if redacted != trimmed {
            out = out.replace(trimmed, &redacted);
        }
        if let Some(scheme_end) = trimmed.find("://") {
            let after = &trimmed[scheme_end + 3..];
            let auth_end = after.find(['/', '?', '#']).unwrap_or(after.len());
            let authority = &after[..auth_end];
            if let Some(at_pos) = authority.rfind('@') {
                let userinfo = &authority[..at_pos];
                if !userinfo.is_empty() {
                    extracted_secrets.push(format!("{userinfo}@"));
                    if let Some((u, p)) = userinfo.split_once(':') {
                        if !u.is_empty() {
                            extracted_secrets.push(format!("{u}:"));
                        }
                        if p.len() >= 3 {
                            extracted_secrets.push(p.to_string());
                        }
                    } else if userinfo.len() >= 3 {
                        extracted_secrets.push(userinfo.to_string());
                    }
                }
            }
        }
    }
    let mut scrubbed = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(scheme_pos) = rest.find("://") {
        let prefix = &rest[..scheme_pos];
        let scheme_start = prefix
            .rmatch_indices(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .next()
            .map(|(i, m)| i + m.len())
            .unwrap_or(0);
        scrubbed.push_str(&rest[..scheme_start]);
        let url_tail = &rest[scheme_start..];
        let url_end = url_tail
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '\'' | '"' | ')' | ']' | '}' | '>' | ',')
            })
            .unwrap_or(url_tail.len());
        let candidate = &url_tail[..url_end];
        if candidate.contains('@') || candidate.contains('?') || candidate.contains('#') {
            scrubbed.push_str(&redact_proxy_url(candidate));
        } else {
            scrubbed.push_str(candidate);
        }
        rest = &url_tail[url_end..];
    }
    scrubbed.push_str(rest);
    out = scrubbed;
    for secret in extra_secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "***");
        }
    }
    for secret in &extracted_secrets {
        out = out.replace(secret, "***");
    }
    out
}

fn embed_proxy_credentials(normalized: &str, username: &str, password: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(normalized) {
        if parsed.username().is_empty() && parsed.password().is_none() {
            let _ = parsed.set_username(username);
            let _ = parsed.set_password(Some(password));
            return parsed.to_string();
        }
    }
    normalized.to_string()
}

/// 将 worker 级出口元数据注入 provider 配置 JSON（供 `GooglePlanProvider` 的 `EgressResolver`
/// 感知 worker 回退出口并为每个 `account_id` 构造独立隔离连接池）。
pub(crate) fn inject_worker_egress(cfg: &mut serde_json::Value, egress: &EgressConfig) {
    if !cfg.is_object() {
        *cfg = serde_json::json!({});
    }
    let Some(map) = cfg.as_object_mut() else {
        return;
    };
    match egress {
        EgressConfig::Direct => {
            map.insert("worker_egress".into(), serde_json::json!("direct"));
        }
        EgressConfig::LocalIp { address } => {
            let trimmed = address.trim();
            if !trimmed.is_empty() {
                map.insert("worker_local_ip".into(), serde_json::json!(trimmed));
            }
        }
        EgressConfig::Proxy {
            url,
            username,
            password,
        } => {
            let normalized = normalize_proxy_url(url);
            let effective = match (username.as_deref(), password.as_deref()) {
                (Some(u), Some(p)) => embed_proxy_credentials(&normalized, u, p),
                _ => normalized,
            };
            if !effective.is_empty() {
                map.insert("worker_proxy".into(), serde_json::json!(effective));
            }
        }
    }
}

/// 出口的人类可读描述(日志/admin 用，代理 URL 自动剥离 userinfo 凭据)。
pub fn describe(egress: &EgressConfig) -> String {
    match egress {
        EgressConfig::Direct => "direct".into(),
        EgressConfig::LocalIp { address } => format!("local_ip:{address}"),
        EgressConfig::Proxy { url, .. } => format!("proxy:{}", redact_proxy_url(url)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_direct_client() {
        assert!(build_client(&EgressConfig::Direct, 720).is_ok());
    }

    #[test]
    fn build_kiro_http1_client() {
        assert!(build_kiro_client(&EgressConfig::Direct, 720).is_ok());
    }

    #[test]
    fn build_local_ip_client() {
        // 回环地址一定可解析(绑定到回环出口在构造期不报错)。
        let cfg = EgressConfig::LocalIp {
            address: "127.0.0.1".into(),
        };
        assert!(build_client(&cfg, 720).is_ok());
    }

    #[test]
    fn build_local_ip_rejects_garbage() {
        let cfg = EgressConfig::LocalIp {
            address: "not-an-ip".into(),
        };
        assert!(build_client(&cfg, 720).is_err());
    }

    #[test]
    fn build_with_zero_timeout_falls_back_to_default() {
        // 0(含 SystemConfig::default() 给的零值)必须回落默认而非 timeout(0)。
        assert!(build_client(&EgressConfig::Direct, 0).is_ok());
    }

    #[test]
    fn describe_variants() {
        assert_eq!(describe(&EgressConfig::Direct), "direct");
        assert_eq!(
            describe(&EgressConfig::LocalIp {
                address: "1.2.3.4".into()
            }),
            "local_ip:1.2.3.4"
        );
        assert_eq!(
            describe(&EgressConfig::Proxy {
                url: "http://alice:s3cr3t@1.2.3.4:8080".into(),
                username: None,
                password: None,
            }),
            "proxy:http://1.2.3.4:8080"
        );
    }

    #[test]
    fn build_client_proxy_error_redacts_userinfo() {
        let cfg = EgressConfig::Proxy {
            url: "http://alice:super_secret_pw@bad host:9999".into(),
            username: None,
            password: None,
        };
        let err = build_client(&cfg, 60).unwrap_err().to_string();
        assert!(!err.contains("super_secret_pw"), "代理错误消息不得泄漏密码: {err}");
        assert!(!err.contains("alice:"), "代理错误消息不得泄漏用户名: {err}");
    }

    #[test]
    fn build_strict_client_supports_egress_variants_and_redacts_proxy_error() {
        assert!(build_strict_client(&EgressConfig::Direct, 0).is_ok());
        assert!(build_strict_client(
            &EgressConfig::LocalIp {
                address: "127.0.0.1".into(),
            },
            60
        )
        .is_ok());
        let bad_proxy = EgressConfig::Proxy {
            url: "http://bob:strict_pw@bad host:9999".into(),
            username: None,
            password: None,
        };
        let err = build_strict_client(&bad_proxy, 60).unwrap_err().to_string();
        assert!(!err.contains("strict_pw"), "代理错误消息不得泄漏密码: {err}");
        assert!(!err.contains("bob:"), "代理错误消息不得泄漏用户名: {err}");
    }

    #[tokio::test]
    async fn build_strict_client_never_follows_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let srv = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/leaked\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let client = build_strict_client(&EgressConfig::Direct, 10).unwrap();
        let resp = client
            .get(format!("http://{addr}/start"))
            .header("authorization", "Bearer secret-token")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "strict client 必须禁止跟随 3xx 重定向"
        );
        let _ = srv.await;
    }

    #[test]
    fn normalize_proxy_url_converts_socks5_to_socks5h() {
        assert_eq!(
            normalize_proxy_url("socks5://user:pass@1.2.3.4:1080"),
            "socks5h://user:pass@1.2.3.4:1080"
        );
        assert_eq!(
            normalize_proxy_url("SOCKS5://1.2.3.4:1080"),
            "socks5h://1.2.3.4:1080"
        );
        assert_eq!(
            normalize_proxy_url("socks5h://1.2.3.4:1080"),
            "socks5h://1.2.3.4:1080"
        );
        assert_eq!(
            normalize_proxy_url("http://1.2.3.4:8080"),
            "http://1.2.3.4:8080"
        );
    }

    #[test]
    fn redact_and_scrub_cover_token_only_userinfo_query_params_and_fragments() {
        assert_eq!(
            redact_proxy_url("http://secret_token_only@1.2.3.4:8080"),
            "http://1.2.3.4:8080"
        );
        assert_eq!(
            redact_proxy_url("socks5h://u:p@1.2.3.4:1080/path?api_key=sekret&k=v#frag"),
            "socks5h://1.2.3.4:1080/path?api_key=***&k=***"
        );
        assert_eq!(
            redact_proxy_url("http://1.2.3.4:8080?baretoken"),
            "http://1.2.3.4:8080?***"
        );
        let raw = "invalid proxy url http://tok_only@bad host:9999?token=s3cr3t#hash extra pw_literal";
        let scrubbed = scrub_error_message(
            raw,
            &["http://tok_only@bad host:9999?token=s3cr3t#hash"],
            &["pw_literal"],
        );
        assert!(!scrubbed.contains("tok_only"), "{scrubbed}");
        assert!(!scrubbed.contains("s3cr3t"), "{scrubbed}");
        assert!(!scrubbed.contains("pw_literal"), "{scrubbed}");
        assert!(!scrubbed.contains("#hash"), "{scrubbed}");
    }

    #[test]
    fn inject_worker_egress_sets_provider_metadata_and_normalizes_socks5() {
        let mut direct_cfg = serde_json::Value::Null;
        inject_worker_egress(&mut direct_cfg, &EgressConfig::Direct);
        assert_eq!(direct_cfg["worker_egress"], "direct");

        let mut ip_cfg = serde_json::json!({});
        inject_worker_egress(
            &mut ip_cfg,
            &EgressConfig::LocalIp {
                address: "127.0.0.1".into(),
            },
        );
        assert_eq!(ip_cfg["worker_local_ip"], "127.0.0.1");

        let mut proxy_cfg = serde_json::json!({});
        inject_worker_egress(
            &mut proxy_cfg,
            &EgressConfig::Proxy {
                url: "socks5://127.0.0.1:1080".into(),
                username: Some("alice".into()),
                password: Some("p@ss".into()),
            },
        );
        let wp = proxy_cfg["worker_proxy"].as_str().unwrap();
        assert!(wp.starts_with("socks5h://"), "socks5 必须归一为 socks5h: {wp}");
        assert!(wp.contains("alice:p%40ss@127.0.0.1:1080"), "{wp}");
    }

    #[test]
    fn normalize_and_scrub_handle_multibyte_utf8_without_panicking() {
        assert_eq!(normalize_proxy_url("http://代理:8080"), "http://代理:8080");
        assert_eq!(normalize_proxy_url("代理://foo"), "代理://foo");
        assert_eq!(
            normalize_proxy_url("SoCkS5://代理:1080"),
            "socks5h://代理:1080"
        );

        let err = "代理失败：http://alice:supersecret@1.2.3.4:8080/path?token=abc#frag";
        let scrubbed = scrub_error_message(err, &[], &[]);
        assert!(!scrubbed.contains("supersecret"), "scrubbed={scrubbed}");
        assert!(!scrubbed.contains("abc"), "scrubbed={scrubbed}");
        assert!(!scrubbed.contains("frag"), "scrubbed={scrubbed}");
        assert!(
            scrubbed.starts_with("代理失败：http://1.2.3.4:8080/path?token=***"),
            "scrubbed={scrubbed}"
        );
    }

    /// 起一个只收一条请求的「HTTP 代理」:记下原始请求头,回一个带 `content-encoding: gzip`
    /// 但正文**不是** gzip 的响应。客户端若开了自动解压会解码失败,没开则原样拿到字节。
    async fn capture_one_request_via_proxy(
        client_for: impl FnOnce(&EgressConfig) -> Client,
    ) -> (String, Result<String, String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let body = b"not-really-gzip";
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(body).await.unwrap();
            sock.flush().await.unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        });
        // 显式代理指向本地监听:明文 http 目标走 absolute-form 直发,请求头原样可见,也不受宿主机代理环境变量影响。
        let egress = EgressConfig::Proxy {
            url: format!("http://{addr}"),
            username: None,
            password: None,
        };
        let client = client_for(&egress);
        let resp = client.get("http://upstream.invalid/probe").send().await;
        let body = match resp {
            Ok(r) => r.text().await.map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        (server.await.unwrap(), body)
    }

    /// 审查 M1 回归:workspace 的 reqwest 不得打开 gzip/brotli/deflate feature —— 共享出口构造出的
    /// 普通(非 3P)client 不能自动加 `accept-encoding`,也不能自动解压(否则 Kiro/AGY/Cursor/dario
    /// 等所有号池的出站报文都会多一个官方客户端没有的头)。3P 通道自己按请求声明并手动解压。
    #[tokio::test]
    async fn shared_egress_clients_send_no_accept_encoding_and_never_auto_decompress() {
        for strict in [false, true] {
            let (raw, body) = capture_one_request_via_proxy(|egress| {
                if strict {
                    build_strict_client(egress, 30).unwrap()
                } else {
                    build_client(egress, 30).unwrap()
                }
            })
            .await;
            let lower = raw.to_ascii_lowercase();
            assert!(lower.starts_with("get http://upstream.invalid/probe"), "strict={strict} raw={raw}");
            assert!(
                !lower.contains("accept-encoding"),
                "strict={strict}: 共享出口 client 不得自动加 accept-encoding,实际请求:\n{raw}"
            );
            assert_eq!(
                body.as_deref(),
                Ok("not-really-gzip"),
                "strict={strict}: reqwest 不得按 content-encoding 自动解压"
            );
        }
    }
}
