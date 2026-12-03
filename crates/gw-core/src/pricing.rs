//! 按厂商官方 API 标准价把 token 用量折算成 USD 成本(admin 成本看板、额度窗口折算用)。
//!
//! 价格按模型族子串匹配:Claude 分 opus/sonnet/haiku 三档;Gemini 按 AI Studio 定价页
//! 逐个模型列(带档位后缀的落库名如 `gemini-4-neon-high` 也能认)。
//! 未识别的模型返回 `None`(成本按 0 计、前端可标"未计价"),不瞎猜价。
//!
//! **价格会随日期变**(首发价到期等):每个模型是一张「生效起点 → 单价」的分段表,
//! [`price_at`] 取请求发生时刻的价格;[`price_for`] = 现在的价格。需要精确跨调价日
//! 统计的调用方用 [`price_change_points`] 在调价点切段(见 admin `/usage/window-cost`)。
//!
//! ⚠️ 本模块只做**纯算术**:`cost_usd` 把传入的四个**已分桶**数量各自乘单价相加,
//! 自身**不做任何减法/归一**。它对"input 桶"的语义无知——传进来的 input 必须已是
//! Anthropic 口径的"未命中缓存输入"。
//! caio 的存储口径与此**不同**:`usage_records.input_tokens` 存的是**总上下文**
//! (含 cache_read 子集,见 chat.rs 收尾)。因此调用方(`admin/usage.rs::model_cost`)
//! 必须先 `input - cache_read` 得到未命中输入再传入,否则缓存 token 会被重复计费。
//! 减法的责任在调用方,不在本模块。

/// 单模型四档单价(USD / 1M tokens)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_creation: f64,
}

impl ModelPrice {
    /// 四桶 token × 各自单价 / 1e6,得本组用量的 USD 成本。
    /// `input` 必须是**未命中缓存**的输入量(调用方负责从总上下文里扣除 cache_read);
    /// 本方法不做减法,见模块头注释。
    pub fn cost_usd(&self, input: u64, output: u64, cache_read: u64, cache_creation: u64) -> f64 {
        const PER: f64 = 1_000_000.0;
        (input as f64) * self.input / PER
            + (output as f64) * self.output / PER
            + (cache_read as f64) * self.cache_read / PER
            + (cache_creation as f64) * self.cache_creation / PER
    }
}

/// 一段价格:从 `from_unix`(含)起生效,直到下一段的起点。
#[derive(Debug, Clone, Copy)]
struct PriceStep {
    from_unix: i64,
    price: ModelPrice,
}

const fn p(input: f64, output: f64, cache_read: f64, cache_creation: f64) -> ModelPrice {
    ModelPrice { input, output, cache_read, cache_creation }
}

/// Gemini 单价。隐式缓存**不收写入费**:写入缓存的 token 本来就算在未命中输入里按输入价计,
/// 所以 `cache_creation` 单价恒 0,避免 agy 上报的 cached_write 被重复计费。
const fn gp(input: f64, output: f64, cache_read: f64) -> ModelPrice {
    p(input, output, cache_read, 0.0)
}

const ALWAYS: i64 = i64::MIN;
/// 2026-12-01 00:00 太平洋时间(= 08:00 UTC):argon/carbon 首发价到期。
/// 官方页只写日期,按 Google 惯用的太平洋时间零点算;差几小时对窗口金额影响可忽略。
pub const GEMINI_4_PROMO_END: i64 = 1_796_112_000;
/// 2027-01-01 00:00 太平洋时间(= 08:00 UTC):gemini-3.8-flash 首发价到期。
pub const GEMINI_38_FLASH_PROMO_END: i64 = 1_798_790_400;

// Anthropic 标准价(2026-06 口径,USD/1M)。与 kiro.rs PricingConfig 对齐。
const OPUS: &[PriceStep] = &[PriceStep { from_unix: ALWAYS, price: p(5.0, 25.0, 0.5, 6.25) }];
const SONNET: &[PriceStep] = &[PriceStep { from_unix: ALWAYS, price: p(3.0, 15.0, 0.3, 3.75) }];
const HAIKU: &[PriceStep] = &[PriceStep { from_unix: ALWAYS, price: p(1.0, 5.0, 0.1, 1.25) }];

// Gemini 标准价(AI Studio 定价页 2026-11-19 口径,USD/1M;这几个模型都没有 >200k 分档)。
const GEMINI_4_ARGON_CARBON: &[PriceStep] = &[
    PriceStep { from_unix: ALWAYS, price: gp(2.0, 10.0, 0.10) },
    PriceStep { from_unix: GEMINI_4_PROMO_END, price: gp(4.0, 20.0, 0.20) },
];
const GEMINI_4_NEON: &[PriceStep] = &[PriceStep { from_unix: ALWAYS, price: gp(3.0, 15.0, 0.15) }];
const GEMINI_4_HYDROGEN: &[PriceStep] =
    &[PriceStep { from_unix: ALWAYS, price: gp(1.5, 7.5, 0.075) }];
const GEMINI_38_FLASH: &[PriceStep] = &[
    PriceStep { from_unix: ALWAYS, price: gp(0.75, 3.75, 0.075) },
    PriceStep { from_unix: GEMINI_38_FLASH_PROMO_END, price: gp(1.5, 7.5, 0.15) },
];

/// 按模型名(不分大小写、子串)找价格分段表;未识别 → `None`。
fn schedule_for(model: &str) -> Option<&'static [PriceStep]> {
    let m = model.to_ascii_lowercase();
    if m.contains("opus") {
        Some(OPUS)
    } else if m.contains("sonnet") {
        Some(SONNET)
    } else if m.contains("haiku") {
        Some(HAIKU)
    } else if m.contains("gemini-4-argon") || m.contains("gemini-4-carbon") {
        Some(GEMINI_4_ARGON_CARBON)
    } else if m.contains("gemini-4-neon") {
        Some(GEMINI_4_NEON)
    } else if m.contains("gemini-4-hydrogen") {
        Some(GEMINI_4_HYDROGEN)
    } else if m.contains("gemini-3.8-flash-lite") {
        // 官方价表没有 3.8 Flash-Lite,不拿 3.8 Flash 的价凑。
        None
    } else if m.contains("gemini-3.8-flash") {
        Some(GEMINI_38_FLASH)
    } else {
        None
    }
}

/// 模型在 `unix_ts` 时刻的单价;未识别 → `None`。
pub fn price_at(model: &str, unix_ts: i64) -> Option<ModelPrice> {
    let steps = schedule_for(model)?;
    steps
        .iter()
        .take_while(|s| s.from_unix <= unix_ts)
        .last()
        .or_else(|| steps.first())
        .map(|s| s.price)
}

/// 模型**现在**的单价;未识别 → `None`。
pub fn price_for(model: &str) -> Option<ModelPrice> {
    price_at(model, now_unix())
}

/// 所有模型在 `(since, until)` 开区间内的调价时刻(升序去重)。
/// 跨调价日统计时,调用方在这些点切段、每段用 [`price_at`] 取当段价格。
pub fn price_change_points(since: i64, until: i64) -> Vec<i64> {
    let mut pts: Vec<i64> = [OPUS, SONNET, HAIKU, GEMINI_4_ARGON_CARBON, GEMINI_4_NEON, GEMINI_4_HYDROGEN, GEMINI_38_FLASH]
        .iter()
        .flat_map(|steps| steps.iter().map(|s| s.from_unix))
        .filter(|&t| t > since && t < until)
        .collect();
    pts.sort_unstable();
    pts.dedup();
    pts
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn price_matches_family_case_insensitive() {
        assert!((price_for("claude-opus-4-8").unwrap().input - 5.0).abs() < 1e-9);
        assert!((price_for("Claude-Sonnet-4.6").unwrap().output - 15.0).abs() < 1e-9);
        assert!((price_for("claude-haiku-4-5-20251001").unwrap().cache_read - 0.1).abs() < 1e-9);
        assert!(price_for("gpt-4").is_none());
    }

    #[test]
    fn cost_sums_four_buckets() {
        // opus: 1M in *5 + 1M out *25 + 1M cr *0.5 + 1M cc *6.25 = 36.75
        let c = OPUS[0].price.cost_usd(1_000_000, 1_000_000, 1_000_000, 1_000_000);
        assert!((c - 36.75).abs() < 1e-9, "got {c}");
    }

    #[test]
    fn cost_zero_for_empty() {
        assert_eq!(SONNET[0].price.cost_usd(0, 0, 0, 0), 0.0);
    }

    #[test]
    fn gemini_models_with_tier_suffix_are_priced() {
        let before = GEMINI_4_PROMO_END - 1;
        assert_eq!(price_at("gemini-4-hydrogen", before), Some(gp(1.5, 7.5, 0.075)));
        assert_eq!(price_at("gemini-4-neon-high", before), Some(gp(3.0, 15.0, 0.15)));
        assert_eq!(price_at("gemini-4-carbon-high", before), Some(gp(2.0, 10.0, 0.10)));
        assert_eq!(price_at("gemini-4-argon", before), Some(gp(2.0, 10.0, 0.10)));
        assert_eq!(price_at("gemini-3.8-flash-low", before), Some(gp(0.75, 3.75, 0.075)));
        assert_eq!(price_at("gemini-3.8-flash-lite", before), None, "官方价表没有 3.8 Flash-Lite");
        assert_eq!(price_at("gemini-2.5-pro", before), None);
    }

    #[test]
    fn gemini_promo_prices_expire_on_schedule() {
        assert_eq!(price_at("gemini-4-argon", GEMINI_4_PROMO_END), Some(gp(4.0, 20.0, 0.20)));
        assert_eq!(price_at("gemini-4-carbon", GEMINI_4_PROMO_END + 86_400), Some(gp(4.0, 20.0, 0.20)));
        // 3.8-flash 首发价到 2027-01-01 才结束,12-01 不受影响。
        assert_eq!(price_at("gemini-3.8-flash", GEMINI_4_PROMO_END), Some(gp(0.75, 3.75, 0.075)));
        assert_eq!(price_at("gemini-3.8-flash", GEMINI_38_FLASH_PROMO_END), Some(gp(1.5, 7.5, 0.15)));
        // 不受调价影响的模型任何时刻同价。
        assert_eq!(price_at("gemini-4-neon", GEMINI_38_FLASH_PROMO_END), Some(gp(3.0, 15.0, 0.15)));
    }

    #[test]
    fn gemini_cache_write_is_free() {
        assert_eq!(price_at("gemini-4-hydrogen", 0).unwrap().cache_creation, 0.0);
    }

    #[test]
    fn change_points_inside_open_interval_only() {
        assert!(price_change_points(0, GEMINI_4_PROMO_END).is_empty(), "终点本身不算区间内");
        assert_eq!(
            price_change_points(GEMINI_4_PROMO_END - 10, GEMINI_38_FLASH_PROMO_END + 10),
            vec![GEMINI_4_PROMO_END, GEMINI_38_FLASH_PROMO_END]
        );
        assert!(price_change_points(GEMINI_4_PROMO_END, GEMINI_4_PROMO_END + 10).is_empty(), "起点本身不算");
    }
}
