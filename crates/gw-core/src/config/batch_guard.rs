//! 批量任务拦截的配置(`system.yaml` 的 `batch_guard` 段 / 热设置 `batch_guard_*`)。
//!
//! 只放配置类型、解析与写侧校验(admin 与 worker 共用同一套规则)。判定逻辑与进程级
//! 计数状态在编排层 `gw-app/src/worker/gates/batch_guard.rs`(2026-10-28 从 gw-core 迁出)。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BatchGuardMode {
    Off,
    #[default]
    Observe,
    Enforce,
}

impl<'de> Deserialize<'de> for BatchGuardMode {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        parse_mode(&s).map_err(serde::de::Error::custom)
    }
}

pub fn parse_mode(s: &str) -> Result<BatchGuardMode, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(BatchGuardMode::Off),
        "observe" => Ok(BatchGuardMode::Observe),
        "enforce" => Ok(BatchGuardMode::Enforce),
        other => Err(format!("batch_guard_mode 只能是 off / observe / enforce,收到 {other:?}")),
    }
}

pub fn mode_str(m: BatchGuardMode) -> &'static str {
    match m {
        BatchGuardMode::Off => "off",
        BatchGuardMode::Observe => "observe",
        BatchGuardMode::Enforce => "enforce",
    }
}

/// `system.yaml` 顶层 `batch_guard` 段。结构体级 `#[serde(default)]` + 不拒未知字段:
/// 少写/多写一个键都不能让共用 yaml 的容器起不来(同 [`super::automode::AutoModeConfig`])。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BatchGuardConfig {
    pub mode: BatchGuardMode,
    /// 滑动窗口(秒)。
    pub window_secs: u64,
    /// 窗口内同一模板的脚本形态请求数达到它(且占比达标)即判定。
    pub threshold: u32,
    /// 判定后持续多久(秒)。
    pub block_secs: u64,
    /// 指纹取模板开头多少个字符。
    pub prefix_chars: usize,
    /// 命中即判定(模板开头 `starts_with`)。
    pub block_prefixes: Vec<String>,
    /// 命中即放行。
    pub allow_prefixes: Vec<String>,
    // ── 按终端用户的规则(请求带 `x-gw-end-user` 才生效,逻辑在 gw-app `gates/user_guard.rs`)──
    /// 单轮量:同一用户窗口内「无工具且 ≤3 条消息」的请求数达到 `volume_threshold` 即判定。
    pub volume_mode: BatchGuardMode,
    pub volume_threshold: u32,
    /// 新会话速率:同一用户窗口内「只有一条 user 消息」的请求数达到 `session_threshold` 即判定。
    pub session_mode: BatchGuardMode,
    pub session_threshold: u32,
    /// 按用户判定(单轮量 / 新会话速率 / 按用户的模板判定)后暂停多久(秒)。拒答暂停另用
    /// `refusal_guard_pause_secs`。
    pub user_block_secs: u64,
    // ── 逐条筛查(gw-app `gates/request_screen.rs`,跟随 `mode`)的阈值,2026-12-03 起可热调 ──
    /// 探针:`max_tokens` ≤ 它(且满足其余探针特征)判为探针。
    pub screen_probe_max_tokens: u64,
    /// 超大输入:估算输入 token 超过它即拦。
    pub screen_oversize_tokens: u64,
    /// 自动续写循环:最后一条 assistant 之后同一段文字重复 ≥ 它次即拦。
    pub screen_repeat_min: u32,
}

pub const DEFAULT_WINDOW_SECS: u64 = 600;
pub const DEFAULT_THRESHOLD: u32 = 40;
pub const DEFAULT_BLOCK_SECS: u64 = 6 * 3600;
pub const DEFAULT_PREFIX_CHARS: usize = 80;
pub const DEFAULT_VOLUME_THRESHOLD: u32 = 60;
pub const DEFAULT_SESSION_THRESHOLD: u32 = 40;
pub const DEFAULT_USER_BLOCK_SECS: u64 = 1800;
pub const DEFAULT_SCREEN_PROBE_MAX_TOKENS: u64 = 64;
pub const DEFAULT_SCREEN_OVERSIZE_TOKENS: u64 = 1_500_000;
pub const DEFAULT_SCREEN_REPEAT_MIN: u32 = 3;
const SCREEN_PROBE_RANGE: (u64, u64) = (1, 1024);
const SCREEN_OVERSIZE_RANGE: (u64, u64) = (100_000, 10_000_000);
const SCREEN_REPEAT_RANGE: (u64, u64) = (2, 50);

impl Default for BatchGuardConfig {
    fn default() -> Self {
        Self {
            mode: BatchGuardMode::default(),
            window_secs: DEFAULT_WINDOW_SECS,
            threshold: DEFAULT_THRESHOLD,
            block_secs: DEFAULT_BLOCK_SECS,
            prefix_chars: DEFAULT_PREFIX_CHARS,
            block_prefixes: Vec::new(),
            allow_prefixes: Vec::new(),
            // 按用户的两条新规则先 observe:收集按用户的分布再定阈值(计划 11-20)。
            volume_mode: BatchGuardMode::Observe,
            volume_threshold: DEFAULT_VOLUME_THRESHOLD,
            session_mode: BatchGuardMode::Observe,
            session_threshold: DEFAULT_SESSION_THRESHOLD,
            user_block_secs: DEFAULT_USER_BLOCK_SECS,
            screen_probe_max_tokens: DEFAULT_SCREEN_PROBE_MAX_TOKENS,
            screen_oversize_tokens: DEFAULT_SCREEN_OVERSIZE_TOKENS,
            screen_repeat_min: DEFAULT_SCREEN_REPEAT_MIN,
        }
    }
}

const MAX_PREFIXES: usize = 64;
const MAX_PREFIX_LEN: usize = 500;

/// 整份配置校验(worker 热应用前)。规则与 [`validate_setting`] 同源。
pub fn validate(cfg: &BatchGuardConfig) -> Result<(), String> {
    check_range("batch_guard_window_secs", cfg.window_secs, 60, 86_400)?;
    check_range("batch_guard_threshold", u64::from(cfg.threshold), 2, 100_000)?;
    check_range("batch_guard_block_secs", cfg.block_secs, 60, 7 * 86_400)?;
    check_range("batch_guard_prefix_chars", cfg.prefix_chars as u64, 16, 1000)?;
    check_prefixes("batch_guard_block_prefixes", &cfg.block_prefixes)?;
    check_prefixes("batch_guard_allow_prefixes", &cfg.allow_prefixes)?;
    check_range("batch_guard_volume_threshold", u64::from(cfg.volume_threshold), 2, 100_000)?;
    check_range("batch_guard_session_threshold", u64::from(cfg.session_threshold), 2, 100_000)?;
    check_range("batch_guard_user_block_secs", cfg.user_block_secs, 60, 7 * 86_400)?;
    let (lo, hi) = SCREEN_PROBE_RANGE;
    check_range("batch_guard_screen_probe_max_tokens", cfg.screen_probe_max_tokens, lo, hi)?;
    let (lo, hi) = SCREEN_OVERSIZE_RANGE;
    check_range("batch_guard_screen_oversize_tokens", cfg.screen_oversize_tokens, lo, hi)?;
    let (lo, hi) = SCREEN_REPEAT_RANGE;
    check_range("batch_guard_screen_repeat_min", u64::from(cfg.screen_repeat_min), lo, hi)?;
    Ok(())
}

fn check_range(key: &str, v: u64, lo: u64, hi: u64) -> Result<(), String> {
    if (lo..=hi).contains(&v) {
        Ok(())
    } else {
        Err(format!("{key} 须在 {lo}..={hi} 之间,收到 {v}"))
    }
}

fn check_prefixes(key: &str, list: &[String]) -> Result<(), String> {
    if list.len() > MAX_PREFIXES {
        return Err(format!("{key} 最多 {MAX_PREFIXES} 条,收到 {}", list.len()));
    }
    for p in list {
        let n = p.trim().chars().count();
        if n == 0 {
            return Err(format!("{key} 不能含空串(空前缀会匹配所有请求)"));
        }
        if n > MAX_PREFIX_LEN {
            return Err(format!("{key} 单条最长 {MAX_PREFIX_LEN} 字符,收到 {n}"));
        }
    }
    Ok(())
}

/// admin `PUT /settings` 写侧校验:`key` 是 `batch_guard_*` 之一时返回归一化后的值,
/// 非法则给出可读原因。不是本模块的键返回 `None`(调用方走别的分支)。
///
/// 写侧与 worker 读侧用同一套规则 —— 否则「存进去了、worker 拒绝并沿用上一份」,
/// 面板却显示已保存。
pub fn validate_setting(key: &str, v: &serde_json::Value) -> Option<Result<serde_json::Value, String>> {
    let num = |lo: u64, hi: u64| -> Result<serde_json::Value, String> {
        let n = v.as_u64().ok_or_else(|| format!("{key} 须为非负整数"))?;
        check_range(key, n, lo, hi).map(|_| serde_json::json!(n))
    };
    let list = || -> Result<serde_json::Value, String> {
        let arr = v.as_array().ok_or_else(|| format!("{key} 须为字符串数组"))?;
        let mut out: Vec<String> = Vec::with_capacity(arr.len());
        for x in arr {
            let s = x.as_str().ok_or_else(|| format!("{key} 须为字符串数组"))?;
            let s = s.trim().to_string();
            if !out.contains(&s) {
                out.push(s);
            }
        }
        check_prefixes(key, &out).map(|_| serde_json::json!(out))
    };
    Some(match key {
        "batch_guard_mode" | "batch_guard_volume_mode" | "batch_guard_session_mode" => mode_setting(key, v),
        "batch_guard_window_secs" => num(60, 86_400),
        "batch_guard_threshold" => num(2, 100_000),
        "batch_guard_block_secs" => num(60, 7 * 86_400),
        "batch_guard_prefix_chars" => num(16, 1000),
        "batch_guard_block_prefixes" => list(),
        "batch_guard_allow_prefixes" => list(),
        "batch_guard_volume_threshold" | "batch_guard_session_threshold" => num(2, 100_000),
        "batch_guard_user_block_secs" => num(60, 7 * 86_400),
        "batch_guard_screen_probe_max_tokens" => num(SCREEN_PROBE_RANGE.0, SCREEN_PROBE_RANGE.1),
        "batch_guard_screen_oversize_tokens" => num(SCREEN_OVERSIZE_RANGE.0, SCREEN_OVERSIZE_RANGE.1),
        "batch_guard_screen_repeat_min" => num(SCREEN_REPEAT_RANGE.0, SCREEN_REPEAT_RANGE.1),
        _ => return None,
    })
}

/// 模式类热设置的写侧校验(报错点名具体的键)。各 `*_mode` 键共用,拒答记忆那边也用它。
pub fn mode_setting(key: &str, v: &serde_json::Value) -> Result<serde_json::Value, String> {
    match v.as_str() {
        Some(s) => parse_mode(s)
            .map(|m| serde_json::json!(mode_str(m)))
            .map_err(|e| e.replace("batch_guard_mode", key)),
        None => Err(format!("{key} 须为字符串")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 逐条筛查阈值键() {
        assert_eq!(validate_setting("batch_guard_screen_probe_max_tokens", &json!(128)).unwrap().unwrap(), json!(128));
        assert!(validate_setting("batch_guard_screen_probe_max_tokens", &json!(0)).unwrap().is_err());
        assert!(validate_setting("batch_guard_screen_oversize_tokens", &json!(50_000)).unwrap().is_err());
        assert_eq!(validate_setting("batch_guard_screen_oversize_tokens", &json!(2_000_000)).unwrap().unwrap(), json!(2_000_000));
        assert!(validate_setting("batch_guard_screen_repeat_min", &json!(1)).unwrap().is_err());
        assert!(validate(&BatchGuardConfig::default()).is_ok());
        assert!(validate(&BatchGuardConfig { screen_repeat_min: 1, ..Default::default() }).is_err());
    }

    #[test]
    fn validate_setting_normalizes_and_rejects() {
        assert_eq!(validate_setting("batch_guard_mode", &json!(" Enforce ")).unwrap().unwrap(), json!("enforce"));
        assert!(validate_setting("batch_guard_mode", &json!("block")).unwrap().is_err());
        assert!(validate_setting("batch_guard_threshold", &json!(1)).unwrap().is_err());
        assert_eq!(validate_setting("batch_guard_threshold", &json!(40)).unwrap().unwrap(), json!(40));
        assert!(validate_setting("batch_guard_window_secs", &json!(-5)).unwrap().is_err());
        assert_eq!(
            validate_setting("batch_guard_block_prefixes", &json!([" a ", "a", "b"])).unwrap().unwrap(),
            json!(["a", "b"]),
            "去空白、去重"
        );
        assert!(validate_setting("batch_guard_block_prefixes", &json!(["  "])).unwrap().is_err(), "空前缀会拦所有请求");
        assert!(validate_setting("cache_floor_ratio", &json!(0.5)).is_none(), "不是本模块的键");
    }

    #[test]
    fn per_user_settings_validate() {
        assert_eq!(validate_setting("batch_guard_volume_mode", &json!(" ENFORCE ")).unwrap().unwrap(), json!("enforce"));
        let e = validate_setting("batch_guard_session_mode", &json!("block")).unwrap().unwrap_err();
        assert!(e.contains("batch_guard_session_mode"), "报错点名具体的键: {e}");
        assert!(validate_setting("batch_guard_volume_mode", &json!(1)).unwrap().is_err());
        assert_eq!(validate_setting("batch_guard_volume_threshold", &json!(60)).unwrap().unwrap(), json!(60));
        assert!(validate_setting("batch_guard_session_threshold", &json!(1)).unwrap().is_err());
        assert!(validate_setting("batch_guard_user_block_secs", &json!(59)).unwrap().is_err());
        assert_eq!(validate_setting("batch_guard_user_block_secs", &json!(1800)).unwrap().unwrap(), json!(1800));
        assert!(validate(&BatchGuardConfig { user_block_secs: 10, ..Default::default() }).is_err());
        assert!(validate(&BatchGuardConfig { volume_threshold: 0, ..Default::default() }).is_err());
    }

    #[test]
    fn config_tolerates_partial_yaml_and_case() {
        let c: BatchGuardConfig = serde_json::from_value(json!({"mode": "ENFORCE"})).unwrap();
        assert_eq!(c.mode, BatchGuardMode::Enforce);
        assert_eq!(c.threshold, DEFAULT_THRESHOLD);
        assert_eq!(BatchGuardConfig::default().mode, BatchGuardMode::Observe, "代码默认只观察");
        let d = BatchGuardConfig::default();
        assert_eq!((d.volume_mode, d.volume_threshold), (BatchGuardMode::Observe, 60));
        assert_eq!((d.session_mode, d.session_threshold), (BatchGuardMode::Observe, 40));
        assert_eq!(d.user_block_secs, 1800);
        assert!(validate(&d).is_ok());
    }
}
