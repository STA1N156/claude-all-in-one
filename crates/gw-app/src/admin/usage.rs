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
use gw_core::pricing::{price_at, price_change_points, ModelPrice};
use gw_core::store::{UsageByModel, UsageFilter, UsageSummary};
use serde::{Deserialize, Serialize};

use super::{internal_error, AdminState};

/// Codex(GPT)模型单价:管理台热设置 `codex_prices`(模型名 → 输入/缓存输入/输出 USD/1M)。
type CodexPrices = std::collections::BTreeMap<String, gw_core::config::CodexPriceSpec>;

fn looks_like_codex_model(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.starts_with("gpt-") || model.starts_with("codex")
}

fn warn_codex_unpriced_once(model: &str, tokens: u64) {
    static WARNED: std::sync::OnceLock<parking_lot::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    if tokens == 0 {
        return;
    }
    let warned = WARNED.get_or_init(|| parking_lot::Mutex::new(std::collections::HashSet::new()));
    if warned.lock().insert(model.to_owned()) {
        tracing::warn!(model, "Codex 模型未配置 codex_prices，成本按 0 计入");
    }
}

fn codex_prices(st: &AdminState) -> CodexPrices {
    super::settings::read_overlay(st)
        .ok()
        .and_then(|overlay| overlay.codex_prices)
        .unwrap_or_default()
}

/// OpenAI 长上下文档的门槛:单次请求输入**超过** 272K token,整条请求按长上下文价计。
/// 官方原文:"Short context: ≤272K input tokens. Long context: >272K input tokens."
const OPENAI_LONG_CONTEXT_INPUT_ABOVE: u64 = 272_000;

/// Codex 模型按热配置单价算(两口径相同:OpenAI 只报一种缓存命中数)。
/// `long_context` = 这些请求的单条输入都超过 272K;该模型配了长上下文档时按那一档算。
fn codex_cost(row: &UsageByModel, price: &gw_core::config::CodexPriceSpec, long_context: bool) -> (f64, f64) {
    let (input, cached_input, output) = match (&price.long_context, long_context) {
        (Some(long), true) => (long.input, long.cached_input, long.output),
        _ => (price.input, price.cached_input, price.output),
    };
    let uncached = row.input_tokens.saturating_sub(row.cache_read_tokens) as f64;
    let cached = row.cache_read_tokens as f64;
    let cost = (uncached * input + cached * cached_input + row.output_tokens as f64 * output) / 1_000_000.0;
    (cost, cost)
}

/// 本行在 `at` 时刻有没有价目:Codex 模型看 `codex_prices`,其余看官方价表。
fn model_priced_at(row: &UsageByModel, at: i64, prices: &CodexPrices) -> bool {
    prices.contains_key(&row.model) || (!looks_like_codex_model(&row.model) && price_at(&row.model, at).is_some())
}

/// 单模型行按 `at` 时刻官方价算的双口径 USD 成本(计费 = 上报 cache_read,真实 = 上游自报 real_cache_read)。
/// 未识别模型(无价)→ (0, 0)。
///
/// ⚠️ caio 的 `input_tokens` 存的是**总上下文**(含 cache_read 子集,见 chat.rs 收尾
/// "库里记总量"),不是 Anthropic 口径的"未命中输入"。故按标准价折算前必须**扣掉缓存命中
/// 部分**得到全价输入(`uncached = input - cache_read`),再单独按命中价计 cache_read,
/// 否则缓存 token 会被既按 input 全价、又按 cache 命中价重复计费。与 kiro.rs 成本面板口径一致。
/// 两口径只在"算哪部分是命中"上不同:计费用上报 cache_read,真实用 Kiro 金标准 real_cache_read。
/// cache_creation 在 v53 统一模型恒 0。
///
/// `long_context` 只影响 Codex 模型(OpenAI 输入超 272K 整条加价),调用方得先按单条输入分好桶;
/// 不分桶的总览面板传 false,长上下文请求会按普通档少算。
fn model_cost_at(row: &UsageByModel, at: i64, prices: &CodexPrices, long_context: bool) -> (f64, f64) {
    if let Some(price) = prices.get(&row.model) {
        return codex_cost(row, price, long_context);
    }
    if looks_like_codex_model(&row.model) {
        warn_codex_unpriced_once(&row.model, row.input_tokens + row.output_tokens);
        return (0.0, 0.0);
    }
    match price_at(&row.model, at) {
        Some(p) => cost_with(&p, row),
        // ⚠️ **没有价目 ≠ 免费。** `price_at` 只认 Claude 三档 + Gemini 官方价表里的模型,而 cursor 的
        // `/v1/models` 还广播 `default` / `composer-2.5` / `grok-4.5` / `gpt-5.6-*` /
        // `claude-fable-5` —— 客户真按目录点这些名字,成本视图上就是 0,收入隐形。
        //
        // 这里**不猜价**(定价是业务决策,不是代码能替人做的),但必须让它可见:
        // 有 token 却算不出成本时吼一声,免得"这个渠道很赚"其实是没记账。
        None => {
            if row.input_tokens + row.output_tokens > 0 {
                tracing::warn!(
                    model = %row.model,
                    input = row.input_tokens,
                    output = row.output_tokens,
                    "该模型没有价目表条目,成本按 0 计入 —— 需要在 gw_core::pricing 补价"
                );
            }
            (0.0, 0.0)
        }
    }
}

/// 给定单价,算一行用量的双口径成本(计费, 真实)。口径说明见 [`model_cost_at`]。
fn cost_with(p: &ModelPrice, row: &UsageByModel) -> (f64, f64) {
    let billed_uncached = row.input_tokens.saturating_sub(row.cache_read_tokens);
    let real_uncached = row.input_tokens.saturating_sub(row.real_cache_read_tokens);
    (
        p.cost_usd(billed_uncached, row.output_tokens, row.cache_read_tokens, row.cache_creation_tokens),
        p.cost_usd(real_uncached, row.output_tokens, row.real_cache_read_tokens, row.cache_creation_tokens),
    )
}

/// 总览 + 双口径成本。成本按**模型分别计价后求和**(不同模型不同价,不能混算),
/// 故 summary 内部也拉 by_model。token/请求总数仍来自 usage_summary(同筛选,口径一致)。
#[derive(Serialize)]
struct SummaryResp {
    #[serde(flatten)]
    base: UsageSummary,
    cost_billed_usd: f64,
    cost_real_usd: f64,
    /// 命中无法计价模型的请求数(>0 表示成本被低估,前端可提示)。
    unpriced_requests: u64,
}

/// 按模型行 + 双口径成本 + 是否已计价。
#[derive(Serialize)]
struct ModelResp {
    #[serde(flatten)]
    base: UsageByModel,
    cost_billed_usd: f64,
    cost_real_usd: f64,
    priced: bool,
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

/// 把 `[since, until)` 在调价点切成若干段,每段内所有模型价格不变。
fn price_segments(since: i64, until: i64) -> Vec<(i64, i64)> {
    if until <= since {
        return Vec::new();
    }
    let mut bounds = vec![since];
    bounds.extend(price_change_points(since, until));
    bounds.push(until);
    bounds.windows(2).map(|w| (w[0], w[1])).collect()
}

/// 两行同模型用量相加(切段聚合后按模型合并用)。
fn add_usage(acc: &mut UsageByModel, row: &UsageByModel) {
    acc.requests += row.requests;
    acc.input_tokens += row.input_tokens;
    acc.output_tokens += row.output_tokens;
    acc.cache_read_tokens += row.cache_read_tokens;
    acc.cache_creation_tokens += row.cache_creation_tokens;
    acc.real_cache_read_tokens += row.real_cache_read_tokens;
    acc.metering_credit += row.metering_credit;
}

/// 按模型聚合 + 双口径成本:在调价点切段,每段按段起点的官方价计,再按模型合并(请求数降序)。
/// 这样像「11 月」这种区间在 12-01 调价后再看,调价前的流量仍按当时的价格算。
fn priced_models(
    store: &gw_store::SqliteStore,
    filter: &UsageFilter,
    prices: &CodexPrices,
) -> anyhow::Result<Vec<ModelResp>> {
    let since = filter.since_unix.unwrap_or(0);
    let until = filter.until_unix.unwrap_or(i64::MAX);
    let mut merged: Vec<ModelResp> = Vec::new();
    for (from, to) in price_segments(since, until) {
        let seg = UsageFilter {
            since_unix: Some(from),
            until_unix: Some(to),
            client_key_id: filter.client_key_id.clone(),
        };
        for row in store.usage_by_model(&seg)? {
            let (billed, real) = model_cost_at(&row, from, prices, false);
            let priced = model_priced_at(&row, from, prices);
            match merged.iter_mut().find(|m| m.base.model == row.model) {
                Some(m) => {
                    add_usage(&mut m.base, &row);
                    m.cost_billed_usd += billed;
                    m.cost_real_usd += real;
                    m.priced |= priced;
                }
                None => merged.push(ModelResp {
                    base: row,
                    cost_billed_usd: billed,
                    cost_real_usd: real,
                    priced,
                }),
            }
        }
    }
    merged.sort_by_key(|m| std::cmp::Reverse(m.base.requests));
    Ok(merged)
}

async fn summary(State(st): State<AdminState>, Query(q): Query<RangeQuery>) -> axum::response::Response {
    let filter = q.to_filter();
    let base = match st.store.usage_summary(&filter) {
        Ok(s) => s,
        Err(e) => return internal_error(e),
    };
    let models = match priced_models(&st.store, &filter, &codex_prices(&st)) {
        Ok(rows) => rows,
        Err(e) => return internal_error(e),
    };
    let (mut cost_billed_usd, mut cost_real_usd, mut unpriced_requests) = (0.0, 0.0, 0u64);
    for m in &models {
        cost_billed_usd += m.cost_billed_usd;
        cost_real_usd += m.cost_real_usd;
        if !m.priced {
            unpriced_requests = unpriced_requests.saturating_add(m.base.requests);
        }
    }
    Json(SummaryResp {
        base,
        cost_billed_usd,
        cost_real_usd,
        unpriced_requests,
    })
    .into_response()
}

async fn by_model(State(st): State<AdminState>, Query(q): Query<RangeQuery>) -> axum::response::Response {
    match priced_models(&st.store, &q.to_filter(), &codex_prices(&st)) {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => internal_error(e),
    }
}

async fn by_key(State(st): State<AdminState>, Query(q): Query<RangeQuery>) -> axum::response::Response {
    match st.store.usage_by_key(&q.to_filter()) {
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
    match st.store.usage_by_account(&q.to_filter(), ids.as_deref()) {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => internal_error(e),
    }
}

// ───────── 额度窗口按 API 标准价折算 ─────────

/// 一次最多折算多少个窗口(账号页一页 ≤100 号 × 每号 ≤5 窗口(Pro:Gemini 5h/周、Argon 周、
/// Claude/GPT 5h/周),只发有窗口的号;留余量防误传)。
const MAX_WINDOW_ITEMS: usize = 600;
/// 窗口起点最早可回溯多久(最长的额度窗口是周;防止误传 0 扫全表)。
const MAX_WINDOW_LOOKBACK_SECS: i64 = 31 * 86_400;

/// 一个待折算的额度窗口。`include` 为空 = 该号所有模型;`exclude` 在 `include` 之后再剔除。
#[derive(Debug, Clone, Deserialize)]
pub struct WindowCostItem {
    account_id: String,
    /// 窗口起点(unix 秒,含)。
    since: i64,
    /// 窗口终点(unix 秒,不含);缺省 = 现在。
    #[serde(default)]
    until: Option<i64>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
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
        return Err(format!("一次最多 {MAX_WINDOW_ITEMS} 个窗口,收到 {}", items.len()));
    }
    items
        .into_iter()
        .map(|it| {
            if it.account_id.trim().is_empty() {
                return Err("account_id 不能为空".to_string());
            }
            if it.since < now - MAX_WINDOW_LOOKBACK_SECS {
                return Err(format!("{} 的窗口起点早于 31 天前,不支持", it.account_id));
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
    for (from, to) in price_segments(item.since, until) {
        for (long_context, row) in
            store.usage_by_model_for_account(&item.account_id, from, to, OPENAI_LONG_CONTEXT_INPUT_ABOVE)?
        {
            if !model_in_scope(&row.model, &item.include, &item.exclude) {
                continue;
            }
            out.requests += row.requests;
            out.input_tokens += row.input_tokens;
            out.output_tokens += row.output_tokens;
            out.cache_read_tokens += row.cache_read_tokens;
            out.real_cache_read_tokens += row.real_cache_read_tokens;
            if model_priced_at(&row, from, prices) {
                let (billed, real) = model_cost_at(&row, from, prices, long_context);
                out.cost_billed_usd += billed;
                out.cost_real_usd += real;
            } else {
                out.unpriced_requests += row.requests;
            }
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
    let prices = codex_prices(&st);
    let mut out = Vec::with_capacity(items.len());
    for (item, until) in &items {
        match compute_window_cost(&st.store, item, *until, &prices) {
            Ok(c) => out.push(c),
            Err(e) => return internal_error(e),
        }
    }
    Json(out).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(model: &str, input: u64, cache_read: u64, real_cache_read: u64, output: u64) -> UsageByModel {
        UsageByModel {
            model: model.into(),
            requests: 1,
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache_read,
            cache_creation_tokens: 0,
            real_cache_read_tokens: real_cache_read,
            metering_credit: 0.0,
        }
    }

    #[test]
    fn cost_subtracts_cache_from_total_input() {
        // input_tokens=1000 是总上下文,其中 800 是计费缓存命中、0 是真实命中。
        // 计费:uncached=200 → 200*5 + 100*25 + 800*0.5 = 1000+2500+400 = 3900 / 1e6
        // 真实:uncached=1000 → 1000*5 + 100*25 + 0       = 5000+2500    = 7500 / 1e6
        let (billed, real) = model_cost_at_t(&row("claude-opus-4-8", 1000, 800, 0, 100), 0);
        assert!((billed - 0.0039).abs() < 1e-9, "billed={billed}");
        assert!((real - 0.0075).abs() < 1e-9, "real={real}");
        assert!(billed < real, "命中缓存的计费口径应比无折扣的真实口径便宜");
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
    fn window_scope_include_exclude() {
        let inc = vec!["gemini-".to_string()];
        let exc = vec!["gemini-4-argon".to_string()];
        assert!(model_in_scope("gemini-4-neon-high", &inc, &exc));
        assert!(!model_in_scope("gemini-4-argon", &inc, &exc), "Pro 号 Gemini 池不含独立额度的 argon");
        assert!(!model_in_scope("claude-opus-5-5", &inc, &exc));
        assert!(model_in_scope("anything", &[], &[]), "include 空 = 全部");
        assert!(model_in_scope("Gemini-4-Argon", &exc, &[]), "大小写不敏感");
    }

    fn model_cost_at_t(row: &UsageByModel, at: i64) -> (f64, f64) {
        model_cost_at(row, at, &CodexPrices::default(), false)
    }

    #[test]
    fn codex_price_uses_uncached_cached_and_output_buckets() {
        let prices: CodexPrices = [(
            "gpt-test".to_owned(),
            gw_core::config::CodexPriceSpec { input: 10.0, cached_input: 1.0, output: 20.0, long_context: None },
        )]
        .into();
        let (billed, real) = model_cost_at(&row("gpt-test", 1000, 800, 0, 100), 0, &prices, false);
        // 200 uncached * 10 + 800 cached * 1 + 100 output * 20，再除以 1e6。
        assert!((billed - 0.0048).abs() < 1e-9);
        assert_eq!(billed, real);
        // 没配长上下文档 → 长桶也按普通价。
        assert_eq!(model_cost_at(&row("gpt-test", 1000, 800, 0, 100), 0, &prices, true), (billed, real));
        assert!(model_priced_at(&row("gpt-test", 1, 0, 0, 1), 0, &prices));
        assert!(!model_priced_at(&row("gpt-other", 1, 0, 0, 1), 0, &prices), "未配置的 GPT 模型算未计价");
    }

    #[test]
    fn price_segments_split_at_change_points() {
        use gw_core::pricing::{GEMINI_38_FLASH_PROMO_END as F, GEMINI_4_PROMO_END as P};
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
        let rows = priced_models(&store, &UsageFilter::default(), &CodexPrices::default()).unwrap();
        assert_eq!(rows[0].base.model, "gemini-4-hydrogen");
        assert_eq!(rows[0].base.requests, 2);
        assert!((rows[0].cost_real_usd - 2.22).abs() < 1e-9, "got {}", rows[0].cost_real_usd);
        assert!(rows[0].priced);
        assert!(!rows[1].priced);
    }

    #[test]
    fn window_items_are_validated() {
        let now = 2_000_000_000;
        let item = |acct: &str, since: i64| WindowCostItem {
            account_id: acct.into(),
            since,
            until: None,
            include: vec![],
            exclude: vec![],
        };
        let ok = validate_window_items(vec![item("a", now - 3600)], now).unwrap();
        assert_eq!(ok[0].1, now, "until 缺省 = 现在");
        assert!(validate_window_items(vec![item(" ", now - 3600)], now).is_err());
        assert!(validate_window_items(vec![item("a", 0)], now).is_err(), "起点太早");
        let many = (0..=MAX_WINDOW_ITEMS).map(|_| item("a", now - 1)).collect();
        assert!(validate_window_items(many, now).is_err());
    }

    async fn seed(store: &gw_store::SqliteStore, acct: &str, model: &str, input: u64, real_cr: u64, output: u64) {
        use gw_core::store::UsageSink;
        store
            .record(gw_core::store::UsageRecord {
                client_key_id: "k".into(),
                end_user: String::new(),
                account_id: acct.into(),
                model: model.into(),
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
            since: now - 3600,
            until: Some(now + 10),
            include: vec!["gemini-".into()],
            exclude: vec!["gemini-4-argon".into()],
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
            },
        )]
        .into();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let item = WindowCostItem {
            account_id: "codex-a".into(),
            since: now - 3600,
            until: Some(now + 10),
            include: vec!["gpt-".into()],
            exclude: vec![],
        };
        let c = compute_window_cost(&store, &item, now + 10, &prices).unwrap();
        // 普通:400K*2 + 2K*10 = 820_000;长:200K*4 + 100K*0.2 + 1K*15 = 835_000;合计 /1e6。
        let want = (820_000.0 + 835_000.0) / 1_000_000.0;
        assert_eq!(c.requests, 3);
        assert!((c.cost_real_usd - want).abs() < 1e-9, "got {}", c.cost_real_usd);
        assert_eq!(c.cost_real_usd, c.cost_billed_usd);
    }

    #[tokio::test]
    async fn window_cost_empty_when_until_not_after_since() {
        let store = gw_store::SqliteStore::open_in_memory().unwrap();
        seed(&store, "agy-a", "gemini-4-hydrogen", 1000, 0, 10).await;
        let item = WindowCostItem {
            account_id: "agy-a".into(),
            since: 100,
            until: Some(100),
            include: vec![],
            exclude: vec![],
        };
        assert_eq!(compute_window_cost(&store, &item, 100, &CodexPrices::default()).unwrap(), WindowCost::default());
    }

    #[test]
    fn cost_unpriced_model_is_zero() {
        assert_eq!(model_cost_at_t(&row("gpt-4o", 1000, 0, 0, 100), 0), (0.0, 0.0));
    }

    #[test]
    fn cost_cache_exceeding_input_does_not_underflow() {
        // cache_read > input_tokens(异常)→ uncached 饱和到 0,不回绕。
        let (billed, _) = model_cost_at_t(&row("claude-sonnet-4-6", 100, 999, 0, 0), 0);
        // uncached=0 → 仅 cache_read 命中价:999*0.3/1e6
        assert!((billed - 999.0 * 0.3 / 1e6).abs() < 1e-9, "billed={billed}");
    }
}
