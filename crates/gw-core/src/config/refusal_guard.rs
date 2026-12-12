//! 拒答记忆的配置(`system.yaml` 的 `refusal_guard` 段 / 热设置 `refusal_guard_*`)。
//!
//! 只放配置类型、解析与写侧校验(admin 与 worker 共用同一套规则)。判定逻辑与进程级
//! 状态在编排层 `gw-app/src/worker/gates/refusal_guard.rs`。模式枚举复用批量拦截的
//! [`BatchGuardMode`](off / observe / enforce 三档语义完全一样)。

use serde::{Deserialize, Serialize};

pub use super::batch_guard::BatchGuardMode as RefusalGuardMode;
use super::batch_guard::mode_setting;

/// `system.yaml` 顶层 `refusal_guard` 段。结构体级 `#[serde(default)]` + 不拒未知字段:
/// 少写/多写一个键都不能让共用 yaml 的容器起不来(同 [`super::batch_guard::BatchGuardConfig`])。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RefusalGuardConfig {
    pub mode: RefusalGuardMode,
    /// 同一条请求被拒后,还允许再发上游几次(全部钉在第一次被拒的那个号上)。
    /// 0 = 被拒一次之后就在本地回拒答。
    pub retries: u32,
    /// 记录保留多久(秒),从最后一次被拒起算。到期自动放行。
    pub ttl_secs: u64,
    /// 拒答暂停(按终端用户,请求带 `x-gw-end-user` 才生效;不带的**不按客户 key 算** ——
    /// 那会把整个下游站一起停掉):同一用户 `storm_window_secs` 内被上游拒答达到
    /// `storm_threshold` 次,暂停该用户**全部**请求 `pause_secs`。与 `mode` 互相独立
    /// (逻辑在 gw-app `gates/user_guard.rs`)。
    pub storm_mode: RefusalGuardMode,
    pub storm_threshold: u32,
    pub storm_window_secs: u64,
    pub pause_secs: u64,
    /// 会话级拒答拦截(2026-11-29,不看模型):同一会话(客户 key + 终端用户 + system +
    /// 第一条消息)被上游拒答累计达到 `conv_threshold` 次后,从最后一次被拒起 `conv_ttl_secs`
    /// 内该会话**任何模型**的请求都本地回拒答、不碰上游。
    ///
    /// 背景:Kiro 对「反复向同一模型发违规请求」的账号会暂时禁用该模型、屡犯删号。11-29 一个
    /// 下游用户把同一段被拒的会话在 opus / opus-thinking / fable 之间轮换重发 9 次、打到 10 个
    /// 企业号上,全部被收回模型。精确匹配的拒答记忆(`mode`)按设计「换模型就放行」,挡不住。
    /// 与 `mode` / `storm_mode` 互相独立(逻辑在 gw-app `gates/conv_refusal.rs`)。
    pub conv_mode: RefusalGuardMode,
    pub conv_threshold: u32,
    pub conv_ttl_secs: u64,
    /// 号级拒答冷却(2026-12-03):同一个号 `account_window_secs` 内被上游拒答达到
    /// `account_threshold` 次,就把这个号冷却 `account_cooldown_secs`(到期自动恢复)。
    ///
    /// Kiro 对拒答过多的号会收回模型 / 删号,但次数阈值未知;号级计数是在它动手之前先让号
    /// 歇一歇。与会话级(看客户)互补:会话级挡住同一个人反复撞,号级挡住很多人一起撞同一个号。
    /// 逻辑在 gw-app `gates/account_refusal.rs`。
    pub account_mode: RefusalGuardMode,
    pub account_threshold: u32,
    pub account_window_secs: u64,
    pub account_cooldown_secs: u64,
    /// 拒答证据(被拒请求的报文副本,供拦截审核面板 / 分类器取样)保留多久(小时)与
    /// 总量上限(MB)。逻辑在 gw-app `gates/refusal_evidence.rs`。
    pub evidence_retention_hours: u64,
    pub evidence_max_mb: u64,
}

pub const DEFAULT_RETRIES: u32 = 1;
pub const DEFAULT_TTL_SECS: u64 = 2 * 3600;
/// 10 分钟内被拒 3 次就暂停 10 分钟(用户 11-20 定)。
pub const DEFAULT_STORM_THRESHOLD: u32 = 3;
pub const DEFAULT_STORM_WINDOW_SECS: u64 = 600;
pub const DEFAULT_PAUSE_SECS: u64 = 600;
const STORM_THRESHOLD_MIN: u64 = 1;
const STORM_THRESHOLD_MAX: u64 = 1000;
const STORM_SECS_MIN: u64 = 60;
const STORM_SECS_MAX: u64 = 86_400;

/// 同一会话被拒 2 次即拦(第 3 次起不再碰上游;用户 11-29 定「必须做」)。
pub const DEFAULT_CONV_THRESHOLD: u32 = 2;
/// 从最后一次被拒起拦 1 小时。
pub const DEFAULT_CONV_TTL_SECS: u64 = 3600;
/// 号级:30 分钟内被拒 3 次 → 冷却 2 小时(保守起步,热设置可调)。
pub const DEFAULT_ACCOUNT_THRESHOLD: u32 = 3;
pub const DEFAULT_ACCOUNT_WINDOW_SECS: u64 = 1800;
pub const DEFAULT_ACCOUNT_COOLDOWN_SECS: u64 = 7200;
const ACCOUNT_THRESHOLD_MAX: u64 = 100;
const ACCOUNT_COOLDOWN_MAX: u64 = 7 * 86_400;
pub const DEFAULT_EVIDENCE_RETENTION_HOURS: u64 = 48;
pub const DEFAULT_EVIDENCE_MAX_MB: u64 = 300;
const EVIDENCE_HOURS_RANGE: (u64, u64) = (1, 720);
const EVIDENCE_MB_RANGE: (u64, u64) = (10, 10_240);
const CONV_THRESHOLD_MIN: u64 = 1;
const CONV_THRESHOLD_MAX: u64 = 20;

const RETRIES_MAX: u64 = 5;
const TTL_MIN: u64 = 300;
const TTL_MAX: u64 = 86_400;

impl Default for RefusalGuardConfig {
    fn default() -> Self {
        Self {
            mode: RefusalGuardMode::default(),
            retries: DEFAULT_RETRIES,
            ttl_secs: DEFAULT_TTL_SECS,
            // 拒答暂停上线即拦(用户 11-20 定)。
            storm_mode: RefusalGuardMode::Enforce,
            storm_threshold: DEFAULT_STORM_THRESHOLD,
            storm_window_secs: DEFAULT_STORM_WINDOW_SECS,
            pause_secs: DEFAULT_PAUSE_SECS,
            // 会话级拦截上线即拦(用户 11-29 定)。
            conv_mode: RefusalGuardMode::Enforce,
            conv_threshold: DEFAULT_CONV_THRESHOLD,
            conv_ttl_secs: DEFAULT_CONV_TTL_SECS,
            account_mode: RefusalGuardMode::Enforce,
            account_threshold: DEFAULT_ACCOUNT_THRESHOLD,
            account_window_secs: DEFAULT_ACCOUNT_WINDOW_SECS,
            account_cooldown_secs: DEFAULT_ACCOUNT_COOLDOWN_SECS,
            evidence_retention_hours: DEFAULT_EVIDENCE_RETENTION_HOURS,
            evidence_max_mb: DEFAULT_EVIDENCE_MAX_MB,
        }
    }
}

/// 整份配置校验(worker 热应用前)。规则与 [`validate_setting`] 同源。
pub fn validate(cfg: &RefusalGuardConfig) -> Result<(), String> {
    check_range("refusal_guard_retries", u64::from(cfg.retries), 0, RETRIES_MAX)?;
    check_range("refusal_guard_ttl_secs", cfg.ttl_secs, TTL_MIN, TTL_MAX)?;
    check_range(
        "refusal_guard_storm_threshold",
        u64::from(cfg.storm_threshold),
        STORM_THRESHOLD_MIN,
        STORM_THRESHOLD_MAX,
    )?;
    check_range("refusal_guard_storm_window_secs", cfg.storm_window_secs, STORM_SECS_MIN, STORM_SECS_MAX)?;
    check_range("refusal_guard_pause_secs", cfg.pause_secs, STORM_SECS_MIN, STORM_SECS_MAX)?;
    check_range(
        "refusal_guard_conv_threshold",
        u64::from(cfg.conv_threshold),
        CONV_THRESHOLD_MIN,
        CONV_THRESHOLD_MAX,
    )?;
    check_range("refusal_guard_conv_ttl_secs", cfg.conv_ttl_secs, TTL_MIN, TTL_MAX)?;
    check_range("refusal_guard_account_threshold", u64::from(cfg.account_threshold), 1, ACCOUNT_THRESHOLD_MAX)?;
    check_range("refusal_guard_account_window_secs", cfg.account_window_secs, STORM_SECS_MIN, STORM_SECS_MAX)?;
    check_range("refusal_guard_account_cooldown_secs", cfg.account_cooldown_secs, TTL_MIN, ACCOUNT_COOLDOWN_MAX)?;
    let (lo, hi) = EVIDENCE_HOURS_RANGE;
    check_range("refusal_guard_evidence_retention_hours", cfg.evidence_retention_hours, lo, hi)?;
    let (lo, hi) = EVIDENCE_MB_RANGE;
    check_range("refusal_guard_evidence_max_mb", cfg.evidence_max_mb, lo, hi)?;
    Ok(())
}

fn check_range(key: &str, v: u64, lo: u64, hi: u64) -> Result<(), String> {
    if (lo..=hi).contains(&v) {
        Ok(())
    } else {
        Err(format!("{key} 须在 {lo}..={hi} 之间,收到 {v}"))
    }
}

/// admin `PUT /settings` 写侧校验:`key` 是 `refusal_guard_*` 之一时返回归一化后的值,
/// 非法则给出可读原因。不是本模块的键返回 `None`(调用方走别的分支)。
pub fn validate_setting(key: &str, v: &serde_json::Value) -> Option<Result<serde_json::Value, String>> {
    let num = |lo: u64, hi: u64| -> Result<serde_json::Value, String> {
        let n = v.as_u64().ok_or_else(|| format!("{key} 须为非负整数"))?;
        check_range(key, n, lo, hi).map(|_| serde_json::json!(n))
    };
    Some(match key {
        "refusal_guard_mode" | "refusal_guard_storm_mode" | "refusal_guard_conv_mode"
        | "refusal_guard_account_mode" => mode_setting(key, v),
        "refusal_guard_account_threshold" => num(1, ACCOUNT_THRESHOLD_MAX),
        "refusal_guard_account_window_secs" => num(STORM_SECS_MIN, STORM_SECS_MAX),
        "refusal_guard_account_cooldown_secs" => num(TTL_MIN, ACCOUNT_COOLDOWN_MAX),
        "refusal_guard_evidence_retention_hours" => num(EVIDENCE_HOURS_RANGE.0, EVIDENCE_HOURS_RANGE.1),
        "refusal_guard_evidence_max_mb" => num(EVIDENCE_MB_RANGE.0, EVIDENCE_MB_RANGE.1),
        "refusal_guard_conv_threshold" => num(CONV_THRESHOLD_MIN, CONV_THRESHOLD_MAX),
        "refusal_guard_conv_ttl_secs" => num(TTL_MIN, TTL_MAX),
        "refusal_guard_retries" => num(0, RETRIES_MAX),
        "refusal_guard_ttl_secs" => num(TTL_MIN, TTL_MAX),
        "refusal_guard_storm_threshold" => num(STORM_THRESHOLD_MIN, STORM_THRESHOLD_MAX),
        "refusal_guard_storm_window_secs" | "refusal_guard_pause_secs" => num(STORM_SECS_MIN, STORM_SECS_MAX),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 证据保留键() {
        assert_eq!(validate_setting("refusal_guard_evidence_retention_hours", &json!(168)).unwrap().unwrap(), json!(168));
        assert!(validate_setting("refusal_guard_evidence_retention_hours", &json!(0)).unwrap().is_err());
        assert!(validate_setting("refusal_guard_evidence_max_mb", &json!(5)).unwrap().is_err());
        assert_eq!(validate_setting("refusal_guard_evidence_max_mb", &json!(1024)).unwrap().unwrap(), json!(1024));
        assert!(validate(&RefusalGuardConfig::default()).is_ok());
    }

    #[test]
    fn validate_setting_normalizes_and_rejects() {
        assert_eq!(validate_setting("refusal_guard_mode", &json!(" Enforce ")).unwrap().unwrap(), json!("enforce"));
        let e = validate_setting("refusal_guard_mode", &json!("block")).unwrap().unwrap_err();
        assert!(e.contains("refusal_guard_mode"), "报错点名本模块的键: {e}");
        assert_eq!(validate_setting("refusal_guard_retries", &json!(0)).unwrap().unwrap(), json!(0));
        assert!(validate_setting("refusal_guard_retries", &json!(6)).unwrap().is_err());
        assert!(validate_setting("refusal_guard_retries", &json!(-1)).unwrap().is_err());
        assert!(validate_setting("refusal_guard_ttl_secs", &json!(60)).unwrap().is_err(), "太短等于没记");
        assert_eq!(validate_setting("refusal_guard_ttl_secs", &json!(7200)).unwrap().unwrap(), json!(7200));
        assert!(validate_setting("batch_guard_mode", &json!("off")).is_none(), "不是本模块的键");
        assert_eq!(validate_setting("refusal_guard_storm_mode", &json!("Observe")).unwrap().unwrap(), json!("observe"));
        let e = validate_setting("refusal_guard_storm_mode", &json!("x")).unwrap().unwrap_err();
        assert!(e.contains("refusal_guard_storm_mode"), "{e}");
        assert!(validate_setting("refusal_guard_storm_threshold", &json!(0)).unwrap().is_err());
        assert!(validate_setting("refusal_guard_storm_threshold", &json!(1001)).unwrap().is_err());
        assert_eq!(validate_setting("refusal_guard_storm_threshold", &json!(1)).unwrap().unwrap(), json!(1));
        assert_eq!(validate_setting("refusal_guard_pause_secs", &json!(600)).unwrap().unwrap(), json!(600));
        assert!(validate_setting("refusal_guard_pause_secs", &json!(59)).unwrap().is_err());
        assert!(validate_setting("refusal_guard_storm_window_secs", &json!(86_401)).unwrap().is_err());
    }

    #[test]
    fn config_tolerates_partial_yaml_and_defaults_to_observe() {
        let c: RefusalGuardConfig = serde_json::from_value(json!({"mode": "ENFORCE"})).unwrap();
        assert_eq!(c.mode, RefusalGuardMode::Enforce);
        assert_eq!(c.retries, DEFAULT_RETRIES);
        assert_eq!(c.ttl_secs, DEFAULT_TTL_SECS);
        assert_eq!(RefusalGuardConfig::default().mode, RefusalGuardMode::Observe, "代码默认只观察");
        assert!(validate(&RefusalGuardConfig::default()).is_ok());
        assert!(validate(&RefusalGuardConfig { ttl_secs: 10, ..Default::default() }).is_err());
        assert!(validate(&RefusalGuardConfig { storm_threshold: 0, ..Default::default() }).is_err());
        let d = RefusalGuardConfig::default();
        assert_eq!((d.storm_mode, d.storm_threshold), (RefusalGuardMode::Enforce, 3), "拒答暂停上线即拦");
        assert_eq!((d.storm_window_secs, d.pause_secs), (600, 600), "10 分钟内 3 次 → 停 10 分钟");
        assert!(validate(&RefusalGuardConfig { pause_secs: 10, ..Default::default() }).is_err());
        let c: RefusalGuardConfig = serde_json::from_value(json!({"mode": "enforce"})).unwrap();
        assert_eq!(c.storm_mode, RefusalGuardMode::Enforce, "yaml 没写也取默认 enforce");
        assert_eq!(c.conv_mode, RefusalGuardMode::Enforce, "会话级拦截 yaml 没写也取默认 enforce");
        assert_eq!((d.conv_threshold, d.conv_ttl_secs), (2, 3600), "被拒 2 次 → 拦 1 小时");
        assert!(validate(&RefusalGuardConfig { conv_threshold: 0, ..Default::default() }).is_err());
        assert!(validate(&RefusalGuardConfig { conv_ttl_secs: 10, ..Default::default() }).is_err());
    }

    #[test]
    fn validate_setting_conv_keys() {
        assert_eq!(validate_setting("refusal_guard_conv_mode", &json!("OFF")).unwrap().unwrap(), json!("off"));
        assert!(validate_setting("refusal_guard_conv_mode", &json!("x")).unwrap().is_err());
        assert_eq!(validate_setting("refusal_guard_conv_threshold", &json!(3)).unwrap().unwrap(), json!(3));
        assert!(validate_setting("refusal_guard_conv_threshold", &json!(0)).unwrap().is_err());
        assert!(validate_setting("refusal_guard_conv_threshold", &json!(21)).unwrap().is_err());
        assert!(validate_setting("refusal_guard_conv_ttl_secs", &json!(299)).unwrap().is_err());
        assert_eq!(validate_setting("refusal_guard_conv_ttl_secs", &json!(7200)).unwrap().unwrap(), json!(7200));
    }
}
