// 来源：openai/codex backend-client/src/client.rs，已对齐 rust-v0.177.3。
// 已修改：只保留 wham/usage 和流量窗口到 caio AccountQuota 的映射，网络按账号代理与隔离连接池执行。

use std::sync::Arc;

use gw_core::account::Account;
use gw_core::error::UpstreamError;
use gw_core::provider::{AccountQuota, QuotaWindow};
use serde_json::Value;

use crate::auth::map_transport_error;
use crate::config::CodexConfig;
use crate::identity::CodexIdentity;
use crate::transport::http;
use crate::transport::stream::RateLimitSnapshot;
use crate::transport::AccountTransportPool;

pub async fn fetch_account_quota(
    account: &Account,
    config: &CodexConfig,
) -> Result<AccountQuota, UpstreamError> {
    fetch_account_quota_with_pool(account, config, None).await
}

pub async fn fetch_account_quota_with_pool(
    account: &Account,
    config: &CodexConfig,
    pool: Option<Arc<AccountTransportPool>>,
) -> Result<AccountQuota, UpstreamError> {
    let mut transport = config.transport_for_account(account)?;
    transport.account_id = Some(account.account_id.clone());
    if let Some(pool) = pool {
        transport.pool = Some(pool);
    }
    let headers = backend_headers(account)?;
    let response = http::get(
        &format!("{}wham/usage", config.chatgpt_base_url),
        headers,
        &transport,
    )
    .await
    .map_err(map_transport_error)?;
    let status = response.status;
    let body = response.into_bytes().await.map_err(map_transport_error)?;
    if !(200..300).contains(&status) {
        return Err(crate::auth::classify_inference_error(Some(status), &body));
    }
    let payload: Value = serde_json::from_slice(&body).map_err(|error| {
        UpstreamError::new(
            gw_core::error::UpstreamErrorKind::ServerError,
            error.to_string(),
        )
    })?;
    let quota = quota_from_usage_payload(&payload)?;
    for window in &quota.windows {
        tracing::debug!(
            account = %account.account_id,
            source = "wham/usage",
            window = %window.label,
            percent_used = window.percent_used,
            "codex 额度快照"
        );
    }
    Ok(quota)
}

/// 控制面(`wham/*`)请求头:与该号真 Codex CLI 的身份一致(originator / UA / 账号头)。
/// 额度查询与重置卡共用,保证两者在上游眼里是同一个客户端。
pub(crate) fn backend_headers(account: &Account) -> Result<Vec<(String, String)>, UpstreamError> {
    let identity = identity_for(account);
    let account_id = account
        .extra_str("chatgpt_account_id")
        .ok_or_else(|| UpstreamError::bad_request("codex 缺少 chatgpt_account_id"))?;
    let access_token = account
        .extra_str("access_token")
        .ok_or_else(|| UpstreamError::bad_request("codex 缺少 access_token"))?;
    Ok(vec![
        ("authorization".to_owned(), format!("Bearer {access_token}")),
        ("chatgpt-account-id".to_owned(), account_id.to_owned()),
        ("originator".to_owned(), identity.originator.clone()),
        ("user-agent".to_owned(), identity.user_agent()),
        ("accept".to_owned(), "*/*".to_owned()),
        ("accept-encoding".to_owned(), "zstd,gzip".to_owned()),
    ])
}

pub fn quota_from_usage_payload(payload: &Value) -> Result<AccountQuota, UpstreamError> {
    let mut snapshots = Vec::new();
    if let Some(rate_limit) = payload.get("rate_limit") {
        snapshots.push(RateLimitSnapshot {
            limit_id: "codex".to_owned(),
            primary: window_from_json(rate_limit.get("primary_window")),
            secondary: window_from_json(rate_limit.get("secondary_window")),
        });
    }
    if let Some(additional) = payload
        .get("additional_rate_limits")
        .and_then(Value::as_array)
    {
        for item in additional {
            let limit_id = item
                .get("metered_feature")
                .or_else(|| item.get("limit_name"))
                .and_then(Value::as_str)
                .unwrap_or("codex")
                .to_owned();
            let rate_limit = item.get("rate_limit").cloned().unwrap_or(Value::Null);
            snapshots.push(RateLimitSnapshot {
                limit_id,
                primary: window_from_json(rate_limit.get("primary_window")),
                secondary: window_from_json(rate_limit.get("secondary_window")),
            });
        }
    }
    let plan_type = payload.get("plan_type").and_then(Value::as_str);
    let mut quota = AccountQuota::from_windows(
        windows_from_snapshots(&snapshots),
        plan_type.map(str::to_uppercase),
    );
    // 后台徽章显示套餐名;原始 plan_type 仍在 currency(悬停提示第一行)。
    quota.plan_tier = plan_type.map(plan_display_name);
    // 重置卡张数(2026-12-01 prolite 实测:`{"available_count":2,"applicable_available_count":2}`)。
    // 官方客户端只读 available_count;缺这个对象(老后端)= 不知道,保持 None。
    quota.reset_credits = payload
        .get("rate_limit_reset_credits")
        .and_then(|v| v.get("available_count"))
        .and_then(Value::as_i64);
    Ok(quota)
}

/// wham/usage 的 `plan_type` → 套餐显示名,照抄官方 Codex CLI 的叫法
/// (codex-rs/protocol/src/auth.rs `KnownPlan::display_name`,rust-v0.178.0),
/// 免得我们自己起名和用户在 Codex `/status` 里看到的对不上。
///
/// 注意官方叫法里 `prolite` 才叫「Pro」,`pro` 叫「Pro (More)」。
/// `free` 写成全大写 `FREE`:worker 回填档位、前端红色徽章都按 `FREE` 判免费号。
/// 不认识的新套餐原样返回,至少能看到是什么。
pub(crate) fn plan_display_name(plan_type: &str) -> String {
    let name = match plan_type.to_ascii_lowercase().as_str() {
        "free" => "FREE",
        "go" => "Go",
        "plus" => "Plus",
        "pro" => "Pro (More)",
        "prolite" => "Pro",
        "promax" => "Pro (Max)",
        "team" => "Team",
        "self_serve_business_prolite" => "Self Serve Business ProLite",
        "self_serve_business_usage_based" => "Self Serve Business Usage Based",
        "business" => "Business",
        "ent26" | "enterprise" | "hc" | "hc_consumption" | "law" | "finserv" => "Enterprise",
        "enterprise_cbp_automation" => "Enterprise (Automation)",
        "enterprise_cbp_usage_based" => "Enterprise CBP Usage Based",
        "edu" | "education" => "Edu",
        "edu_plus" => "Edu Plus",
        "edu_pro" => "Edu Pro",
        "sci" => "Academic Researchers",
        "sci_plus" => "Academic Researchers Plus",
        _ => return plan_type.to_owned(),
    };
    name.to_owned()
}

/// 为每个窗口填上观测时间戳（秒），供 worker `merge_cached_and_live_quota` 单调合并。
pub(crate) fn stamp_windows_observed_at(
    quota: &mut AccountQuota,
    observed_at: std::time::SystemTime,
) {
    let Some(obs_unix) = observed_at
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
    else {
        return;
    };
    for window in &mut quota.windows {
        if window.observed_at.is_none() {
            window.observed_at = Some(obs_unix);
        }
    }
}

/// Codex 额度窗口所管的模型(落库模型名前缀)。
const CODEX_WINDOW_MODEL_PREFIXES: &[&str] = &["gpt-", "codex"];

pub fn windows_from_snapshots(snapshots: &[RateLimitSnapshot]) -> Vec<QuotaWindow> {
    let has_window = |snapshot: &&RateLimitSnapshot| {
        snapshot.primary.is_some() || snapshot.secondary.is_some()
    };
    // 优先取最新一条有效 codex 快照（后到的流内事件覆盖握手头旧快照），避免陈旧快照覆盖新值。
    let Some(snapshot) = snapshots
        .iter()
        .rev()
        .find(|snapshot| snapshot.limit_id == "codex" && has_window(snapshot))
        .or_else(|| snapshots.iter().rev().find(has_window))
    else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    for window in [&snapshot.primary, &snapshot.secondary]
        .into_iter()
        .flatten()
    {
        windows.push(QuotaWindow {
            label: window
                .window_minutes
                .map(window_label)
                .unwrap_or_else(|| "window".to_owned()),
            percent_used: window.used_percent,
            reset_at: window.reset_at,
            // 声明窗口长度与所管模型,admin 据此按标准价折算窗口用量(见 gw-app admin/usage.rs
            // `/usage/window-cost`)。Codex 号只跑 GPT / codex 系模型,单价取热设置 codex_prices。
            window_secs: window.window_minutes.filter(|m| *m > 0).map(|m| m * 60),
            model_prefixes: CODEX_WINDOW_MODEL_PREFIXES.iter().map(|p| (*p).to_owned()).collect(),
            exclude_prefixes: Vec::new(),
            ..Default::default()
        });
    }
    windows
}

fn window_from_json(value: Option<&Value>) -> Option<crate::transport::stream::RateLimitWindow> {
    let value = value?;
    Some(crate::transport::stream::RateLimitWindow {
        used_percent: value.get("used_percent")?.as_f64()?,
        // wham/usage 用 `limit_window_seconds`(2026-11 实测,prolite 只有一个 604800s 的周窗口),
        // 流内 rate_limits 事件用 `window_minutes`,两种都认。
        window_minutes: value
            .get("window_minutes")
            .and_then(Value::as_i64)
            .or_else(|| value.get("limit_window_seconds").and_then(Value::as_i64).map(|s| s / 60)),
        reset_at: value.get("reset_at").and_then(Value::as_i64),
    })
}

fn window_label(minutes: i64) -> String {
    match minutes {
        300 => "5h".to_owned(),
        10080 => "7d".to_owned(),
        minutes if minutes % 1440 == 0 => format!("{}d", minutes / 1440),
        minutes if minutes % 60 == 0 => format!("{}h", minutes / 60),
        minutes => format!("{minutes}m"),
    }
}

fn identity_for(account: &Account) -> CodexIdentity {
    let extra_map = account.extra.clone().into_iter().collect();
    CodexIdentity::resolve_preserving(&extra_map, &account.account_id).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_payload_reads_reset_credit_count() {
        let with = serde_json::json!({
            "plan_type": "self_serve_business_prolite",
            "rate_limit": {"primary_window": {"used_percent": 100, "limit_window_seconds": 604800, "reset_at": 1}},
            "rate_limit_reset_credits": {"available_count": 2, "applicable_available_count": 2}
        });
        assert_eq!(quota_from_usage_payload(&with).unwrap().reset_credits, Some(2));
        let zero = serde_json::json!({"plan_type": "plus", "rate_limit_reset_credits": {"available_count": 0}});
        assert_eq!(quota_from_usage_payload(&zero).unwrap().reset_credits, Some(0));
        let absent = serde_json::json!({"plan_type": "plus"});
        assert_eq!(quota_from_usage_payload(&absent).unwrap().reset_credits, None, "缺对象 = 不知道");
    }

    #[test]
    fn usage_payload_becomes_5h_and_7d_windows() {
        let payload = serde_json::json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {"used_percent": 12.5, "window_minutes": 300, "reset_at": 100},
                "secondary_window": {"used_percent": 50, "window_minutes": 10080, "reset_at": 200}
            }
        });
        let quota = quota_from_usage_payload(&payload).unwrap();
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].label, "5h");
        assert_eq!(quota.windows[0].percent_used, 12.5);
        assert_eq!(quota.windows[1].label, "7d");
        assert_eq!(quota.percent_used, 50.0);
        assert_eq!(quota.currency.as_deref(), Some("PLUS"));
        assert_eq!(quota.plan_tier.as_deref(), Some("Plus"));
        assert_eq!(quota.windows[0].window_secs, Some(18_000));
        assert_eq!(quota.windows[0].model_prefixes, vec!["gpt-".to_string(), "codex".to_string()]);
    }

    /// wham/usage 的真实形状(2026-11-19 prolite 号):只有一个周窗口,时长字段是 limit_window_seconds。
    #[test]
    fn wham_usage_limit_window_seconds_becomes_7d_window() {
        let payload = serde_json::json!({
            "plan_type": "self_serve_business_prolite",
            "rate_limit": {
                "allowed": true, "limit_reached": false,
                "primary_window": {"used_percent": 0, "limit_window_seconds": 604800, "reset_after_seconds": 603912, "reset_at": 1795690736},
                "secondary_window": null
            }
        });
        let quota = quota_from_usage_payload(&payload).unwrap();
        assert_eq!(quota.windows.len(), 1);
        assert_eq!(quota.windows[0].label, "7d");
        assert_eq!(quota.windows[0].window_secs, Some(604_800));
        assert_eq!(quota.windows[0].reset_at, Some(1795690736));
        assert_eq!(quota.currency.as_deref(), Some("SELF_SERVE_BUSINESS_PROLITE"));
        assert_eq!(quota.plan_tier.as_deref(), Some("Self Serve Business ProLite"));
    }

    #[test]
    fn plan_display_name_follows_official_codex_names() {
        assert_eq!(plan_display_name("pro"), "Pro (More)");
        assert_eq!(plan_display_name("prolite"), "Pro");
        assert_eq!(plan_display_name("free"), "FREE");
        assert_eq!(plan_display_name("PLUS"), "Plus", "大小写不敏感");
        assert_eq!(plan_display_name("brand_new_plan"), "brand_new_plan", "不认识的原样返回");
    }

    #[test]
    fn missing_plan_type_leaves_tier_empty() {
        let quota = quota_from_usage_payload(&serde_json::json!({"rate_limit": null})).unwrap();
        assert_eq!(quota.plan_tier, None);
        assert_eq!(quota.currency, None);
    }

    #[test]
    fn windows_from_snapshots_prefers_latest_valid_codex_snapshot() {
        let older = RateLimitSnapshot {
            limit_id: "codex".into(),
            primary: Some(crate::transport::stream::RateLimitWindow {
                used_percent: 12.0,
                window_minutes: Some(300),
                reset_at: Some(100),
            }),
            secondary: None,
        };
        let newer = RateLimitSnapshot {
            limit_id: "codex".into(),
            primary: Some(crate::transport::stream::RateLimitWindow {
                used_percent: 98.0,
                window_minutes: Some(300),
                reset_at: Some(200),
            }),
            secondary: None,
        };
        let empty_trailing = RateLimitSnapshot {
            limit_id: "codex".into(),
            primary: None,
            secondary: None,
        };
        let windows = windows_from_snapshots(&[older, newer, empty_trailing]);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].percent_used, 98.0);
        assert_eq!(windows[0].reset_at, Some(200));
    }
}
