//! 批量调用警告的统一出口:规则名、事件编号(episode)、拦截文案。
//!
//! 下游(yapi / DOG 的 new-api)按拦截文案开头的机器可读标记 `[GW-GUARD:<rule>:<episode>]`
//! 记警告次数:同一个 episode 只记一次,24 小时累计 10 次自动封号。所以:
//! - **标记格式是对外契约**,改了下游就认不出来(单测钉住);
//! - episode 在一次判定的暂停期内必须稳定 —— 同一事件被拦的几百条请求只算一次警告;
//!   暂停期过后再被判定是新事件、新编号。
//!
//! episode = sha256(`client_key|end_user|rule|判定起始毫秒`) 前 8 位十六进制。没有终端用户
//! 标识的请求(老下游)end_user 取空串,口径不变。

use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use sha2::{Digest, Sha256};

/// 被拦请求在请求日志 `error_kind` 列里的标记。**改这些串要同步改前端**
/// `admin-ui/src/features/logs/errorKind.ts`(两边单测钉住字面量)。模板规则沿用
/// [`super::batch_guard::LOG_KIND_BLOCKED`](`BatchBlocked`)。
pub const LOG_KIND_VOLUME: &str = "VolumeBlocked";
pub const LOG_KIND_SESSION: &str = "SessionBlocked";
pub const LOG_KIND_REFUSAL_STORM: &str = "RefusalStorm";

/// 判定规则。`as_str()` 进标记,是对外契约。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    /// 同一提示词模板的单轮请求短时间大量涌入(`batch_guard`)。
    Template,
    /// 同一用户短时间大量「无工具、≤3 条消息」的请求。
    Volume,
    /// 同一用户短时间大量「开新对话」的请求。
    Session,
    /// 同一用户短时间大量请求被上游拒答。
    Refusal,
}

impl Rule {
    pub fn as_str(self) -> &'static str {
        match self {
            Rule::Template => "template",
            Rule::Volume => "volume",
            Rule::Session => "session",
            Rule::Refusal => "refusal",
        }
    }

    pub fn log_kind(self) -> &'static str {
        match self {
            Rule::Template => super::batch_guard::LOG_KIND_BLOCKED,
            Rule::Volume => LOG_KIND_VOLUME,
            Rule::Session => LOG_KIND_SESSION,
            Rule::Refusal => LOG_KIND_REFUSAL_STORM,
        }
    }

    /// 判定原因(给终端用户看)。
    fn reason(self) -> &'static str {
        match self {
            Rule::Template => "同一提示词模板短时间内大量单轮请求",
            Rule::Volume => "短时间内大量无工具的单轮请求",
            Rule::Session => "短时间内大量新建会话",
            Rule::Refusal => "短时间内多次被模型拒答",
        }
    }
}

/// 一条请求是谁发的:caio 客户 key + 下游标注的终端用户(`x-gw-end-user`,已清洗)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scope<'a> {
    pub client_key: &'a str,
    pub end_user: &'a str,
}

impl<'a> Scope<'a> {
    /// 有终端用户才返回 —— 没有的请求走老口径(按模板全局计数),不做按用户统计。
    pub fn of(client_key: &'a str, end_user: &'a str) -> Option<Self> {
        (!end_user.is_empty()).then_some(Self { client_key, end_user })
    }
}

/// 事件编号:sha256(`client_key|end_user|rule|start_ms`) 前 8 位十六进制(小写)。
pub fn episode_id(client_key: &str, end_user: &str, rule: Rule, start_ms: u64) -> String {
    let digest = Sha256::digest(format!("{client_key}|{end_user}|{}|{start_ms}", rule.as_str()).as_bytes());
    digest[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// 拦截文案:机器可读标记 + 警告。`remaining` = 本次暂停还剩多久(向上取整到分钟,至少 1)。
///
/// 标记后面是一个 `【…】` 小标题 + 正文。下游 new-api 会去掉这个小标题、换成它自己带次数的
/// 那个(如 `【使用违规警告 第 k/10 次】`),所以**正文必须自己读得通**,不能靠小标题交代是什么事。
/// 拒答暂停不是批量调用,用单独的措辞。
///
/// 下游 new-api 按关键词自动禁用渠道(`Permission denied` / `Operation not allowed` /
/// `Your account is not authorized` …),这里一个都不能出现,否则一次拦截会把整条渠道下线
/// (单测钉住)。状态码由调用方定为 400:new-api 对 400 既不重试也不自动禁用渠道。
pub fn block_message(rule: Rule, episode: &str, remaining: Duration) -> String {
    let minutes = remaining.as_secs().div_ceil(60).max(1);
    let marker = format!("[GW-GUARD:{}:{episode}]", rule.as_str());
    let tail = "24 小时内累计 10 次警告将自动封停账号，余额冻结待人工复核。";
    match rule {
        Rule::Refusal => format!(
            "{marker} 【拒答警告】{}，你的全部请求已暂停 {minutes} 分钟。请勿反复发送会被模型拒答的内容；{tail}",
            rule.reason(),
        ),
        _ => format!(
            "{marker} 【批量调用警告】检测到批量调用（{}）。Claude 仅供编程 Agent 和聊天客户端日常交互使用，禁止脚本 / SDK 批量调用。相关请求已暂停 {minutes} 分钟；{tail}",
            rule.reason(),
        ),
    }
}

/// 单调时钟 → 墙上毫秒。判定时刻用 `Instant` 注入(测试可控),episode 要的是墙上时刻:
/// 进程内取一次锚点换算,两边都只往前走,不受之后改系统时间影响。
pub fn wall_ms(at: Instant) -> u64 {
    static ANCHOR: LazyLock<(Instant, u64)> = LazyLock::new(|| {
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        (Instant::now(), ms)
    });
    let (i0, ms0) = *ANCHOR;
    match at.checked_duration_since(i0) {
        Some(d) => ms0.saturating_add(d.as_millis() as u64),
        None => ms0.saturating_sub(i0.duration_since(at).as_millis() as u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Rule; 4] = [Rule::Template, Rule::Volume, Rule::Session, Rule::Refusal];

    #[test]
    fn message_starts_with_machine_readable_marker() {
        let ep = episode_id("sk-a", "yapi:u123", Rule::Volume, 1_763_600_000_000);
        let m = block_message(Rule::Volume, &ep, Duration::from_secs(1800));
        assert!(m.starts_with(&format!("[GW-GUARD:volume:{ep}] 【批量调用警告】检测到批量调用（")), "{m}");
        assert!(m.contains("相关请求已暂停 30 分钟；24 小时内累计 10 次警告将自动封停账号，余额冻结待人工复核。"), "{m}");
        for r in ALL {
            let m = block_message(r, "0badbeef", Duration::from_secs(60));
            assert!(m.starts_with(&format!("[GW-GUARD:{}:0badbeef] ", r.as_str())), "{m}");
        }
    }

    #[test]
    fn refusal_pause_has_its_own_wording() {
        let m = block_message(Rule::Refusal, "0badbeef", Duration::from_secs(600));
        assert_eq!(
            m,
            "[GW-GUARD:refusal:0badbeef] 【拒答警告】短时间内多次被模型拒答，你的全部请求已暂停 10 分钟。请勿反复发送会被模型拒答的内容；24 小时内累计 10 次警告将自动封停账号，余额冻结待人工复核。"
        );
        assert!(!m.contains("批量"), "拒答暂停不是批量调用: {m}");
    }

    /// 下游 new-api 的解析口径:`\[GW-GUARD:([a-z][a-z0-9_]{0,31}):([0-9a-f]{8})\]\s*`,之后去掉一个
    /// 1~16 字的 `【…】` 小标题、换上它自己的。去掉小标题后正文要读得通。
    #[test]
    fn marker_matches_downstream_contract_and_body_reads_without_heading() {
        for r in ALL {
            let ep = episode_id("sk", "yapi:1", r, 1);
            let m = block_message(r, &ep, Duration::from_secs(600));
            let rest = m.strip_prefix(&format!("[GW-GUARD:{}:{ep}]", r.as_str())).expect("以标记开头");
            assert!(r.as_str().bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
            let rest = rest.trim_start();
            let heading_end = rest.find('】').expect("有小标题") + '】'.len_utf8();
            let heading = &rest[..heading_end];
            assert!(heading.starts_with('【') && heading.chars().count() - 2 <= 16, "{heading}");
            let body = &rest[heading_end..];
            assert!(body.contains("已暂停 10 分钟") && body.contains("24 小时内累计 10 次警告"), "{body}");
        }
    }

    #[test]
    fn remaining_minutes_round_up_and_never_zero() {
        let m = |s: u64| block_message(Rule::Session, "x", Duration::from_secs(s));
        assert!(m(0).contains("暂停 1 分钟"));
        assert!(m(61).contains("暂停 2 分钟"));
        assert!(m(1800).contains("暂停 30 分钟"));
    }

    #[test]
    fn episode_is_eight_hex_stable_and_scoped() {
        let a = episode_id("sk-a", "yapi:1", Rule::Refusal, 1000);
        assert_eq!(a.len(), 8);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{a}");
        assert_eq!(a, episode_id("sk-a", "yapi:1", Rule::Refusal, 1000), "同一输入同一编号");
        assert_ne!(a, episode_id("sk-a", "yapi:2", Rule::Refusal, 1000), "按用户");
        assert_ne!(a, episode_id("sk-a", "yapi:1", Rule::Volume, 1000), "按规则");
        assert_ne!(a, episode_id("sk-a", "yapi:1", Rule::Refusal, 1001), "按判定时刻");
        assert_ne!(a, episode_id("sk-b", "yapi:1", Rule::Refusal, 1000), "按客户 key");
    }

    #[test]
    fn messages_avoid_new_api_channel_disable_keywords() {
        for r in ALL {
            let lower = block_message(r, "deadbeef", Duration::from_secs(1800)).to_lowercase();
            for kw in ["permission denied", "operation not allowed", "your account is not authorized",
                "your credit balance is too low", "organization has been disabled", "exceeded your current quota",
                "the security token included in the request is invalid"] {
                assert!(!lower.contains(kw), "{r:?} 文案含下游禁用关键词 {kw:?}");
            }
        }
    }

    #[test]
    fn log_kinds_match_frontend_literals() {
        // 前端 admin-ui/src/features/logs/errorKind.ts。
        assert_eq!(Rule::Template.log_kind(), "BatchBlocked");
        assert_eq!(Rule::Volume.log_kind(), "VolumeBlocked");
        assert_eq!(Rule::Session.log_kind(), "SessionBlocked");
        assert_eq!(Rule::Refusal.log_kind(), "RefusalStorm");
    }

    #[test]
    fn scope_requires_end_user() {
        assert_eq!(Scope::of("sk", ""), None);
        assert_eq!(Scope::of("sk", "yapi:1"), Some(Scope { client_key: "sk", end_user: "yapi:1" }));
    }

    #[test]
    fn wall_ms_tracks_instant_offsets() {
        // 先把锚点初始化好,再取 t(锚点之后的时刻按整毫秒精确换算)。
        let _ = wall_ms(Instant::now());
        let t = Instant::now();
        let base = wall_ms(t);
        assert!(base > 1_600_000_000_000, "像墙上毫秒: {base}");
        assert_eq!(wall_ms(t + Duration::from_millis(1500)), base + 1500);
        assert!(wall_ms(t + Duration::from_secs(1)) > base, "不同时刻不同值,episode 才能换新");
    }
}
