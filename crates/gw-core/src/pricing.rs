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
//! Kiro 的 input 是含缓存的总量,折算前须扣除缓存读取;Dario 的 input 已是
//! Anthropic 未缓存输入,不能再减缓存。统计查询按账号 provider 分桶后分别折算。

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
/// Gemini Helium(2026-12-18 发布,官方模型 ID `gemini-helium`;定价页与 Hydrogen 同价、无分档)。
const GEMINI_HELIUM: &[PriceStep] = &[PriceStep { from_unix: ALWAYS, price: gp(1.5, 7.5, 0.075) }];
const GEMINI_38_FLASH: &[PriceStep] = &[
    PriceStep { from_unix: ALWAYS, price: gp(0.75, 3.75, 0.075) },
    PriceStep { from_unix: GEMINI_38_FLASH_PROMO_END, price: gp(1.5, 7.5, 0.15) },
];

// OpenAI GPT-6 Astra 家族标准价(2026-12 口径,USD/1M,与 Kilo /api/v1/models 实测基线一致)。
const GPT_6_3_ASTRA: &[PriceStep] =
    &[PriceStep { from_unix: ALWAYS, price: p(8.0, 40.0, 0.40, 10.0) }];
const GPT_6_ASTRA: &[PriceStep] =
    &[PriceStep { from_unix: ALWAYS, price: p(10.0, 50.0, 1.00, 12.50) }];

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
    } else if m.contains("gemini-helium") {
        Some(GEMINI_HELIUM)
    } else if m.contains("gemini-3.8-flash-lite") {
        // 官方价表没有 3.8 Flash-Lite,不拿 3.8 Flash 的价凑。
        None
    } else if m.contains("gemini-3.8-flash") {
        Some(GEMINI_38_FLASH)
    } else if m.contains("astra-fast") || m.contains("astra-pro") {
        // fast / pro 档位单价不同且非默认 BYOK 档，不按标准 Astra 单价估算。
        None
    } else if m.contains("gpt-6.3-astra")
        || m.contains("gpt-6.2-astra")
        || m.contains("gpt-astra-latest")
    {
        Some(GPT_6_3_ASTRA)
    } else if m.contains("gpt-6-astra") {
        Some(GPT_6_ASTRA)
    } else {
        None
    }
}

/// Dario 原生 Anthropic 价格(USD / 1M tokens,2026-11-10 价表)。
/// 缓存写入沿用 usage_records 保存的总量,按 5 分钟 TTL 折算。
pub fn anthropic_price_for(model: &str, long_context: bool) -> Option<ModelPrice> {
    let lower = model.to_ascii_lowercase();
    let model = lower.strip_suffix("-thinking").unwrap_or(&lower);
    let model = match model.rsplit_once('-') {
        Some((base, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => model,
    };
    match model {
        "claude-fable-5-2" => Some(ModelPrice { input: 8.0, output: 40.0, cache_read: 0.2, cache_creation: 10.0 }),
        "claude-opus-5-5" => Some(ModelPrice { input: 4.0, output: 20.0, cache_read: 0.2, cache_creation: 5.0 }),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6" | "claude-opus-4-5" => Some(OPUS[0].price),
        "claude-sonnet-5-5" => Some(ModelPrice { input: 2.0, output: 10.0, cache_read: 0.1, cache_creation: 2.5 }),
        "claude-sonnet-5" => Some(ModelPrice { input: 2.0, output: 10.0, cache_read: 0.2, cache_creation: 2.5 }),
        "claude-sonnet-4-6" | "claude-sonnet-4-5" => Some(SONNET[0].price),
        "claude-haiku-5-5" if long_context => Some(ModelPrice { input: 0.5, output: 2.5, cache_read: 0.05, cache_creation: 0.625 }),
        "claude-haiku-5-5" => Some(ModelPrice { input: 0.1, output: 0.5, cache_read: 0.01, cache_creation: 0.125 }),
        "claude-haiku-4-5" => Some(HAIKU[0].price),
        _ => None,
    }
}

fn step_price_at(steps: &[PriceStep], unix_ts: i64) -> Option<ModelPrice> {
    steps
        .iter()
        .take_while(|s| s.from_unix <= unix_ts)
        .last()
        .or_else(|| steps.first())
        .map(|s| s.price)
}

/// 模型在 `unix_ts` 时刻的单价;未识别 → `None`。
pub fn price_at(model: &str, unix_ts: i64) -> Option<ModelPrice> {
    let steps = schedule_for(model)?;
    step_price_at(steps, unix_ts)
}

/// 模型**现在**的单价;未识别 → `None`。
pub fn price_for(model: &str) -> Option<ModelPrice> {
    price_at(model, now_unix())
}

/// 所有模型在 `(since, until)` 开区间内的调价时刻(升序去重)。
/// 跨调价日统计时,调用方在这些点切段、每段用 [`price_at`] 取当段价格。
pub fn price_change_points(since: i64, until: i64) -> Vec<i64> {
    let mut pts: Vec<i64> = [
        OPUS,
        SONNET,
        HAIKU,
        GEMINI_4_ARGON_CARBON,
        GEMINI_4_NEON,
        GEMINI_4_HYDROGEN,
        GEMINI_38_FLASH,
        GPT_6_3_ASTRA,
        GPT_6_ASTRA,
    ]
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

/// 请求按记录时间计价；结束时间不包含在内。
pub fn price_segments(since: i64, until: i64) -> Vec<(i64, i64)> {
    if until <= since {
        return Vec::new();
    }
    let mut bounds = vec![since];
    bounds.extend(price_change_points(since, until));
    bounds.push(until);
    bounds.windows(2).map(|w| (w[0], w[1])).collect()
}

pub const DEFAULT_CODEX_PRIORITY_MULTIPLIER: f64 = 2.0;
pub const DEFAULT_CODEX_FLEX_MULTIPLIER: f64 = 0.5;

pub fn codex_price(price: &crate::config::CodexPriceSpec, long_context: bool) -> ModelPrice {
    codex_price_for_tier(price, long_context, "")
}

/// 按长上下文与 `service_tier` 计算 Codex 单价：
/// - `priority` / `fast`：默认 ×2.0（可用 `priority_multiplier` 覆盖）；
/// - `flex`：默认 ×0.5（可用 `flex_multiplier` 覆盖）；
/// - 其余（`""` / `default` / 未知）：×1.0。
pub fn codex_price_for_tier(
    price: &crate::config::CodexPriceSpec,
    long_context: bool,
    service_tier: &str,
) -> ModelPrice {
    let base = match (&price.long_context, long_context) {
        (Some(long), true) => p(long.input, long.output, long.cached_input, 0.0),
        _ => p(price.input, price.output, price.cached_input, 0.0),
    };
    let mult = match service_tier.trim().to_ascii_lowercase().as_str() {
        "priority" | "fast" => price
            .priority_multiplier
            .filter(|m| m.is_finite() && *m > 0.0)
            .unwrap_or(DEFAULT_CODEX_PRIORITY_MULTIPLIER),
        "flex" => price
            .flex_multiplier
            .filter(|m| m.is_finite() && *m > 0.0)
            .unwrap_or(DEFAULT_CODEX_FLEX_MULTIPLIER),
        _ => 1.0,
    };
    p(base.input * mult, base.output * mult, base.cache_read * mult, base.cache_creation * mult)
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
        assert_eq!(price_at("gemini-helium", before), Some(gp(1.5, 7.5, 0.075)));
        assert_eq!(price_at("gemini-helium-xhigh", GEMINI_38_FLASH_PROMO_END), Some(gp(1.5, 7.5, 0.075)));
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

    #[test]
    fn anthropic_prices_resolve_models_aliases_and_context_tiers() {
        let opus = anthropic_price_for("Claude-Opus-5-5-thinking", false).unwrap();
        assert!((opus.cost_usd(2, 100, 100_000, 10_000) - 0.072008).abs() < 1e-9);
        assert_eq!(anthropic_price_for("claude-sonnet-4-5-20250929-thinking", false).unwrap().input, 3.0);
        assert_eq!(anthropic_price_for("claude-sonnet-5-5", false).unwrap().cache_read, 0.1);
        assert_eq!(anthropic_price_for("claude-haiku-5-5", false).unwrap().input, 0.1);
        assert_eq!(anthropic_price_for("claude-haiku-5-5", true).unwrap().input, 0.5);
        for model in ["claude-fable-5-2", "Claude-Fable-5-2-thinking"] {
            for long_context in [false, true] {
                let fable = anthropic_price_for(model, long_context).unwrap();
                assert!((fable.cost_usd(1_000_000, 1_000_000, 1_000_000, 1_000_000) - 58.2).abs() < 1e-9);
                assert_eq!((fable.input, fable.output, fable.cache_read, fable.cache_creation), (8.0, 40.0, 0.2, 10.0));
            }
        }
        assert!(anthropic_price_for("claude-opus-unknown", false).is_none());
        assert_eq!(price_for("claude-opus-5-5").unwrap().cache_read, 0.5, "Kiro 原有价表不变");
    }

    #[test]
    fn codex_price_for_tier_applies_priority_and_flex_multipliers() {
        let spec = crate::config::CodexPriceSpec {
            input: 8.0,
            cached_input: 0.4,
            output: 40.0,
            long_context: Some(crate::config::CodexPriceTier {
                input: 16.0,
                cached_input: 0.8,
                output: 60.0,
            }),
            priority_multiplier: None,
            flex_multiplier: None,
        };
        assert_eq!(codex_price_for_tier(&spec, false, ""), p(8.0, 40.0, 0.4, 0.0));
        assert_eq!(codex_price_for_tier(&spec, false, "default"), p(8.0, 40.0, 0.4, 0.0));
        assert_eq!(codex_price_for_tier(&spec, false, "priority"), p(16.0, 80.0, 0.8, 0.0));
        assert_eq!(codex_price_for_tier(&spec, true, "priority"), p(32.0, 120.0, 1.6, 0.0));
        assert_eq!(codex_price_for_tier(&spec, false, "flex"), p(4.0, 20.0, 0.2, 0.0));

        let custom = crate::config::CodexPriceSpec {
            priority_multiplier: Some(1.5),
            flex_multiplier: Some(0.75),
            ..spec
        };
        let p_custom = codex_price_for_tier(&custom, false, "priority");
        assert!((p_custom.input - 12.0).abs() < 1e-12);
        assert!((p_custom.output - 60.0).abs() < 1e-12);
        assert!((p_custom.cache_read - 0.6).abs() < 1e-12);
        let f_custom = codex_price_for_tier(&custom, false, "flex");
        assert!((f_custom.input - 6.0).abs() < 1e-12);
        assert!((f_custom.output - 30.0).abs() < 1e-12);
        assert!((f_custom.cache_read - 0.3).abs() < 1e-12);
    }

    #[test]
    fn gpt_6_astra_pricing_matches_catalog_and_excludes_fast_pro() {
        for model in [
            "gpt-6.3-astra",
            "openai/gpt-6.3-astra",
            "GPT-6.2-ASTRA",
            "~openai/gpt-astra-latest",
        ] {
            let pr = price_for(model).unwrap();
            assert_eq!(pr, p(8.0, 40.0, 0.40, 10.0), "model={model}");
        }
        assert_eq!(price_for("openai/gpt-6-astra").unwrap(), p(10.0, 50.0, 1.00, 12.50));
        assert!(price_for("openai/gpt-6.3-astra-fast").is_none());
        assert!(price_for("openai/gpt-6.2-astra-pro").is_none());
        assert!(price_for("openai/gpt-6-astra-fast").is_none());
    }
}
