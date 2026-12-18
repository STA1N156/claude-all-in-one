//! admin 用量统计端点(看板数据源,支持时间窗 + 按 key 筛选)。
//!
//! 三个维度,共用筛选:
//! - `GET /usage/summary`   总览卡
//! - `GET /usage/by-model`  按模型表
//! - `GET /usage/by-key`    按客户 apikey 表(按 apikey 统计)
//! - `GET /usage/by-account` 按上游账号表(每个号消耗的积分;`ids=a,b` 只算这几个号)
//! - `POST /usage/window-cost` 额度窗口按 API 标准价折算(账号页:每个号每个额度窗口
//!   从窗口起点到现在花了多少;窗口长度和所管模型由 provider 在额度快照里声明)
//!
//! 时间筛选(优先级):`from`/`to`(Unix 秒,自定义区间)> `all=true`(全部)>
//! `days`(默认 30,钳 [0,3650])。`key` = 只看该客户(空串=只看未归属桶)。

use axum::extract::{Query, State};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use gw_core::store::{UsageFilter, UsageSummary};
use serde::{Deserialize, Serialize};

use super::{internal_error, run_blocking, AdminState};

/// Codex(GPT)模型单价:管理台热设置 `codex_prices`(模型名 → 输入/缓存输入/输出 USD/1M)。
type CodexPrices = std::collections::BTreeMap<String, gw_core::config::CodexPriceSpec>;

fn codex_prices(st: &AdminState) -> CodexPrices {
    super::settings::read_overlay(st)
        .ok()
        .and_then(|overlay| overlay.codex_prices)
        .unwrap_or_default()
}

/// 总览 + 双口径成本。成本按**模型分别计价后求和**(不同模型不同价,不能混算),
/// 故 summary 内部也拉 by_model。token/请求总数仍来自 usage_summary(同筛选,口径一致)。
#[derive(Serialize)]
struct SummaryResp {
    #[serde(flatten)]
    base: UsageSummary,
    cost_billed_usd: f64,
    cost_real_usd: f64,
    billed_input_tokens: u64,
    real_input_tokens: u64,
    anthropic_requests: u64,
    /// 命中无法计价模型的请求数(>0 表示成本被低估,前端可提示)。
    unpriced_requests: u64,
}

#[derive(Debug, Deserialize)]
pub struct RangeQuery {
    #[serde(default)]
    days: Option<i64>,
    #[serde(default)]
    all: Option<bool>,
    /// 自定义区间起点(Unix 秒,含);前端日期选择器换算后传入。
    #[serde(default)]
    from: Option<i64>,
    /// 自定义区间终点(Unix 秒,不含)。
    #[serde(default)]
    to: Option<i64>,
    /// 只看某客户 key(空串=只看未归属桶;缺省=不限)。
    #[serde(default)]
    key: Option<String>,
    /// 仅 `/usage/by-account` 使用:逗号分隔的账号 id,只算这几个号(账号页对账,
    /// 一页几十个号;上限 [`MAX_ACCOUNT_IDS`])。缺省 = 不限。
    #[serde(default)]
    ids: Option<String>,
}

/// `ids` 参数的个数上限(账号页每页最多 100 行,留余量;防误传整库 id 拖慢统计连接)。
const MAX_ACCOUNT_IDS: usize = 200;

/// 解析 `ids`:去空白、去空项。超过上限 → Err(前端只会按页传,超限是调用方错)。
fn parse_account_ids(raw: Option<&str>) -> Result<Option<Vec<String>>, String> {
    let Some(raw) = raw else { return Ok(None) };
    let ids: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if ids.len() > MAX_ACCOUNT_IDS {
        return Err(format!("ids 最多 {MAX_ACCOUNT_IDS} 个,收到 {}", ids.len()));
    }
    Ok(Some(ids))
}

impl RangeQuery {
    fn to_filter(&self) -> UsageFilter {
        let (since, until) = if self.from.is_some() || self.to.is_some() {
            (self.from, self.to) // 自定义区间优先。
        } else if self.all.unwrap_or(false) {
            (None, None)
        } else {
            let days = self.days.unwrap_or(30).clamp(0, 3650);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            (Some(now.saturating_sub(days.saturating_mul(86_400))), None)
        };
        UsageFilter {
            since_unix: since,
            until_unix: until,
            client_key_id: self.key.clone(),
        }
    }
}

pub fn router() -> Router<AdminState> {
    Router::new()
        .route("/usage/summary", get(summary))
        .route("/usage/by-model", get(by_model))
        .route("/usage/by-key", get(by_key))
        .route("/usage/by-account", get(by_account))
        .route("/usage/window-cost", post(window_cost))
}

async fn summary(State(st): State<AdminState>, Query(q): Query<RangeQuery>) -> axum::response::Response {
    let filter = q.to_filter();
    let res = run_blocking(move || {
        let base = st.store.usage_summary(&filter)?;
        let models = st.store.usage_by_model_with_prices(&filter, None, &codex_prices(&st))?;
        Ok((base, models))
    })
    .await;
    let (base, models) = match res {
        Ok(v) => v,
        Err(e) => return internal_error(e),
    };
    let (mut cost_billed_usd, mut cost_real_usd, mut unpriced_requests) = (0.0, 0.0, 0u64);
    let (mut billed_input_tokens, mut real_input_tokens, mut anthropic_requests) = (0, 0, 0);
    for m in &models {
        cost_billed_usd += m.cost_billed_usd;
        cost_real_usd += m.cost_real_usd;
        billed_input_tokens += m.billed_input_tokens;
        real_input_tokens += m.real_input_tokens;
        anthropic_requests += m.anthropic_requests;
        unpriced_requests += m.unpriced_requests;
    }
    Json(SummaryResp {
        base,
        cost_billed_usd,
        cost_real_usd,
        billed_input_tokens,
        real_input_tokens,
        anthropic_requests,
        unpriced_requests,
    })
    .into_response()
}

async fn by_model(State(st): State<AdminState>, Query(q): Query<RangeQuery>) -> axum::response::Response {
    let filter = q.to_filter();
    match run_blocking(move || st.store.usage_by_model_with_prices(&filter, None, &codex_prices(&st))).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => internal_error(e),
    }
}

async fn by_key(State(st): State<AdminState>, Query(q): Query<RangeQuery>) -> axum::response::Response {
    let filter = q.to_filter();
    match run_blocking(move || st.store.usage_by_key(&filter)).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => internal_error(e),
    }
}

async fn by_account(State(st): State<AdminState>, Query(q): Query<RangeQuery>) -> axum::response::Response {
    let ids = match parse_account_ids(q.ids.as_deref()) {
        Ok(ids) => ids,
        Err(msg) => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"type": "error", "error": {"message": msg}})),
            )
                .into_response()
        }
    };
    let filter = q.to_filter();
    match run_blocking(move || st.store.usage_by_account(&filter, ids.as_deref())).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => internal_error(e),
    }
}

// ───────── 额度窗口按 API 标准价折算 ─────────

/// 一次最多折算多少个窗口(账号页一页 ≤100 号 × 每号 ≤5 窗口(Pro:Gemini 5h/周、Argon 周、
/// Claude/GPT 5h/周),只发有窗口的号;前端按 ≤500 分片,留余量防误传)。
const MAX_WINDOW_ITEMS: usize = 600;
/// 窗口起点最早可回溯多久(支持 7 天周窗与 3P 30 天滚动月额度池;防止误传 0 扫全表)。
const MAX_WINDOW_LOOKBACK_SECS: i64 = 31 * 86_400;
/// 允许前后端存在少量时钟偏差或请求在途跨秒的宽限窗（秒）；落入宽限内的 `since` 自动钳至 31 天边界。
const WINDOW_LOOKBACK_CLOCK_SKEW_SECS: i64 = 120;

/// 一个待折算的额度窗口。`include` 为空 = 该号所有模型;`exclude` 在 `include` 之后再剔除。
#[derive(Debug, Clone, Deserialize)]
pub struct WindowCostItem {
    account_id: String,
    /// Claude 额度窗口标签，用于应用已确认的重置卡边界；不参与实际计费。
    #[serde(default)]
    window_label: Option<String>,
    /// 可选通道过滤（例如 `"google-plan"` 用于统计宿主 AGY 账号上 3P 通道的 30 天等效 API 额度）。
    #[serde(default)]
    lane: Option<String>,
    /// 窗口起点(unix 秒,含)。
    since: i64,
    /// 窗口终点(unix 秒,不含);缺省 = 现在。
    #[serde(default)]
    until: Option<i64>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    /// 是否同时返回窗口内各模型明细（用于 3P 30 天额度分 Hydrogen/Neon 与 Carbon 展示）。
    #[serde(default)]
    include_models: bool,
}

/// 窗口内单个模型的折算明细。
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
struct WindowModelCost {
    model: String,
    requests: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    real_cache_read_tokens: u64,
    cost_real_usd: f64,
    cost_billed_usd: f64,
    unpriced_requests: u64,
}

/// 一个窗口的折算结果(与请求同序返回)。
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
struct WindowCost {
    requests: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    real_cache_read_tokens: u64,
    /// 真实口径:缓存命中按上游自报的数算(主显示)。
    cost_real_usd: f64,
    /// 计费口径:缓存命中按对客户计费的数算(含缓存模拟)。
    cost_billed_usd: f64,
    /// 落在无价目模型上的请求数(>0 表示金额偏低)。
    unpriced_requests: u64,
    reset_adjusted: bool,
    reset_estimated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    models: Vec<WindowModelCost>,
}

/// 模型是否归这个窗口管:命中任一 include 前缀(空 = 全部)且不命中任何 exclude 前缀。
fn model_in_scope(model: &str, include: &[String], exclude: &[String]) -> bool {
    // 客户端偶尔带 Gemini API 风格的 `models/` 前缀,落库是原样的,比前缀前先去掉。
    let lower = model.to_ascii_lowercase();
    let m = lower.strip_prefix("models/").unwrap_or(&lower);
    let hit = |p: &String| m.starts_with(&p.to_ascii_lowercase());
    (include.is_empty() || include.iter().any(hit)) && !exclude.iter().any(hit)
}

/// 校验并补全一批窗口请求;返回规范化后的 `(item, until)`。
fn validate_window_items(items: Vec<WindowCostItem>, now: i64) -> Result<Vec<(WindowCostItem, i64)>, String> {
    if items.len() > MAX_WINDOW_ITEMS {
        return Err(format!(
            "一次最多 {MAX_WINDOW_ITEMS} 个窗口,收到 {}(请按每批 ≤{MAX_WINDOW_ITEMS} 分片请求)",
            items.len()
        ));
    }
    let earliest = now.saturating_sub(MAX_WINDOW_LOOKBACK_SECS);
    let skew_floor = earliest.saturating_sub(WINDOW_LOOKBACK_CLOCK_SKEW_SECS);
    items
        .into_iter()
        .map(|mut it| {
            if it.account_id.trim().is_empty() {
                return Err("account_id 不能为空".to_string());
            }
            if it.since < skew_floor {
                return Err(format!(
                    "{} 的窗口起点早于 31 天前,不支持(请刷新页面重新计算窗口起点)",
                    it.account_id
                ));
            }
            if it.since < earliest {
                it.since = earliest;
            }
            let until = it.until.unwrap_or(now).min(now);
            Ok((it, until))
        })
        .collect()
}

/// 折算一个窗口:在调价点切段,每段用该段起点时刻的官方价。
fn compute_window_cost(
    store: &gw_store::SqliteStore,
    item: &WindowCostItem,
    until: i64,
    prices: &CodexPrices,
) -> anyhow::Result<WindowCost> {
    let mut out = WindowCost::default();
    let filter = UsageFilter { since_unix: Some(item.since), until_unix: Some(until), client_key_id: None };
    let (rows, adjustment) = store.usage_by_model_for_quota_window_with_lane(
        &filter, &item.account_id, item.window_label.as_deref(), item.lane.as_deref(), prices)?;
    out.reset_adjusted = adjustment.applied;
    out.reset_estimated = adjustment.approximate;
    for row in rows {
        if !model_in_scope(&row.model, &item.include, &item.exclude) {
            continue;
        }
        out.requests += row.requests;
        out.input_tokens += row.input_tokens;
        out.output_tokens += row.output_tokens;
        out.cache_read_tokens += row.cache_read_tokens;
        out.real_cache_read_tokens += row.real_cache_read_tokens;
        out.cost_billed_usd += row.cost_billed_usd;
        out.cost_real_usd += row.cost_real_usd;
        out.unpriced_requests += row.unpriced_requests;
        if item.include_models {
            out.models.push(WindowModelCost {
                model: row.model,
                requests: row.requests,
                input_tokens: row.input_tokens,
                output_tokens: row.output_tokens,
                cache_read_tokens: row.cache_read_tokens,
                real_cache_read_tokens: row.real_cache_read_tokens,
                cost_real_usd: row.cost_real_usd,
                cost_billed_usd: row.cost_billed_usd,
                unpriced_requests: row.unpriced_requests,
            });
        }
    }
    Ok(out)
}

async fn window_cost(
    State(st): State<AdminState>,
    Json(items): Json<Vec<WindowCostItem>>,
) -> axum::response::Response {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let items = match validate_window_items(items, now) {
        Ok(items) => items,
        Err(msg) => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"type": "error", "error": {"message": msg}})),
            )
                .into_response()
        }
    };
    match run_blocking(move || {
        let prices = codex_prices(&st);
        items.iter().map(|(item, until)| compute_window_cost(&st.store, item, *until, &prices))
            .collect::<anyhow::Result<Vec<_>>>()
    }).await {
        Ok(out) => Json(out).into_response(),
        Err(e) => internal_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use axum::{body::Body, http::Request};
    use gw_core::store::{UsageRecord, UsageSink};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[tokio::test]
    async fn dario_summary_and_model_api_share_anthropic_cost_and_tokens() {
        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_account("dario", "DARIO", "claude-dario", 2, "{}").unwrap();
        store.record(UsageRecord { client_key_id: "demo".into(), end_user: String::new(), lane: String::new(), account_id: "dario".into(),
            model: "claude-opus-5-5".into(), service_tier: String::new(), input_tokens: 2, output_tokens: 100,
            cache_read_tokens: 100_000, cache_creation_tokens: 10_000,
            real_cache_read_tokens: 0, metering_credit: 0.0, success: true }).await.unwrap();
        let state = AdminState::new(Arc::new("test-admin".into()), store, vec![], Default::default());
        let app = super::super::admin_api_router(state);
        let mut responses = Vec::new();
        for path in ["/usage/summary?all=true&key=demo", "/usage/by-model?all=true&key=demo"] {
            let response = app.clone().oneshot(Request::builder().uri(path).header("x-api-key", "test-admin").body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            responses.push(serde_json::from_slice::<serde_json::Value>(&body).unwrap());
        }
        let summary = &responses[0];
        let model = &responses[1][0];
        for row in [summary, model] {
            assert_eq!(row["billed_input_tokens"], 2);
            assert_eq!(row["real_input_tokens"], 2);
            assert_eq!(row["real_cache_read_tokens"], 100_000);
            assert_eq!(row["anthropic_requests"], 1);
            assert!((row["cost_billed_usd"].as_f64().unwrap() - 0.072008).abs() < 1e-9);
            assert_eq!(row["cost_billed_usd"], row["cost_real_usd"]);
        }
    }

    #[test]
    fn range_query_preserves_key_and_exclusive_end() {
        let query = RangeQuery { days: Some(7), all: Some(true), from: Some(100), to: Some(200), key: Some("demo".into()), ids: None };
        let filter = query.to_filter();
        assert_eq!(filter.since_unix, Some(100));
        assert_eq!(filter.until_unix, Some(200));
        assert_eq!(filter.client_key_id.as_deref(), Some("demo"));
    }

    #[test]
    fn parse_account_ids_trims_and_caps() {
        assert_eq!(parse_account_ids(None), Ok(None));
        assert_eq!(
            parse_account_ids(Some(" a , ,b,")),
            Ok(Some(vec!["a".to_string(), "b".to_string()]))
        );
        assert_eq!(parse_account_ids(Some("")), Ok(Some(vec![])), "空串 = 空集合,不是不限");
        let too_many = vec!["x"; MAX_ACCOUNT_IDS + 1].join(",");
        assert!(parse_account_ids(Some(&too_many)).is_err());
    }

    #[test]
    fn all_time_query_has_no_time_bounds() {
        let query = RangeQuery { days: None, all: Some(true), from: None, to: None, key: None, ids: None };
        let filter = query.to_filter();
        assert_eq!(filter.since_unix, None);
        assert_eq!(filter.until_unix, None);
    }

    #[test]
    fn window_scope_include_exclude() {
        let inc = vec!["gemini-".to_string()];
        let exc = vec!["gemini-4-argon".to_string()];
        assert!(model_in_scope("gemini-4-neon-high", &inc, &exc));
        assert!(!model_in_scope("gemini-4-argon", &inc, &exc), "Pro 号 Gemini 池不含独立额度的 argon");
        assert!(!model_in_scope("claude-opus-5-5", &inc, &exc));
        assert!(model_in_scope("anything", &[], &[]), "include 空 = 全部");
        assert!(model_in_scope("Gemini-4-Argon", &exc, &[]), "大小写不敏感");
    }

    #[test]
    fn price_segments_split_at_change_points() {
        use gw_core::pricing::{price_segments, GEMINI_38_FLASH_PROMO_END as F, GEMINI_4_PROMO_END as P};
        assert_eq!(price_segments(0, 100), vec![(0, 100)]);
        assert!(price_segments(100, 100).is_empty());
        assert_eq!(price_segments(P - 10, P + 10), vec![(P - 10, P), (P, P + 10)]);
        assert_eq!(price_segments(P - 1, i64::MAX), vec![(P - 1, P), (P, F), (F, i64::MAX)]);
    }

    #[test]
    fn window_scope_strips_models_prefix() {
        let inc = vec!["gemini-".to_string()];
        assert!(model_in_scope("models/gemini-4-neon", &inc, &[]));
    }

    #[tokio::test]
    async fn priced_models_merges_and_prices_like_before() {
        let store = gw_store::SqliteStore::open_in_memory().unwrap();
        seed(&store, "a", "gemini-4-hydrogen", 1_000_000, 800_000, 100_000).await;
        seed(&store, "b", "gemini-4-hydrogen", 1_000_000, 800_000, 100_000).await;
        seed(&store, "a", "mystery-model", 10, 0, 0).await;
        let rows = store.usage_by_model(&UsageFilter::default()).unwrap();
        assert_eq!(rows[0].model, "gemini-4-hydrogen");
        assert_eq!(rows[0].requests, 2);
        assert!((rows[0].cost_real_usd - 2.22).abs() < 1e-9, "got {}", rows[0].cost_real_usd);
        assert!(rows[0].priced);
        assert!(!rows[1].priced);
    }

    #[test]
    fn window_items_are_validated() {
        let now = 2_000_000_000;
        let item = |acct: &str, since: i64| WindowCostItem {
            account_id: acct.into(),
            window_label: None,
            lane: None,
            since,
            until: None,
            include: vec![],
            exclude: vec![],
            include_models: false,
        };
        let ok = validate_window_items(vec![item("a", now - 30 * 86_400)], now).unwrap();
        assert_eq!(ok[0].1, now, "until 缺省 = 现在");
        // 轻微时钟偏差（≤120s 越过 31 天线）自动钳制到 31 天边界而非误报 400
        let skewed = validate_window_items(
            vec![item("a", now - MAX_WINDOW_LOOKBACK_SECS - 45)],
            now,
        )
        .unwrap();
        assert_eq!(skewed[0].0.since, now - MAX_WINDOW_LOOKBACK_SECS);
        // 明显超过 31 天 + 宽限窗 → 清晰 400 错误
        let err_old = validate_window_items(
            vec![item("a", now - MAX_WINDOW_LOOKBACK_SECS - WINDOW_LOOKBACK_CLOCK_SKEW_SECS - 1)],
            now,
        )
        .unwrap_err();
        assert!(err_old.contains("31 天"));
        assert!(validate_window_items(vec![item(" ", now - 3600)], now).is_err());
        assert!(validate_window_items(vec![item("a", 0)], now).is_err(), "起点太早");
        let many = (0..=MAX_WINDOW_ITEMS).map(|_| item("a", now - 1)).collect();
        let err_many = validate_window_items(many, now).unwrap_err();
        assert!(err_many.contains("分片"));
    }

    async fn seed(store: &gw_store::SqliteStore, acct: &str, model: &str, input: u64, real_cr: u64, output: u64) {
        use gw_core::store::UsageSink;
        store
            .record(gw_core::store::UsageRecord {
                client_key_id: "k".into(),
                end_user: String::new(),
                lane: String::new(),
                account_id: acct.into(),
                model: model.into(),
                service_tier: String::new(),
                input_tokens: input,
                output_tokens: output,
                cache_read_tokens: real_cr,
                cache_creation_tokens: 0,
                real_cache_read_tokens: real_cr,
                metering_credit: 0.0,
                success: true,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn window_cost_sums_scoped_models_at_official_price() {
        let store = gw_store::SqliteStore::open_in_memory().unwrap();
        // hydrogen:1M 总输入里 0.8M 命中,0.1M 输出 → 0.2M*1.5 + 0.8M*0.075 + 0.1M*7.5 = 0.3+0.06+0.75 = 1.11
        seed(&store, "agy-a", "gemini-4-hydrogen", 1_000_000, 800_000, 100_000).await;
        // argon 被排除;别的号不算;无价目模型计 unpriced。
        seed(&store, "agy-a", "gemini-4-argon", 1_000_000, 0, 0).await;
        seed(&store, "agy-b", "gemini-4-hydrogen", 1_000_000, 0, 0).await;
        seed(&store, "agy-a", "gemini-9-mystery", 10, 0, 0).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let item = WindowCostItem {
            account_id: "agy-a".into(),
            window_label: None,
            lane: None,
            since: now - 3600,
            until: Some(now + 10),
            include: vec!["gemini-".into()],
            exclude: vec!["gemini-4-argon".into()],
            include_models: false,
        };
        let c = compute_window_cost(&store, &item, now + 10, &CodexPrices::default()).unwrap();
        assert_eq!(c.requests, 2);
        assert_eq!(c.unpriced_requests, 1);
        // 价格按记录时刻(现在)取;现在早于 12-01,hydrogen 不调价,结果固定。
        assert!((c.cost_real_usd - 1.11).abs() < 1e-9, "got {}", c.cost_real_usd);
        assert!((c.cost_billed_usd - 1.11).abs() < 1e-9);
    }

    /// OpenAI 长上下文:单条输入 >272K 的请求整条按长上下文档算,≤272K 的照常;只按单条判,不按合计判。
    #[tokio::test]
    async fn window_cost_prices_codex_long_context_per_request() {
        let store = gw_store::SqliteStore::open_in_memory().unwrap();
        store.create_account("codex-a", "CODEX", "codex", 2, "{}").unwrap();
        // 两条普通(各 200K,合计 400K 也不算长上下文)+ 一条长上下文(300K)。
        seed(&store, "codex-a", "gpt-test", 200_000, 0, 1_000).await;
        seed(&store, "codex-a", "gpt-test", 200_000, 0, 1_000).await;
        seed(&store, "codex-a", "gpt-test", 300_000, 100_000, 1_000).await;
        let prices: CodexPrices = [(
            "gpt-test".to_owned(),
            gw_core::config::CodexPriceSpec {
                input: 2.0,
                cached_input: 0.1,
                output: 10.0,
                long_context: Some(gw_core::config::CodexPriceTier { input: 4.0, cached_input: 0.2, output: 15.0 }),
                ..Default::default()
            },
        )]
        .into();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let item = WindowCostItem {
            account_id: "codex-a".into(),
            window_label: None,
            lane: None,
            since: now - 3600,
            until: Some(now + 10),
            include: vec!["gpt-".into()],
            exclude: vec![],
            include_models: false,
        };
        let c = compute_window_cost(&store, &item, now + 10, &prices).unwrap();
        // 普通:400K*2 + 2K*10 = 820_000;长:200K*4 + 100K*0.2 + 1K*15 = 835_000;合计 /1e6。
        let want = (820_000.0 + 835_000.0) / 1_000_000.0;
        assert_eq!(c.requests, 3);
        assert!((c.cost_real_usd - want).abs() < 1e-9, "got {}", c.cost_real_usd);
        assert_eq!(c.cost_real_usd, c.cost_billed_usd);
        let rows = store.usage_by_model_with_prices(&UsageFilter::default(), None, &prices).unwrap();
        assert_eq!(rows[0].cost_real_usd, c.cost_real_usd);
        assert_eq!(rows[0].unpriced_requests, 0);
        assert_eq!(store.usage_by_model(&UsageFilter::default()).unwrap()[0].unpriced_requests, 3);
    }

    #[tokio::test]
    async fn window_cost_empty_when_until_not_after_since() {
        let store = gw_store::SqliteStore::open_in_memory().unwrap();
        seed(&store, "agy-a", "gemini-4-hydrogen", 1000, 0, 10).await;
        let item = WindowCostItem {
            account_id: "agy-a".into(),
            window_label: None,
            lane: None,
            since: 100,
            until: Some(100),
            include: vec![],
            exclude: vec![],
            include_models: false,
        };
        assert_eq!(compute_window_cost(&store, &item, 100, &CodexPrices::default()).unwrap(), WindowCost::default());
    }

    #[tokio::test]
    async fn window_cost_lane_google_plan_isolates_3p_30d_quota_from_agy() {
        let store = Arc::new(gw_store::SqliteStore::open_in_memory().unwrap());
        store.create_account("agy-hybrid", "AGY", "agy", 1, "{}").unwrap();
        // AGY 通道流量（gemini-4-neon: $3/$15/$0.15）
        store
            .record(UsageRecord {
                client_key_id: "k".into(),
                end_user: String::new(),
                lane: "agy".into(),
                account_id: "agy-hybrid".into(),
                model: "gemini-4-neon".into(),
                service_tier: String::new(),
                input_tokens: 1_000_000,
                output_tokens: 100_000,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
                success: true,
            })
            .await
            .unwrap();
        // 3P (google-plan) 通道流量：
        // - gemini-4-hydrogen-medium: 1M 总输入含 800K 缓存命中 + 100K 输出 = $1.11
        // - gemini-4-carbon-high: 500K 未缓存输入 + 100K 输出（12/1 后 $4/$20 = $2 + $2 = $4.00）
        store
            .record(UsageRecord {
                client_key_id: "k".into(),
                end_user: String::new(),
                lane: "google-plan".into(),
                account_id: "agy-hybrid".into(),
                model: "gemini-4-hydrogen-medium".into(),
                service_tier: String::new(),
                input_tokens: 1_000_000,
                output_tokens: 100_000,
                cache_read_tokens: 800_000,
                cache_creation_tokens: 0,
                real_cache_read_tokens: 800_000,
                metering_credit: 0.0,
                success: true,
            })
            .await
            .unwrap();
        store
            .record(UsageRecord {
                client_key_id: "k".into(),
                end_user: String::new(),
                lane: "google-plan".into(),
                account_id: "agy-hybrid".into(),
                model: "gemini-4-carbon-high".into(),
                service_tier: String::new(),
                input_tokens: 500_000,
                output_tokens: 100_000,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                real_cache_read_tokens: 0,
                metering_credit: 0.0,
                success: true,
            })
            .await
            .unwrap();

        let state = AdminState::new(Arc::new("test-admin".into()), store, vec![], Default::default());
        let app = super::super::admin_api_router(state);
        // `window_cost` 默认 `until = now`（开区间 `created_at < until`），等跨秒确保刚写入的记录落入窗口内。
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let payload = serde_json::json!([
            { "account_id": "agy-hybrid", "since": now - 30 * 86_400, "include": [], "exclude": [] },
            { "account_id": "agy-hybrid", "lane": "google-plan", "since": now - 30 * 86_400, "include": [], "exclude": [], "include_models": true }
        ]);
        let req = Request::builder()
            .method("POST")
            .uri("/usage/window-cost")
            .header("authorization", "Bearer test-admin")
            .header("content-type", "application/json")
            .body(Body::from(payload.to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let out: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(out.len(), 2);
        // 第 1 项未传 lane：AGY 账号仍排除 google-plan，仅计 AGY ($3 + $1.5 = $4.5)，且不返回 models 字段
        assert_eq!(out[0]["requests"], 1);
        assert!((out[0]["cost_real_usd"].as_f64().unwrap() - 4.5).abs() < 1e-9);
        assert!(out[0].get("models").is_none());
        // 第 2 项传 lane = "google-plan" + include_models = true：汇总 3P 通道 ($1.11 + $4.00 = $5.11) 并返回按模型明细
        assert_eq!(out[1]["requests"], 2);
        assert!((out[1]["cost_real_usd"].as_f64().unwrap() - 5.11).abs() < 1e-9);
        let models = out[1]["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        let hydrogen = models.iter().find(|m| m["model"] == "gemini-4-hydrogen-medium").unwrap();
        let carbon = models.iter().find(|m| m["model"] == "gemini-4-carbon-high").unwrap();
        assert!((hydrogen["cost_real_usd"].as_f64().unwrap() - 1.11).abs() < 1e-9);
        assert!((carbon["cost_real_usd"].as_f64().unwrap() - 4.0).abs() < 1e-9);
    }
}
