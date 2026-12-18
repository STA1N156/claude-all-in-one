//! 号池熔断的邮件告警(SMTP)。
//!
//! 每次熔断发**一封**:触发点与 webhook 通知相同 —— 熔断第一次落库时(见
//! `pool_breaker::sync_with_store`,从库里接过来的熔断不重发)。发送在后台任务里做,
//! 绝不阻塞请求;失败只记日志,不影响熔断本身。
//!
//! 配置只从环境变量读(worker 启动时读一次),**不进库 / 热设置** —— 里面有 SMTP 密码:
//!
//! | 变量 | 说明 |
//! |---|---|
//! | `GW_ALERT_SMTP_HOST` | SMTP 服务器 |
//! | `GW_ALERT_SMTP_PORT` | 465 = 隐式 TLS;其它端口走 STARTTLS(必须升级成功) |
//! | `GW_ALERT_SMTP_USER` / `GW_ALERT_SMTP_PASSWORD` | 登录凭据 |
//! | `GW_ALERT_SMTP_FROM` | 发件人 |
//! | `GW_ALERT_EMAIL_TO` | 收件人,逗号分隔可填多个;格式不对的单个跳过并记日志 |
//!
//! 缺任何一个 → 告警关闭,启动时打一行日志(只报缺了哪些键,不报值)。密码不打日志、
//! 不进 `Debug` 输出;收件人地址只在部署时经环境变量给,代码里不写任何真实地址。

use std::fmt::Write as _;
use std::sync::OnceLock;
use std::time::Duration;

use lettre::message::{header::ContentType, Mailbox};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use gw_core::config::pool_breaker::PoolBreakerConfig;

use super::pool_breaker::{beijing_datetime, Trip};

const ENV_HOST: &str = "GW_ALERT_SMTP_HOST";
const ENV_PORT: &str = "GW_ALERT_SMTP_PORT";
const ENV_USER: &str = "GW_ALERT_SMTP_USER";
const ENV_PASSWORD: &str = "GW_ALERT_SMTP_PASSWORD";
const ENV_FROM: &str = "GW_ALERT_SMTP_FROM";
const ENV_TO: &str = "GW_ALERT_EMAIL_TO";
const ENV_KEYS: [&str; 6] = [ENV_HOST, ENV_PORT, ENV_USER, ENV_PASSWORD, ENV_FROM, ENV_TO];

/// 隐式 TLS(SMTPS)端口;其它端口按 STARTTLS 处理。
const IMPLICIT_TLS_PORT: u16 = 465;
/// 单次发送(连接 + 握手 + 投递)的超时。
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// SMTP 告警配置。`Debug` 手写:密码永远打码。
#[derive(Clone)]
pub struct EmailConfig {
    host: String,
    port: u16,
    user: String,
    password: String,
    from: Mailbox,
    to: Vec<Mailbox>,
}

impl std::fmt::Debug for EmailConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmailConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &"***")
            .field("from", &self.from.to_string())
            .field("recipients", &self.to.len())
            .finish()
    }
}

impl EmailConfig {
    /// 从「键 → 值」查表构造。生产传 `std::env::var`,测试传假表(不碰进程环境变量)。
    /// 空串 / 全空白当作没设。
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let val = |key: &str| get(key).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let missing: Vec<&str> = ENV_KEYS.into_iter().filter(|k| val(k).is_none()).collect();
        if !missing.is_empty() {
            return Err(format!("缺少环境变量 {}", missing.join("、")));
        }
        let take = |key: &str| val(key).unwrap_or_default();
        let port = take(ENV_PORT)
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0)
            .ok_or_else(|| format!("{ENV_PORT} 不是合法端口"))?;
        let from = take(ENV_FROM)
            .parse::<Mailbox>()
            .map_err(|_| format!("{ENV_FROM} 不是合法邮箱地址"))?;
        let (to, invalid) = parse_recipients(&take(ENV_TO));
        for bad in &invalid {
            tracing::warn!(recipient = %bad, "号池熔断邮件告警:{ENV_TO} 里有一项不是合法邮箱地址,已跳过");
        }
        if to.is_empty() {
            return Err(format!("{ENV_TO} 里没有合法收件人"));
        }
        // 密码取原值、不 trim:首尾空白也可能是密码的一部分(是否设置仍按 trim 后判断)。
        let password = get(ENV_PASSWORD).unwrap_or_default();
        Ok(Self { host: take(ENV_HOST), port, user: take(ENV_USER), password, from, to })
    }
}

/// 逗号分隔的收件人:去首尾空白、跳过空项,每项按邮箱地址解析(`a@b.c` 或 `名字 <a@b.c>`)。
/// 返回 (合法的, 不合法的原文)。不合法的由调用方记日志跳过,不致命。
pub fn parse_recipients(raw: &str) -> (Vec<Mailbox>, Vec<String>) {
    let mut ok = Vec::new();
    let mut bad = Vec::new();
    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match item.parse::<Mailbox>() {
            Ok(m) if !ok.contains(&m) => ok.push(m),
            Ok(_) => {}
            Err(_) => bad.push(item.to_string()),
        }
    }
    (ok, bad)
}

/// 进程级配置:启动时 [`init_from_env`] 写一次;`None` = 告警关闭。
static CONFIG: OnceLock<Option<EmailConfig>> = OnceLock::new();

/// worker 启动时调用一次(只在开了号池熔断的 Kiro worker 上)。打一行日志说明开没开。
pub fn init_from_env() {
    let cfg = match EmailConfig::from_lookup(|k| std::env::var(k).ok()) {
        Ok(c) => {
            tracing::info!(host = %c.host, port = c.port, recipients = c.to.len(), "号池熔断邮件告警已启用");
            Some(c)
        }
        Err(e) => {
            tracing::info!("号池熔断邮件告警未启用:{e}");
            None
        }
    };
    if CONFIG.set(cfg).is_err() {
        tracing::debug!("号池熔断邮件告警配置已初始化过,忽略重复调用");
    }
}

/// 熔断告警:配置齐了就在后台发一封,立即返回(不阻塞调用方)。没配置 / 没有运行时 → 什么都不做。
pub fn spawn_trip_alert(trip: &Trip, breaker: &PoolBreakerConfig) {
    let Some(cfg) = CONFIG.get().and_then(Option::as_ref).cloned() else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let (subject, body) = compose(trip, breaker);
    handle.spawn(async move {
        match send(&cfg, subject, body).await {
            Ok(()) => tracing::info!(recipients = cfg.to.len(), "号池熔断:告警邮件已发送"),
            // lettre 的错误不含凭据;这里也不带配置,只带错误本身。
            Err(e) => tracing::warn!("号池熔断:告警邮件发送失败: {e}"),
        }
    });
}

/// 对告警邮件里的账号 ID / 邮箱做脱敏打码（L1），防止邮件正文泄漏原始账号标识或邮箱 PII。
pub fn mask_account_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "***".to_string();
    }
    if let Some((local, domain)) = trimmed.split_once('@') {
        let local_chars: Vec<char> = local.chars().collect();
        let masked_local = if local_chars.len() >= 3 {
            let prefix: String = local_chars[..2].iter().collect();
            format!("{prefix}***")
        } else {
            "***".to_string()
        };
        let domain_chars: Vec<char> = domain.chars().collect();
        let masked_domain = if domain_chars.len() >= 2 {
            format!("{}***", domain_chars[0])
        } else {
            "***".to_string()
        };
        return format!("{masked_local}@{masked_domain}");
    }
    let chars: Vec<char> = trimmed.chars().collect();
    match chars.len() {
        0..=4 => "****".to_string(),
        5..=8 => {
            let prefix: String = chars[..2].iter().collect();
            let suffix = chars[chars.len() - 1];
            format!("{prefix}***{suffix}")
        }
        _ => {
            let prefix: String = chars[..3].iter().collect();
            let suffix: String = chars[chars.len() - 2..].iter().collect();
            format!("{prefix}***{suffix}")
        }
    }
}

/// 协议守卫拦截的邮件标题与正文（纯安全枚举字段，不含凭据/URL/邮箱）。
pub fn compose_guard_blocked(
    provider: &str,
    group: &str,
    account_id: &str,
    code: &str,
    field: &str,
    available: usize,
    total: usize,
) -> (String, String) {
    let masked_target = if account_id == provider || account_id == "oauth" {
        account_id.to_string()
    } else {
        mask_account_id(account_id)
    };
    let subject = format!("[caio] {provider} 协议守卫拦截（组 {group}：{code}）");
    let mut body = String::new();
    let _ = writeln!(
        body,
        "拦截时间:{}(北京时间)",
        beijing_datetime(super::pool_breaker::now_ms())
    );
    let _ = writeln!(body, "通道:{provider}  分组:{group}  触发对象:{masked_target}");
    let _ = writeln!(body, "拦截码:{code}  字段:{field}");
    let _ = writeln!(body, "当前可用账号:{available}/{total}");
    let _ = writeln!(body);
    let _ = writeln!(
        body,
        "说明:协议守卫检测到上游协议或客户端策略漂移，已按 fail-closed 拦截。请核查后台日志，确认兼容后手动重置协议守卫。"
    );
    (subject, body)
}

/// 协议守卫告警:配置齐了就在后台发一封,立即返回(不阻塞调用方)。没配置 / 没有运行时 → 什么都不做。
pub fn spawn_guard_alert(
    provider: &str,
    group: &str,
    account_id: &str,
    code: &str,
    field: &str,
    available: usize,
    total: usize,
) {
    let Some(cfg) = CONFIG.get().and_then(Option::as_ref).cloned() else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let (subject, body) =
        compose_guard_blocked(provider, group, account_id, code, field, available, total);
    handle.spawn(async move {
        match send(&cfg, subject, body).await {
            Ok(()) => tracing::info!(recipients = cfg.to.len(), "协议守卫拦截:告警邮件已发送"),
            Err(e) => tracing::warn!("协议守卫拦截:告警邮件发送失败: {e}"),
        }
    });
}

/// 邮件标题与正文(纯函数,测试直接用)。
pub fn compose(trip: &Trip, breaker: &PoolBreakerConfig) -> (String, String) {
    let is_google_plan = super::pool_breaker::is_google_plan_trip(trip);
    let (pool_name, reason, threshold_note, impact) = if is_google_plan {
        let kinds = summarize_kinds(trip);
        (
            "Google Ultra 3P",
            format!("上游 OAuth 客户端被停用（{kinds}）"),
            "Google 服务端触发合作方客户端停用时立即熔断".to_string(),
            "Google Ultra 3P 号池已暂停接单,新请求一律回 503(下游自动回落 AGY),在途转发停止。",
        )
    } else {
        let window_min = super::pool_breaker::trip_window_secs(trip, breaker) / 60;
        (
            "Kiro",
            format!("{window_min} 分钟内 {} 个号{}", trip.events.len(), super::pool_breaker::trip_what(trip)),
            format!("阈值:{window_min} 分钟内 {} 个号", breaker.threshold),
            // Kiro 熔断只挡新请求,不切在途流(同 main 文案,审查 S7)。
            "Kiro 号池已暂停接单,新请求一律回 503(下游会换渠道),在途请求不受影响。",
        )
    };
    let subject = format!("[caio] {pool_name} 号池已熔断（原因：{reason}）");
    let mut body = String::new();
    let _ = writeln!(body, "熔断时间:{}(北京时间)", beijing_datetime(trip.at));
    let _ = writeln!(body, "原因:{reason}({threshold_note})");
    let _ = writeln!(body, "影响:{impact}");
    let _ = writeln!(body);
    let _ = writeln!(body, "出事的号({} 个):", trip.events.len());
    for e in &trip.events {
        // Kiro 号同 main 列原始账号 ID(运维据此定位触发的号,审查 S7);3P 号以邮箱为标识,掩码脱敏。
        let shown = if is_google_plan {
            mask_account_id(&e.account)
        } else {
            e.account.clone()
        };
        let _ = writeln!(body, "- {}  {}  {}", beijing_datetime(e.at), shown, e.kind.label());
    }
    let _ = writeln!(body);
    let _ = writeln!(
        body,
        "恢复方法:先确认原因(例如找到并停掉新出现的批量负载或异常请求),再到管理后台页面顶部的熔断横幅点「恢复接单」。\
         熔断不会自动恢复,worker 重启也不会。"
    );
    (subject, body)
}

fn summarize_kinds(trip: &Trip) -> String {
    let mut labels: Vec<&'static str> = Vec::new();
    for e in &trip.events {
        let label = e.kind.label();
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    if labels.is_empty() {
        "账号异常".to_string()
    } else {
        labels.join("、")
    }
}

fn build_message(cfg: &EmailConfig, subject: String, body: String) -> Result<Message, String> {
    let mut builder = Message::builder().from(cfg.from.clone()).subject(subject).header(ContentType::TEXT_PLAIN);
    for to in &cfg.to {
        builder = builder.to(to.clone());
    }
    builder.body(body).map_err(|e| format!("组信失败: {e}"))
}

fn transport(cfg: &EmailConfig) -> Result<AsyncSmtpTransport<Tokio1Executor>, String> {
    let builder = if cfg.port == IMPLICIT_TLS_PORT {
        AsyncSmtpTransport::<Tokio1Executor>::relay(&cfg.host)
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&cfg.host)
    }
    .map_err(|e| format!("SMTP 配置无效: {e}"))?;
    Ok(builder
        .port(cfg.port)
        .credentials(Credentials::new(cfg.user.clone(), cfg.password.clone()))
        .timeout(Some(SEND_TIMEOUT))
        .build())
}

async fn send(cfg: &EmailConfig, subject: String, body: String) -> Result<(), String> {
    let message = build_message(cfg, subject, body)?;
    transport(cfg)?.send(message).await.map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::pool_breaker::{Event, EventKind};
    use std::collections::HashMap;

    /// 2026-11-09 10:00 北京时间。
    const T0: i64 = 1_794_189_600_000;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k| map.get(k).cloned()
    }

    fn full_env(to: &str) -> Vec<(&'static str, String)> {
        vec![
            (ENV_HOST, "smtp.example.com".into()),
            (ENV_PORT, "465".into()),
            (ENV_USER, "alert@example.com".into()),
            (ENV_PASSWORD, "s3cret-pass".into()),
            (ENV_FROM, "caio <alert@example.com>".into()),
            (ENV_TO, to.into()),
        ]
    }

    fn cfg_from(pairs: &[(&'static str, String)]) -> Result<EmailConfig, String> {
        let borrowed: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        EmailConfig::from_lookup(env(&borrowed))
    }

    fn trip() -> Trip {
        Trip {
            at: T0 + 29 * 60_000,
            events: vec![
                Event { account: "acc-a".into(), kind: EventKind::Suspended, at: T0 },
                Event { account: "acc-b".into(), kind: EventKind::Downgraded, at: T0 + 60_000 },
                Event { account: "acc-c".into(), kind: EventKind::Suspended, at: T0 + 29 * 60_000 },
            ],
        }
    }

    #[test]
    fn recipients_are_trimmed_deduped_and_invalid_ones_skipped() {
        let (ok, bad) = parse_recipients(" a@example.com, b@example.org ,, not-an-address , a@example.com,Ops <c@example.net>");
        let got: Vec<String> = ok.iter().map(|m| m.email.to_string()).collect();
        assert_eq!(got, ["a@example.com", "b@example.org", "c@example.net"]);
        assert_eq!(bad, ["not-an-address"]);
        assert_eq!(parse_recipients("  ,  , "), (vec![], vec![]));
    }

    #[test]
    fn disabled_when_env_incomplete_and_error_names_only_the_keys() {
        let mut pairs = full_env("a@example.com");
        pairs.retain(|(k, _)| *k != ENV_PASSWORD && *k != ENV_TO);
        let e = cfg_from(&pairs).unwrap_err();
        assert!(e.contains(ENV_PASSWORD) && e.contains(ENV_TO), "{e}");
        assert!(!e.contains("smtp.example.com") && !e.contains("alert@example.com"), "不报值: {e}");
        // 空白值当作没设。
        let mut blank = full_env("a@example.com");
        blank.retain(|(k, _)| *k != ENV_HOST);
        blank.push((ENV_HOST, "   ".into()));
        assert!(cfg_from(&blank).unwrap_err().contains(ENV_HOST));
    }

    #[test]
    fn invalid_port_from_or_recipients_disable_alerts() {
        let with = |key: &'static str, v: &str| {
            let mut p = full_env("a@example.com");
            p.retain(|(k, _)| *k != key);
            p.push((key, v.to_string()));
            cfg_from(&p)
        };
        assert!(with(ENV_PORT, "smtp").unwrap_err().contains(ENV_PORT));
        assert!(with(ENV_PORT, "0").is_err());
        assert!(with(ENV_FROM, "nobody").unwrap_err().contains(ENV_FROM));
        assert!(with(ENV_TO, "x, y").unwrap_err().contains(ENV_TO), "全部不合法 = 没有收件人");
    }

    #[test]
    fn full_env_parses_multiple_recipients_and_debug_hides_password() {
        let c = cfg_from(&full_env("a@example.com, b@example.com, oops")).unwrap();
        assert_eq!((c.port, c.to.len()), (465, 2), "不合法的那一项跳过,其余照用");
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("s3cret-pass") && dbg.contains("***"), "{dbg}");
    }

    #[test]
    fn compose_subject_and_body() {
        let (subject, body) = compose(&trip(), &PoolBreakerConfig::default());
        assert_eq!(subject, "[caio] Kiro 号池已熔断（原因：30 分钟内 3 个号被封或掉 FREE）");
        assert!(body.contains("熔断时间:2026-11-09 10:29:00(北京时间)"), "{body}");
        // 审查 S7:Kiro 熔断告警同 main 列原始账号 ID、在途请求不受影响。
        assert!(body.contains("- 2026-11-09 10:00:00  acc-a  被封"), "{body}");
        assert!(body.contains("acc-b  掉 FREE"), "{body}");
        assert!(body.contains("恢复接单"), "{body}");
        assert!(body.contains("在途请求不受影响"), "{body}");
    }

    #[test]
    fn compose_google_plan_trip() {
        let gplan_trip = Trip {
            at: T0,
            events: vec![Event {
                account: "alice.smith@gmail.com".into(),
                kind: EventKind::GooglePlanClientDisabled,
                at: T0,
            }],
        };
        let (subject, body) = compose(&gplan_trip, &PoolBreakerConfig::default());
        assert!(subject.starts_with("[caio] Google Ultra 3P 号池已熔断"), "{subject}");
        assert!(body.contains("Google Ultra 3P 号池已暂停接单"), "{body}");
        assert!(body.contains("al***@g***"), "{body}");
        assert!(!body.contains("alice.smith") && !body.contains("gmail.com"), "不得泄漏原始邮箱: {body}");
    }

    #[test]
    fn compose_names_model_restriction_and_its_window() {
        let mut t = trip();
        t.events[1].kind = EventKind::ModelRestricted;
        let (subject, body) = compose(&t, &PoolBreakerConfig::default());
        assert_eq!(subject, "[caio] Kiro 号池已熔断（原因：360 分钟内 3 个号被封、掉 FREE 或掉模型）");
        assert!(body.contains("acc-b  掉模型"), "{body}");
    }

    #[test]
    fn message_addresses_every_recipient_without_sending() {
        let c = cfg_from(&full_env("a@example.com,b@example.com")).unwrap();
        let (subject, body) = compose(&trip(), &PoolBreakerConfig::default());
        let raw = String::from_utf8(build_message(&c, subject, body).unwrap().formatted()).unwrap();
        let to = raw.lines().find(|l| l.starts_with("To:")).unwrap_or_default();
        assert!(to.contains("a@example.com") && to.contains("b@example.com"), "一封信发给所有收件人: {raw}");
        assert!(!raw.contains("s3cret-pass"));
        // 465 隐式 TLS 与其它端口(STARTTLS)都能构造出传输(只构造,不连接)。
        assert!(transport(&c).is_ok());
        let starttls = EmailConfig { port: 587, ..c };
        assert!(transport(&starttls).is_ok());
    }

    #[test]
    fn compose_guard_blocked_formats_safe_subject_and_body() {
        let (subject, body) = compose_guard_blocked(
            "google-plan",
            "AGY",
            "google-plan",
            "inference_dpop_required",
            "www-authenticate",
            2,
            5,
        );
        assert!(subject.contains("google-plan") && subject.contains("inference_dpop_required"), "{subject}");
        assert!(body.contains("AGY") && body.contains("www-authenticate") && body.contains("2/5"), "{body}");

        let (_, body_acct) = compose_guard_blocked(
            "google-plan",
            "AGY",
            "user@example.com",
            "inference_dpop_required",
            "www-authenticate",
            2,
            5,
        );
        assert!(body_acct.contains("us***@e***"), "{body_acct}");
        assert!(!body_acct.contains("user@example.com"), "协议守卫邮件不得泄漏原始邮箱: {body_acct}");
    }
}
