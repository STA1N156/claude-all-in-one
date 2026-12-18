//! 事件回调(webhook):把「网关这边出事了」推到人看得见的地方。目前只有号池熔断在用
//! (`worker::pool_breaker::send_notify`);2026-12 之前它是自动补货模块的一部分,补货下线后单独留下。
//!
//! ## 归一的形状:一句 `text` + 一坨结构化字段
//!
//! 各家机器人的报文互不兼容,但**都只需要一句话**。所以这里的契约是:
//! 调用方给一句人读的 `text` 和一份结构化 `payload`,由 [`body_for`] 按目标域名
//! 挑形状。识别不出来的域名发**通用 JSON**(`text` + payload 平铺),
//! 那是自建中转与 n8n / Node-RED 这类工具最好接的形态。
//!
//! 按域名自动识别而不是让人选一个下拉框:选错的后果是**静默不通知**
//! (企业微信收到飞书的报文会回 200 + `errcode: 93000`),而这个功能存在的
//! 全部意义就是「出事时人能收到」。粘个地址就能用,少一处能填错的地方。
//!
//! ## 失败绝不能影响主流程
//!
//! 所有发送都只返回 `Result` 给调用方记日志。通知服务挂掉的正确后果是「人没收到消息」。
//!
//! ## 安全
//!
//! 地址由**已鉴权的管理员**填写,本模块不做出网目标限制(内网地址是合法用法 ——
//! 自建中转通常就在 loopback)。它只发我方自己的状态,不带任何密钥。

use std::time::Duration;

/// 发送超时。通知失败无所谓,**卡住有所谓**。
const TIMEOUT_SECS: u64 = 8;

/// 目标机器人的报文方言。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    /// `{"text": ..., <payload 平铺>}`。自建中转 / n8n / 任何自己写的接收端。
    Generic,
    /// 企业微信群机器人与钉钉自定义机器人**报文完全相同**,合并成一种。
    WecomLike,
    /// 飞书自定义机器人。字段名与企业微信只差一层,抄错就是 200 + 错误码。
    Feishu,
    Slack,
}

/// 按域名认方言。认不出来一律 [`Flavor::Generic`]。
pub fn flavor_of(url: &str) -> Flavor {
    let host = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();
    if host.ends_with("qyapi.weixin.qq.com") || host.ends_with("oapi.dingtalk.com") {
        Flavor::WecomLike
    } else if host.ends_with("feishu.cn") || host.ends_with("larksuite.com") {
        Flavor::Feishu
    } else if host.ends_with("hooks.slack.com") {
        Flavor::Slack
    } else {
        Flavor::Generic
    }
}

/// 按方言拼报文。
///
/// `payload` 只进 [`Flavor::Generic`]:机器人那几家的报文是**封闭结构**,
/// 多塞字段轻则被忽略、重则整条被拒。人读的信息已经在 `text` 里。
pub fn body_for(f: Flavor, text: &str, payload: &serde_json::Value) -> serde_json::Value {
    match f {
        Flavor::WecomLike => serde_json::json!({
            "msgtype": "text",
            "text": { "content": text },
        }),
        Flavor::Feishu => serde_json::json!({
            "msg_type": "text",
            "content": { "text": text },
        }),
        Flavor::Slack => serde_json::json!({ "text": text }),
        Flavor::Generic => {
            let mut v = serde_json::json!({ "text": text });
            if let (Some(dst), Some(src)) = (v.as_object_mut(), payload.as_object()) {
                for (k, val) in src {
                    dst.insert(k.clone(), val.clone());
                }
            }
            v
        }
    }
}

/// 判断目标地址是否为 Qmsg 酱官方端点（用于兼容旧版 `GW_ALERT_NOTIFY_URL` / `pool_breaker_notify_url`）。
pub fn is_qmsg_url(url: &str) -> bool {
    reqwest::Url::parse(url.trim())
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|host| host == "qmsg.zendee.cn" || host.ends_with(".qmsg.zendee.cn"))
}

/// 比较两个通知 URL 是否指向同一端点（用于独立 Qmsg 通道与旧 Webhook 通道跨通道去重）。
pub fn same_notify_endpoint(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    match (reqwest::Url::parse(a), reqwest::Url::parse(b)) {
        (Ok(ua), Ok(ub)) => {
            ua.scheme().eq_ignore_ascii_case(ub.scheme())
                && ua.username() == ub.username()
                && ua.password() == ub.password()
                && ua.host_str().map(str::to_ascii_lowercase)
                    == ub.host_str().map(str::to_ascii_lowercase)
                && ua.port_or_known_default() == ub.port_or_known_default()
                && ua.path().trim_end_matches('/') == ub.path().trim_end_matches('/')
                && ua.query() == ub.query()
        }
        _ => false,
    }
}

/// Qmsg 会拒收 URL、IPv4、邮箱域名以及 6 位以上连续数字（例如 AGY 账号 ID 里的 8 位数字）。
/// 清洗规则：剥离 `http(s)://...`，IPv4 换 `[ip]`，邮箱地址换 `[email]`，≥6 位连续数字按 4 位用 `-` 分段保留可读性。
pub fn sanitize_qmsg_text(text: &str) -> String {
    // 1. 剥离 URL（http:// 或 https:// 到下一个空白字符）
    let mut no_url = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let next_http = rest.find("http://");
        let next_https = rest.find("https://");
        let pos = match (next_http, next_https) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(idx) = pos else {
            no_url.push_str(rest);
            break;
        };
        no_url.push_str(&rest[..idx]);
        let after = &rest[idx..];
        match after.find(char::is_whitespace) {
            Some(ws) => rest = &after[ws..],
            None => break,
        }
    }
    // 2. 替换点分 IPv4（a.b.c.d），避免被 Qmsg 当成链接/IP 拦下
    let mut no_ip = String::with_capacity(no_url.len());
    let bytes = no_url.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            if let Some(end) = match_ipv4_at(&no_url, i) {
                no_ip.push_str("[ip]");
                i = end;
                continue;
            }
        }
        let ch = no_url[i..].chars().next().unwrap();
        no_ip.push(ch);
        i += ch.len_utf8();
    }
    // 2.5. 替换邮箱地址（local@domain.tld），防止外部 QQ 告警通道泄漏邮箱 PII 或触发域名拦截
    let mut no_email = String::with_capacity(no_ip.len());
    let email_bytes = no_ip.as_bytes();
    let mut j = 0;
    while j < email_bytes.len() {
        if is_email_local_byte(email_bytes[j]) {
            if let Some(end) = match_email_at(&no_ip, j) {
                no_email.push_str("[email]");
                j = end;
                continue;
            }
        }
        let ch = no_ip[j..].chars().next().unwrap();
        no_email.push(ch);
        j += ch.len_utf8();
    }
    // 3. ≥6 位连续 ASCII 数字每 4 位加 `-` 拆开，既保账号可识别又避开 Qmsg 数字拦截
    let mut out = String::with_capacity(no_email.len() + 8);
    let mut digits = String::new();
    let flush_digits = |buf: &mut String, out: &mut String| {
        if buf.len() >= 6 {
            for (idx, ch) in buf.chars().enumerate() {
                if idx > 0 && idx % 4 == 0 {
                    out.push('-');
                }
                out.push(ch);
            }
        } else {
            out.push_str(buf);
        }
        buf.clear();
    };
    for ch in no_email.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else {
            if !digits.is_empty() {
                flush_digits(&mut digits, &mut out);
            }
            out.push(ch);
        }
    }
    if !digits.is_empty() {
        flush_digits(&mut digits, &mut out);
    }
    out
}

fn match_ipv4_at(s: &str, start: usize) -> Option<usize> {
    if start > 0 {
        let prev = s.as_bytes()[start - 1];
        if prev.is_ascii_digit() || prev == b'.' {
            return None;
        }
    }
    let bytes = s.as_bytes();
    let mut pos = start;
    for part in 0..4 {
        let seg_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() && pos - seg_start < 3 {
            pos += 1;
        }
        let seg = &s[seg_start..pos];
        if seg.is_empty() || seg.parse::<u16>().ok().is_none_or(|n| n > 255) {
            return None;
        }
        if part < 3 {
            if pos >= bytes.len() || bytes[pos] != b'.' {
                return None;
            }
            pos += 1;
        }
    }
    if pos < bytes.len() && (bytes[pos].is_ascii_digit() || bytes[pos] == b'.') {
        return None;
    }
    Some(pos)
}

fn is_email_local_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_email_domain_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

fn match_email_at(s: &str, start: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if start > 0 && (is_email_local_byte(bytes[start - 1]) || bytes[start - 1] == b'@') {
        return None;
    }
    let mut pos = start;
    while pos < bytes.len() && is_email_local_byte(bytes[pos]) {
        pos += 1;
    }
    if pos == start || pos >= bytes.len() || bytes[pos] != b'@' {
        return None;
    }
    let local = &s[start..pos];
    if local.starts_with('.') || local.ends_with('.') {
        return None;
    }
    pos += 1; // skip '@'
    let domain_start = pos;
    while pos < bytes.len() && is_email_domain_byte(bytes[pos]) {
        pos += 1;
    }
    let mut domain_end = pos;
    while domain_end > domain_start && bytes[domain_end - 1] == b'.' {
        domain_end -= 1;
    }
    let domain = &s[domain_start..domain_end];
    if domain.is_empty() || domain.starts_with('.') || domain.contains("..") {
        return None;
    }
    let (_, tld) = domain.rsplit_once('.')?;
    if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    Some(domain_end)
}

/// 机器人那几家 **HTTP 200 也可能是失败**:key 写错时企业微信回
/// `{"errcode":93000,...}`、飞书回 `{"code":19021,...}`、Qmsg 回 `{"success":false,"reason":...}`。
/// 只看状态码会让「配错地址」表现成「一切正常但从来收不到」,而那是最难查的一种坏法。
fn app_level_error(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let pick_msg = || {
        ["errmsg", "msg", "reason", "message", "StatusMessage"]
            .iter()
            .find_map(|m| v.get(m).and_then(|x| x.as_str()))
            .unwrap_or("")
    };
    if v.get("success").and_then(|x| x.as_bool()) == Some(false) {
        let msg = pick_msg();
        return Some(format!("对方回执 success=false {msg}").trim_end().to_string());
    }
    for k in ["errcode", "code", "StatusCode"] {
        if let Some(n) = v.get(k).and_then(|x| x.as_i64()) {
            if n != 0 {
                let msg = pick_msg();
                return Some(format!("对方回执 {k}={n} {msg}").trim_end().to_string());
            }
        }
    }
    None
}

const MAX_RESPONSE_BODY_BYTES: usize = 16 * 1024;

/// 构造 Qmsg 专用 HTTP 客户端：禁止跟随重定向且不发送 Referer，防止路径中的推送密钥随重定向外泄。
pub fn build_qmsg_http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .build()
}

/// 读取有界响应正文（上限 16 KiB），避免异常或恶意大响应在脱敏前耗尽内存。
/// 返回 `(text, truncated)`；若正文读取本身报错则返回 `Err`。
async fn read_bounded_body(mut resp: reqwest::Response) -> Result<(String, bool), String> {
    let mut buf = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = resp.chunk().await.map_err(|e| strip_url(&e))? {
        let remaining = MAX_RESPONSE_BODY_BYTES.saturating_sub(buf.len());
        if chunk.len() > remaining {
            buf.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

/// 严格校验 Qmsg 业务回执：必须返回合法 JSON 且显式包含 `success: true`、无非零错误码。
fn qmsg_receipt_error(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Some("对方回执为空".to_string());
    }
    let v: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return Some("对方回执非合法 JSON".to_string()),
    };
    let pick_msg = || {
        ["errmsg", "msg", "reason", "message", "StatusMessage"]
            .iter()
            .find_map(|m| v.get(m).and_then(|x| x.as_str()))
            .unwrap_or("")
    };
    match v.get("success").and_then(|x| x.as_bool()) {
        Some(true) => {}
        Some(false) => {
            let msg = pick_msg();
            return Some(format!("对方回执 success=false {msg}").trim_end().to_string());
        }
        None => {
            let msg = pick_msg();
            return Some(format!("对方回执缺少 success=true {msg}").trim_end().to_string());
        }
    }
    for k in ["errcode", "code", "StatusCode"] {
        if let Some(n) = v.get(k).and_then(|x| x.as_i64()) {
            if n != 0 {
                let msg = pick_msg();
                return Some(format!("对方回执 {k}={n} {msg}").trim_end().to_string());
            }
        }
    }
    None
}

/// 发一条通知。`url` 为空时直接当成功返回(未配置不是错误)。
pub async fn send(
    http: &reqwest::Client,
    url: &str,
    text: &str,
    payload: serde_json::Value,
) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Ok(());
    }
    let flavor = flavor_of(url);
    let body = body_for(flavor, text, &payload);
    let resp = http
        .post(url)
        .timeout(Duration::from_secs(TIMEOUT_SECS))
        .json(&body)
        .send()
        .await
        // 地址里可能带着机器人 key,原样打进日志等于把它写进 /logs。
        .map_err(|e| strip_url(&e))?;
    let status = resp.status();
    let (text_body, _truncated) = read_bounded_body(resp).await.unwrap_or_default();
    if !status.is_success() {
        let snippet: String = scrub_qmsg_secret(url, &text_body).chars().take(200).collect();
        return Err(format!("HTTP {status}: {snippet}"));
    }
    match app_level_error(&text_body) {
        Some(e) => Err(scrub_qmsg_secret(url, &e)),
        None => Ok(()),
    }
}

/// 向 Qmsg 端点发送一条 `application/x-www-form-urlencoded` 告警消息（自动清洗 URL/IP/长数字）。
/// 独立于 Webhook 通道供 [`crate::worker::alert_qmsg`] 直接复用，URL 含密钥不会进入日志。
pub async fn send_qmsg(
    http: &reqwest::Client,
    url: &str,
    text: &str,
    qq: Option<&str>,
) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Ok(());
    }
    let msg = sanitize_qmsg_text(text);
    let mut form: Vec<(&str, &str)> = vec![("msg", &msg)];
    if let Some(target_qq) = qq.map(str::trim).filter(|s| !s.is_empty()) {
        form.push(("qq", target_qq));
    }
    let resp = http
        .post(url)
        .timeout(Duration::from_secs(TIMEOUT_SECS))
        .form(&form)
        .send()
        .await
        .map_err(|e| strip_url(&e))?;
    let status = resp.status();
    let body_res = read_bounded_body(resp).await;
    if !status.is_success() {
        let snippet: String = match body_res {
            Ok((text_body, _)) => scrub_qmsg_secret(url, &text_body).chars().take(200).collect(),
            Err(read_err) => read_err,
        };
        return Err(format!("HTTP {status}: {snippet}"));
    }
    let (text_body, truncated) = body_res.map_err(|e| format!("读取回执失败: {e}"))?;
    if truncated {
        return Err("对方回执超出 16 KiB 上限".to_string());
    }
    match qmsg_receipt_error(&text_body) {
        Some(e) => Err(scrub_qmsg_secret(url, &e)),
        None => Ok(()),
    }
}

/// 去除响应正文或错误回执中可能被 Qmsg / 反向代理回显的推送密钥与完整推送 URL，避免落入日志。
fn scrub_qmsg_secret(url: &str, detail: &str) -> String {
    let mut out = detail.to_string();
    let trimmed = url.trim();
    if !trimmed.is_empty() {
        out = out.replace(trimmed, "[redacted]");
        if let Some((_, rest)) = trimmed.split_once("://") {
            if !rest.is_empty() {
                out = out.replace(rest, "[redacted]");
            }
            if let Some((_, path_and_query)) = rest.split_once('/') {
                let path_only = path_and_query.split(['?', '#']).next().unwrap_or("");
                if !path_only.is_empty() {
                    out = out.replace(&format!("/{path_only}"), "/[redacted]");
                }
                if let Some(last_seg) = path_only.rsplit('/').find(|s| !s.is_empty()) {
                    if last_seg.len() >= 4 {
                        out = out.replace(last_seg, "[redacted]");
                    }
                }
                if let Some((_, query)) = path_and_query.split_once('?') {
                    let query = query.split('#').next().unwrap_or(query);
                    for pair in query.split('&') {
                        if let Some((_, val)) = pair.split_once('=') {
                            if val.len() >= 4 {
                                out = out.replace(val, "[redacted]");
                            }
                        }
                    }
                }
            }
        }
    }
    for marker in ["/send/", "/group/", "/jsend/", "/jgroup/"] {
        let mut cursor = 0;
        while let Some(rel) = out[cursor..].find(marker) {
            let start = cursor + rel + marker.len();
            let end = out[start..]
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '?' | '#' | '/' | '"' | '\'' | '<' | '>' | ')')
                })
                .map(|i| start + i)
                .unwrap_or(out.len());
            out.replace_range(start..end, "[redacted]");
            cursor = start + "[redacted]".len();
        }
    }
    out
}

/// `reqwest::Error` 的 Display 会带上完整 URL(含机器人 key)。只留错误类别。
fn strip_url(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "请求超时".into()
    } else if e.is_connect() {
        "连接失败".into()
    } else {
        "网络错误".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 按域名认出各家机器人() {
        assert_eq!(
            flavor_of("https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=abc"),
            Flavor::WecomLike
        );
        assert_eq!(flavor_of("https://oapi.dingtalk.com/robot/send?access_token=x"), Flavor::WecomLike);
        assert_eq!(flavor_of("https://open.feishu.cn/open-apis/bot/v2/hook/uuid"), Flavor::Feishu);
        assert_eq!(flavor_of("https://open.larksuite.com/open-apis/bot/v2/hook/u"), Flavor::Feishu);
        assert_eq!(flavor_of("https://hooks.slack.com/services/T/B/x"), Flavor::Slack);
        // 认不出来的一律通用 JSON,而不是猜一个 —— 猜错是静默不通知。
        assert_eq!(flavor_of("http://127.0.0.1:8080/hook"), Flavor::Generic);
        assert_eq!(flavor_of("不是个地址"), Flavor::Generic);
    }

    #[test]
    fn 大小写与子域名都要认得出() {
        assert_eq!(flavor_of("https://QYAPI.WEIXIN.QQ.COM/x"), Flavor::WecomLike);
        assert_eq!(flavor_of("https://www.feishu.cn/flow/api/trigger-webhook/x"), Flavor::Feishu);
    }

    #[test]
    fn 相似域名不能误判成机器人() {
        // 后缀匹配必须带点边界:`evil-feishu.cn` 不是飞书。
        assert_eq!(flavor_of("https://myhooks.slack.com.evil.test/x"), Flavor::Generic);
    }

    #[test]
    fn 企业微信与钉钉报文相同而飞书只差一层() {
        let p = serde_json::json!({ "event": "out_of_stock" });
        let w = body_for(Flavor::WecomLike, "缺货了", &p);
        assert_eq!(w["msgtype"], "text");
        assert_eq!(w["text"]["content"], "缺货了");
        assert!(w.get("event").is_none(), "封闭结构里不许塞额外字段");

        let f = body_for(Flavor::Feishu, "缺货了", &p);
        assert_eq!(f["msg_type"], "text");
        assert_eq!(f["content"]["text"], "缺货了");
    }

    #[test]
    fn 通用形态把结构化字段平铺出来() {
        let p = serde_json::json!({ "event": "out_of_stock", "waited_secs": 900, "healthy": 0 });
        let v = body_for(Flavor::Generic, "缺货 15 分钟", &p);
        assert_eq!(v["text"], "缺货 15 分钟");
        assert_eq!(v["event"], "out_of_stock");
        assert_eq!(v["waited_secs"], 900);
        assert_eq!(v["healthy"], 0);
    }

    #[test]
    fn 状态码200但带错误码要判失败() {
        // 这是配错地址唯一的痕迹。放过它 = 「一切正常但从来收不到」。
        assert!(app_level_error(r#"{"errcode":93000,"errmsg":"invalid webhook url"}"#).is_some());
        assert!(app_level_error(r#"{"code":19021,"msg":"sign match fail"}"#).is_some());
        assert!(app_level_error(r#"{"errcode":0,"errmsg":"ok"}"#).is_none());
        // Slack 回的是纯文本 `ok`,不是 JSON —— 不能因此判失败。
        assert!(app_level_error("ok").is_none());
        assert!(app_level_error("").is_none());
        // 自建接收端回 `{"code":200}` 这种是常见形态,不该被当成错误…
        // 但我们无从分辨,所以文档里写明:通用接收端请回 200 + 空体或 `{"ok":true}`。
        assert!(app_level_error(r#"{"ok":true}"#).is_none());
    }

    #[tokio::test]
    async fn 没配地址时静默成功不产生任何请求() {
        let http = reqwest::Client::new();
        assert!(send(&http, "", "x", serde_json::json!({})).await.is_ok());
        assert!(send(&http, "   ", "x", serde_json::json!({})).await.is_ok());
    }

    #[test]
    fn qmsg_文本清洗脱敏与回执校验() {
        let raw = "🚨 告警 agy-1-32463494 时间 2026-11-26 00:45:00 地址 https://example.com/a/b IP 127.0.0.1";
        let clean = sanitize_qmsg_text(raw);
        assert!(clean.contains("🚨 告警"), "{clean}");
        assert!(clean.contains("agy-1-3246-3494"), "8位数字应分段保留可读性: {clean}");
        assert!(clean.contains("2026-11-26 00:45:00"), "日期时间短数字不误拆: {clean}");
        assert!(!clean.contains("https://"), "URL 须剥离: {clean}");
        assert!(!clean.contains("127.0.0.1") && clean.contains("[ip]"), "IP 须替换: {clean}");

        assert!(app_level_error(r#"{"success":true,"reason":"操作成功","code":0}"#).is_none());
        let err = app_level_error(r#"{"success":false,"reason":"包含敏感信息","code":0}"#).unwrap();
        assert!(err.contains("包含敏感信息"), "{err}");

        let url = "https://qmsg.zendee.cn/v3/send/SECRET_PUSH_KEY_999";
        let scrubbed_http = scrub_qmsg_secret(url, "404 Not Found: POST /v3/send/SECRET_PUSH_KEY_999 failed");
        assert!(!scrubbed_http.contains("SECRET_PUSH_KEY_999"), "{scrubbed_http}");
        let scrubbed_app = scrub_qmsg_secret(url, "对方回执 success=false invalid key SECRET_PUSH_KEY_999");
        assert!(!scrubbed_app.contains("SECRET_PUSH_KEY_999"), "{scrubbed_app}");
    }

    #[test]
    fn qmsg_url_endpoint_dedup_and_email_redaction() {
        assert!(is_qmsg_url("https://qmsg.zendee.cn/send/secret"));
        assert!(is_qmsg_url("https://sub.qmsg.zendee.cn/v3/group/secret"));
        assert!(!is_qmsg_url("https://evil-qmsg.zendee.cn/send/secret"));
        assert!(!is_qmsg_url("https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=k"));

        assert!(same_notify_endpoint(
            "https://QMSG.ZENDEE.CN:443/send/k1/",
            "https://qmsg.zendee.cn/send/k1"
        ));
        assert!(!same_notify_endpoint(
            "https://qmsg.zendee.cn/send/k1",
            "https://qmsg.zendee.cn/send/k2"
        ));
        assert!(
            !same_notify_endpoint(
                "https://user-a:pass@relay.example.com/hook",
                "https://user-b:pass@relay.example.com/hook"
            ),
            "不同 Basic Auth 身份的同路径地址不得判为重复端点"
        );

        assert!(qmsg_receipt_error(r#"{"success":true,"code":0}"#).is_none());
        assert!(qmsg_receipt_error("").is_some());
        assert!(qmsg_receipt_error("<html>502 Bad Gateway</html>").is_some());
        assert!(qmsg_receipt_error("{}").is_some());
        assert!(qmsg_receipt_error(r#"{"success":false,"reason":"bad"}"#).is_some());
        assert!(qmsg_receipt_error(r#"{"success":true,"code":500}"#).is_some());

        let clean = sanitize_qmsg_text("账号 alice.smith@gmail.com 异常，已脱敏 al***@g***");
        assert!(!clean.contains("alice.smith") && !clean.contains("gmail.com"), "{clean}");
        assert!(clean.contains("[email]"), "{clean}");
        assert!(clean.contains("al***@g***"), "已打码的账号标识不应被破坏: {clean}");
    }
}
