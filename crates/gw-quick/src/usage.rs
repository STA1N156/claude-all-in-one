//! Quick 套餐额度:`profile/usage`(经 invokeAgent 代理,与官方客户端同一入口)。
//!
//! 业务体(11-22 实测,`QUICK_LITE_FREE_TRIAL`):
//!
//! ```json
//! {"session": {"used": 0, "limit": 100, "percent": 0, "resets_at": null},
//!  "monthly": {"used": 0, "limit": 600, "percent": 0, "resets_at": "<epoch>"},
//!  "subscription": {"subscription_type": "QUICK_LITE_FREE_TRIAL",
//!                   "free_trial_metadata": {"status": "ACTIVE", "expiry_date": "<epoch>"}},
//!  "overage_consumed_minutes": null, ...}
//! ```
//!
//! 只做展示:主额度用月度窗口,会话/月度两个窗口逐个渲染,试用到期日写进标签。
//! 数值单位上游没写明(超额字段按分钟计),这里原样透传,不换算成别家的积分。

use gw_core::account::Account;
use gw_core::error::UpstreamError;
use gw_core::provider::{AccountQuota, QuotaWindow};
use serde_json::Value;

use crate::config::QuickConfig;
use crate::memory::invoke_get;

/// 上游 `profile/usage` 路径。
pub const USAGE_PATH: &str = "profile/usage";

/// 查一次套餐额度(只读)。
pub async fn fetch_usage(
    account: &Account,
    config: &QuickConfig,
) -> Result<Option<AccountQuota>, UpstreamError> {
    let body = invoke_get(account, config, USAGE_PATH).await?;
    Ok(parse_usage(&body))
}

/// 解析 `profile/usage` 业务体;没有月度窗口时返回 `None`(前端显示 —)。
pub fn parse_usage(body: &Value) -> Option<AccountQuota> {
    let monthly = body.get("monthly").and_then(usage_window)?;
    let session = body.get("session").and_then(usage_window);

    let mut quota = AccountQuota::from_used_limit(monthly.used, monthly.limit);
    quota.windows = [session.map(|w| w.into_window("会话")), Some(monthly.into_window("月度"))]
        .into_iter()
        .flatten()
        .collect();

    let subscription = body.get("subscription");
    let plan = subscription
        .and_then(|s| s.get("subscription_type"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    quota.plan_tier = plan.clone();
    quota.currency = Some(plan_label(plan.as_deref(), subscription));
    Some(quota)
}

/// 单个用量窗口(会话 / 月度)。
struct UsageWindow {
    used: f64,
    limit: f64,
    percent: f64,
    resets_at: Option<i64>,
}

impl UsageWindow {
    fn into_window(self, label: &str) -> QuotaWindow {
        QuotaWindow {
            label: format!("{label} {}/{}", fmt_num(self.used), fmt_num(self.limit)),
            percent_used: self.percent,
            reset_at: self.resets_at,
            ..QuotaWindow::default()
        }
    }
}

fn usage_window(v: &Value) -> Option<UsageWindow> {
    let used = num(v.get("used")?)?;
    let limit = num(v.get("limit")?)?;
    let percent = v
        .get("percent")
        .and_then(num)
        .unwrap_or(if limit > 0.0 { used / limit * 100.0 } else { 0.0 });
    Some(UsageWindow {
        used,
        limit,
        percent,
        resets_at: v.get("resets_at").and_then(epoch_secs),
    })
}

/// 数字或数字字符串。
fn num(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// 时间戳:秒或毫秒,数字或字符串;毫秒自动折算成秒。
fn epoch_secs(v: &Value) -> Option<i64> {
    let raw = num(v)? as i64;
    if raw <= 0 {
        return None;
    }
    Some(if raw > 100_000_000_000 { raw / 1000 } else { raw })
}

fn fmt_num(x: f64) -> String {
    if x.fract() == 0.0 {
        format!("{}", x as i64)
    } else {
        format!("{x:.1}")
    }
}

/// 标签:档位 + 试用状态与到期日(北京时间日期)。
fn plan_label(plan: Option<&str>, subscription: Option<&Value>) -> String {
    let mut label = format!("Quick {}", plan.unwrap_or("未知档位"));
    let trial = subscription.and_then(|s| s.get("free_trial_metadata"));
    if let Some(trial) = trial.filter(|t| !t.is_null()) {
        let status = trial.get("status").and_then(Value::as_str).unwrap_or("?");
        match trial.get("expiry_date").and_then(epoch_secs) {
            Some(ts) => label.push_str(&format!(" · 试用{status} 到期 {}", bj_date(ts))),
            None => label.push_str(&format!(" · 试用{status}")),
        }
    }
    label
}

/// unix 秒 → 北京时间 `YYYY-MM-DD`(civil-from-days,免引日期库)。
fn bj_date(ts: i64) -> String {
    let days = (ts + 8 * 3600).div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 试用号_两个窗口与到期日() {
        let body = json!({
            "session": {"used": 12, "limit": 100, "label": "Session usage", "percent": 12, "warning": null, "resets_at": null},
            "monthly": {"used": 150, "limit": 600, "label": "Monthly usage", "percent": 25, "resets_at": "1798732800"},
            "overage_monthly": null,
            "subscription": {"subscription_type": "QUICK_LITE_FREE_TRIAL",
                             "free_trial_metadata": {"status": "ACTIVE", "expiry_date": 1797868800000_i64}},
        });
        let q = parse_usage(&body).unwrap();
        assert_eq!((q.used, q.limit, q.remaining), (150.0, 600.0, 450.0));
        assert_eq!(q.plan_tier.as_deref(), Some("QUICK_LITE_FREE_TRIAL"));
        assert_eq!(
            q.currency.as_deref(),
            Some("Quick QUICK_LITE_FREE_TRIAL · 试用ACTIVE 到期 2026-12-22")
        );
        assert_eq!(q.windows.len(), 2);
        assert_eq!(q.windows[0].label, "会话 12/100");
        assert_eq!(q.windows[0].reset_at, None);
        assert_eq!(q.windows[1].label, "月度 150/600");
        assert_eq!(q.windows[1].percent_used, 25.0);
        assert_eq!(q.windows[1].reset_at, Some(1_798_732_800));
    }

    #[test]
    fn 缺百分比按用量折算_无试用信息() {
        let body = json!({
            "monthly": {"used": 30, "limit": 600},
            "subscription": {"subscription_type": "QUICK_PLUS", "free_trial_metadata": null},
        });
        let q = parse_usage(&body).unwrap();
        assert_eq!(q.windows.len(), 1);
        assert_eq!(q.windows[0].percent_used, 5.0);
        assert_eq!(q.currency.as_deref(), Some("Quick QUICK_PLUS"));
    }

    #[test]
    fn 没有月度窗口返回空() {
        assert!(parse_usage(&json!({"session": {"used": 1, "limit": 100}})).is_none());
        assert!(parse_usage(&json!({})).is_none());
    }

    #[test]
    fn 北京日期换算() {
        assert_eq!(bj_date(0), "1970-01-01");
        // 2026-12-21 16:00 UTC = 北京 12-22 00:00
        assert_eq!(bj_date(1_797_868_800), "2026-12-22");
        assert_eq!(bj_date(1_797_868_799), "2026-12-21");
    }
}
