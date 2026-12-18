//! agy 账号额度与真实订阅档位的只读查询(2026-11-15)。
//!
//! 走账号自己的专属代理,用 agy 守护进程钥匙串里当前有效的 access token 调 Google Cloud Code PA
//! 两个只读接口,**不发任何对话**。端点、请求头、请求体都照抄 agy 1.5.9 自己发的(本机抓包):
//!
//! - `v1internal:loadCodeAssist`:订阅档位。真值在 `paidTier.id`(`g1-ultra-tier` /
//!   `g1-pro-tier` …);`currentTier` 对消费号恒为 `free-tier`,不能拿来判档。没有 `paidTier` = 免费号。
//! - `v1internal:retrieveUserQuotaSummary`:agy 启动时自己查的额度汇总。按**额度组**给出
//!   (`Gemini Models` = gemini-4 全系 + 3.8-flash;`Claude and GPT models`),每组一个**周额度**
//!   和一个 **5 小时额度**(`remainingFraction` + `resetTime`)。
//!
//! ⚠️ 两个坑(11-15 实测):
//! - 必须打 `daily-cloudcode-pa`:正式域 `cloudcode-pa` 对同一个号返回恒为 1 的假剩余;
//! - 必须带 agy CLI 的 User-Agent:换成别的 UA,汇总里**整组 Gemini 消失**
//!   (`fetchAvailableModels` 也会不给 gemini-4)。agy 升级后记得同步 [`USER_AGENT`]。

use std::time::Duration;

use gw_core::provider::{AccountQuota, QuotaWindow};
use serde_json::{json, Value};

const CLOUDCODE_BASE: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal:";
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// agy 1.6.0 在 ACP 模式下的原样 UA(含 `cl=` 构建号,与 agy-wire `transport.UserAgent` 一致)。
/// 2026-12-18 随 agy-wire 升到 1.6.0(cl=1046865824,官方抓包原文)。
const USER_AGENT: &str = "antigravity/cli/1.6.0 (aidev_client; os_type=linux; arch=amd64; cl=1046865824; auth_method=consumer; datacollection_opt_in=false; host_path=acp-client/1.0.0)";
/// agy 查模型目录 / 额度汇总时固定带的 project。
const CONSUMER_PROJECT: &str = "aicode-consumers";

/// 查一次额度。失败返回可读错误(调用方只记日志,不影响账号健康)。
pub async fn fetch_quota(access_token: &str, proxy: Option<&str>) -> Result<AccountQuota, String> {
    let mut builder = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .http1_only();
    if let Some(p) = proxy.filter(|p| !p.trim().is_empty()) {
        builder = builder.proxy(reqwest::Proxy::all(p).map_err(|e| format!("代理配置无效: {e}"))?);
    }
    let client = builder.build().map_err(|e| format!("构建 HTTP 客户端失败: {e}"))?;

    let lca = post(
        &client,
        access_token,
        "loadCodeAssist",
        &json!({ "metadata": { "ideType": "ANTIGRAVITY" } }),
    )
    .await?;
    let summary = post(
        &client,
        access_token,
        "retrieveUserQuotaSummary",
        &json!({ "project": CONSUMER_PROJECT }),
    )
    .await?;
    Ok(build_quota(&lca, &summary))
}

async fn post(
    client: &reqwest::Client,
    access_token: &str,
    method: &str,
    body: &Value,
) -> Result<Value, String> {
    let resp = client
        .post(format!("{CLOUDCODE_BASE}{method}"))
        .bearer_auth(access_token)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .json(body)
        .send()
        .await
        .map_err(|e| format!("{method} 请求失败: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let txt = resp.text().await.unwrap_or_default();
        let snippet: String = txt.chars().take(200).collect();
        return Err(format!("{method} HTTP {status}: {snippet}"));
    }
    resp.json::<Value>()
        .await
        .map_err(|e| format!("{method} 响应解析失败: {e}"))
}

/// 档位 id → 档位名(`ULTRA 20X` / `ULTRA 5X` / `PRO` / `FREE`;不认识的原样大写)。
/// `paidTier.name` 对 5x 与 20x 均返回 `"Google AI Ultra"`,必须按 `paidTier.id` 区分:
/// - `g1-ultra-lite-tier` = Google AI Ultra 5x
/// - `g1-ultra-tier`      = Google AI Ultra 20x
fn tier_name(lca: &Value) -> (String, Option<String>) {
    let paid = lca.get("paidTier");
    let id = paid
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let display = paid
        .and_then(|t| t.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let lower = id.to_ascii_lowercase();
    if id.is_empty() || lower == "free-tier" || lower.contains("free") {
        ("FREE".to_string(), display)
    } else if lower == "g1-ultra-lite-tier" {
        ("ULTRA 5X".to_string(), Some("Google AI Ultra 5x".to_string()))
    } else if lower == "g1-ultra-tier" {
        ("ULTRA 20X".to_string(), Some("Google AI Ultra 20x".to_string()))
    } else if lower == "g1-pro-tier" {
        ("PRO".to_string(), display)
    } else {
        (lower.trim_end_matches("-tier").to_ascii_uppercase(), display)
    }
}

/// 档位名 → 等效 Pro 额度份数(供客户额度池加权汇总)。
/// 未知档位或无法区分 5x/20x 的裸 `ULTRA` 返回 `None`,不猜测倍率。
pub fn quota_share_for_tier(tier: &str) -> Option<f64> {
    match tier.trim().to_ascii_uppercase().as_str() {
        "PRO" => Some(1.0),
        "ULTRA 5X" => Some(5.0),
        "ULTRA 20X" => Some(20.0),
        _ => None,
    }
}

/// 额度组(池)。Pro 号有三组:`Gemini Models`、`Gemini 4 Argon`(只有周额度、独立计)、
/// `Claude and GPT models`;Ultra 号只有两组,argon 算在 Gemini 组里(2026-11-19 实测)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pool {
    Gemini,
    Argon,
    ClaudeGpt,
    Other,
}

impl Pool {
    /// 组名 → 池。`Gemini 4 Argon` 也含 "gemini",必须先认 argon。
    fn from_display_name(display_name: &str) -> Self {
        let d = display_name.to_ascii_lowercase();
        if d.contains("argon") {
            Self::Argon
        } else if d.contains("gemini") {
            Self::Gemini
        } else if d.contains("claude") || d.contains("gpt") {
            Self::ClaudeGpt
        } else {
            Self::Other
        }
    }

    /// 展示前缀与排序(我们实际在用的 Gemini 组排前面)。
    fn label(self) -> (&'static str, u8) {
        match self {
            Self::Gemini => ("Gemini", 0),
            Self::Argon => ("Argon", 1),
            Self::ClaudeGpt => ("Claude/GPT", 2),
            Self::Other => ("其它", 3),
        }
    }

    /// 本池额度管哪些模型(落库模型名前缀)+ 要排除的前缀。
    /// `argon_separate` = 该号另有独立的 Argon 组(Pro),此时 Gemini 组不含 argon。
    fn model_scope(self, argon_separate: bool) -> (Vec<String>, Vec<String>) {
        const ARGON: &str = "gemini-4-argon";
        let owned = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        match self {
            Self::Gemini if argon_separate => (owned(&["gemini-"]), owned(&[ARGON])),
            Self::Gemini => (owned(&["gemini-"]), Vec::new()),
            Self::Argon => (owned(&[ARGON]), Vec::new()),
            Self::ClaudeGpt => (owned(&["claude-", "gpt-"]), Vec::new()),
            Self::Other => (Vec::new(), Vec::new()),
        }
    }
}

/// 桶窗口 → 展示后缀、组内顺序(5 小时在前、周在后)、窗口长度(秒)。
fn window_label(window: &str) -> (&'static str, u8, Option<i64>) {
    match window {
        "5h" => ("5h", 0, Some(5 * 3600)),
        "weekly" => ("周", 1, Some(7 * 86_400)),
        _ => ("", 2, None),
    }
}

/// 由 `loadCodeAssist` 与 `retrieveUserQuotaSummary` 的原始响应组装额度快照(纯函数,便于测试)。
pub fn build_quota(lca: &Value, summary: &Value) -> AccountQuota {
    let mut rows: Vec<((u8, u8), QuotaWindow)> = Vec::new();
    let groups = summary
        .get("groups")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let pool_of = |g: &Value| Pool::from_display_name(g.get("displayName").and_then(Value::as_str).unwrap_or(""));
    let argon_separate = groups.iter().any(|g| pool_of(g) == Pool::Argon);
    for g in groups {
        let pool = pool_of(g);
        let (glabel, gorder) = pool.label();
        let (model_prefixes, exclude_prefixes) = pool.model_scope(argon_separate);
        for b in g
            .get("buckets")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let raw_window = b.get("window").and_then(Value::as_str).unwrap_or("");
            let (wlabel, worder, window_secs) = window_label(raw_window);
            let wlabel = if wlabel.is_empty() { raw_window } else { wlabel };
            let remaining = b
                .get("remainingFraction")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            let reset_at = b
                .get("resetTime")
                .and_then(Value::as_str)
                .and_then(crate::acp::parse_expiry_to_unix);
            rows.push((
                (gorder, worder),
                QuotaWindow {
                    label: format!("{glabel} {wlabel}"),
                    percent_used: ((1.0 - remaining) * 100.0 * 10.0).round() / 10.0,
                    reset_at,
                    window_secs,
                    model_prefixes: model_prefixes.clone(),
                    exclude_prefixes: exclude_prefixes.clone(),
                    observed_at: None,
                },
            ));
        }
    }
    rows.sort_by_key(|(k, _)| *k);
    let windows: Vec<QuotaWindow> = rows.into_iter().map(|(_, w)| w).collect();
    // 总体用量取 Gemini 组最紧的那个窗口(我们只路由 Gemini;Pro 号独立的 Argon 周额度不算,
    // 它用完只影响 argon);没有 Gemini 组再看全部。
    let gemini_max = windows
        .iter()
        .filter(|w| w.label.starts_with("Gemini"))
        .map(|w| w.percent_used)
        .fold(None, |acc: Option<f64>, x| Some(acc.map_or(x, |a| a.max(x))));
    let max_used = gemini_max.unwrap_or_else(|| {
        windows
            .iter()
            .map(|w| w.percent_used)
            .fold(0.0_f64, f64::max)
    });

    let (tier, display) = tier_name(lca);
    let mut q = AccountQuota::from_used_limit(max_used, 100.0);
    q.windows = windows;
    q.currency = Some(display.unwrap_or_else(|| tier.clone()));
    q.plan_tier = Some(tier);
    q
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 档位取_paid_tier_并按额度组与窗口展开() {
        let lca = json!({
            "currentTier": { "id": "free-tier" },
            "paidTier": { "id": "g1-ultra-tier", "name": "Google AI Ultra" }
        });
        // 线上原文形状(2026-11-15 本机抓包,数值改过)
        let summary = json!({ "groups": [
            { "displayName": "Gemini Models", "buckets": [
                { "bucketId": "gemini-weekly", "window": "weekly", "resetTime": "2026-11-21T16:45:22Z", "remainingFraction": 0.95223373 },
                { "bucketId": "gemini-5h", "window": "5h", "resetTime": "2026-11-15T15:12:08Z", "remainingFraction": 0.4 }
            ]},
            { "displayName": "Claude and GPT models", "buckets": [
                { "bucketId": "3p-weekly", "window": "weekly", "resetTime": "2026-11-22T14:31:06Z", "remainingFraction": 1 },
                { "bucketId": "3p-5h", "window": "5h", "resetTime": "2026-11-15T19:31:06Z", "remainingFraction": 0 }
            ]}
        ]});
        let q = build_quota(&lca, &summary);
        assert_eq!(q.plan_tier.as_deref(), Some("ULTRA 20X"));
        assert_eq!(q.currency.as_deref(), Some("Google AI Ultra 20x"));
        assert_eq!(quota_share_for_tier(q.plan_tier.as_deref().unwrap()), Some(20.0));
        let labels: Vec<&str> = q.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, vec!["Gemini 5h", "Gemini 周", "Claude/GPT 5h", "Claude/GPT 周"]);
        assert_eq!(q.windows[0].percent_used, 60.0);
        assert_eq!(q.windows[1].percent_used, 4.8);
        assert_eq!(q.windows[0].reset_at, crate::acp::parse_expiry_to_unix("2026-11-15T15:12:08Z"));
        // 总体只看 Gemini 组(Claude/GPT 用满不影响)
        assert_eq!(q.percent_used, 60.0);
        // Ultra:argon 在 Gemini 组里,Gemini 组不排除任何前缀。
        assert_eq!(q.windows[0].window_secs, Some(5 * 3600));
        assert_eq!(q.windows[1].window_secs, Some(7 * 86_400));
        assert_eq!(q.windows[0].model_prefixes, vec!["gemini-".to_string()]);
        assert!(q.windows[0].exclude_prefixes.is_empty());
        assert_eq!(q.windows[2].model_prefixes, vec!["claude-".to_string(), "gpt-".to_string()]);
    }

    /// 网关直连查额度用的 UA 必须与 agy-wire 发往谷歌的 UA 逐字一致(升级 agy 时两边一起改)。
    #[test]
    fn ua_与_agy_wire_一致() {
        let go = include_str!("../../../sidecars/agy-wire/internal/transport/transport.go");
        assert!(
            go.contains(&format!("const UserAgent = \"{USER_AGENT}\"")),
            "quota.rs 的 USER_AGENT 与 agy-wire transport.UserAgent 不一致"
        );
        assert!(USER_AGENT.contains("antigravity/cli/1.6.0 ") && USER_AGENT.contains("cl=1046865824;") && USER_AGENT.contains("host_path=acp-client/1.0.0"));
    }

    #[test]
    fn pro_号的_argon_独立周额度单列且不和_gemini_重名() {
        let lca = json!({ "paidTier": { "id": "g1-pro-tier", "name": "Google AI Pro" } });
        let summary = json!({ "groups": [
            { "displayName": "Gemini Models", "buckets": [
                { "window": "weekly", "resetTime": "2026-11-21T16:45:22Z", "remainingFraction": 0.9 },
                { "window": "5h", "resetTime": "2026-11-15T15:12:08Z", "remainingFraction": 0.7 }
            ]},
            { "displayName": "Gemini 4 Argon", "buckets": [
                { "window": "weekly", "resetTime": "2026-11-22T10:00:00Z", "remainingFraction": 0 }
            ]},
            { "displayName": "Claude and GPT models", "buckets": [
                { "window": "5h", "resetTime": "2026-11-15T19:31:06Z", "remainingFraction": 1 }
            ]}
        ]});
        let q = build_quota(&lca, &summary);
        let labels: Vec<&str> = q.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, vec!["Gemini 5h", "Gemini 周", "Argon 周", "Claude/GPT 5h"]);
        let gemini_week = &q.windows[1];
        assert_eq!(gemini_week.model_prefixes, vec!["gemini-".to_string()]);
        assert_eq!(gemini_week.exclude_prefixes, vec!["gemini-4-argon".to_string()]);
        let argon = &q.windows[2];
        assert_eq!(argon.model_prefixes, vec!["gemini-4-argon".to_string()]);
        assert_eq!(argon.window_secs, Some(7 * 86_400));
        assert_eq!(argon.percent_used, 100.0);
        // Argon 用满不拉高总体(总体只看 Gemini 组最紧的 5h=30%)。
        assert_eq!(q.percent_used, 30.0);
    }

    #[test]
    fn 没有_paid_tier_判为_free_pro_档识别() {
        let free = build_quota(&json!({ "currentTier": { "id": "free-tier" } }), &json!({}));
        assert_eq!(free.plan_tier.as_deref(), Some("FREE"));
        assert!(free.windows.is_empty());
        let pro = build_quota(
            &json!({ "paidTier": { "id": "g1-pro-tier", "name": "Google AI Pro" } }),
            &json!({}),
        );
        assert_eq!(pro.plan_tier.as_deref(), Some("PRO"));
        assert_eq!(quota_share_for_tier("PRO"), Some(1.0));
        assert_eq!(quota_share_for_tier("FREE"), None);
    }

    #[test]
    fn ultra_5x_与_20x_按_paid_tier_id_精确区分_未知_ultra_不猜_20x() {
        let u5 = build_quota(
            &json!({ "paidTier": { "id": "g1-ultra-lite-tier", "name": "Google AI Ultra" } }),
            &json!({}),
        );
        assert_eq!(u5.plan_tier.as_deref(), Some("ULTRA 5X"));
        assert_eq!(u5.currency.as_deref(), Some("Google AI Ultra 5x"));
        assert_eq!(quota_share_for_tier(u5.plan_tier.as_deref().unwrap()), Some(5.0));

        let u20 = build_quota(
            &json!({ "paidTier": { "id": "g1-ultra-tier", "name": "Google AI Ultra" } }),
            &json!({}),
        );
        assert_eq!(u20.plan_tier.as_deref(), Some("ULTRA 20X"));
        assert_eq!(u20.currency.as_deref(), Some("Google AI Ultra 20x"));
        assert_eq!(quota_share_for_tier(u20.plan_tier.as_deref().unwrap()), Some(20.0));

        let unknown_ultra = build_quota(
            &json!({ "paidTier": { "id": "g1-ultra-max-tier", "name": "Google AI Ultra" } }),
            &json!({}),
        );
        assert_eq!(unknown_ultra.plan_tier.as_deref(), Some("G1-ULTRA-MAX"));
        assert_eq!(quota_share_for_tier(unknown_ultra.plan_tier.as_deref().unwrap()), None);

        let unknown_elite = build_quota(
            &json!({ "paidTier": { "id": "g1-ultra-elite-tier", "name": "Google AI Ultra" } }),
            &json!({}),
        );
        assert_eq!(unknown_elite.plan_tier.as_deref(), Some("G1-ULTRA-ELITE"));
        assert_eq!(quota_share_for_tier(unknown_elite.plan_tier.as_deref().unwrap()), None);

        let unknown_pro = build_quota(
            &json!({ "paidTier": { "id": "g1-pro-max-tier", "name": "Google AI Pro Max" } }),
            &json!({}),
        );
        assert_eq!(unknown_pro.plan_tier.as_deref(), Some("G1-PRO-MAX"));
        assert_eq!(quota_share_for_tier(unknown_pro.plan_tier.as_deref().unwrap()), None);

        assert_eq!(quota_share_for_tier("ULTRA"), None);
    }
}
