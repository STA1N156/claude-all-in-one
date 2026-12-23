//! Gemini 模型目录、动态能力感知(`availableModels`)与推理强度档位映射。
//!
//! ## 模型暴露与选号规则
//!
//! 1. **默认目录(冷启动 `/v1/models` 即刻可见)**:
//!    - **Gemini 3.8 Flash 底座**(Pro / Ultra 全号通用):
//!      `gemini-3.8-flash`(家族别名)及 `-high` / `-medium` / `-low`
//!    - **Gemini 4 Ultra 高阶系列**(仅对具备权限的 Ultra 号放行):
//!      - `gemini-4-carbon`(家族别名)及 `-high` / `-medium` / `-low`
//!      - `gemini-4-argon`(家族别名)及 `-high` / `-medium` / `-low`
//!      - `gemini-4-hydrogen`(家族别名)及 `-xhigh` / `-high` / `-medium` / `-low`
//!      - `gemini-4-neon`(家族别名)及 `-xhigh` / `-high` / `-medium` / `-low`(2026-11-19 上线,agy 目录默认模型)
//!      - `gemini-pro-orchestrator` / `gemini-pro-orchestrator-argon`
//!    - **Gemini Helium**(2026-12-18 谷歌发布,官方模型 ID `gemini-helium`;与 Gemini 4 Hydrogen 同价同档):
//!      `gemini-helium`(家族别名)及 `-xhigh` / `-high` / `-medium` / `-low`
//!      (agy 号目录里只有带档位的 4 个 ID,不带档位的名字由网关按 effort 选档;Ultra / PRO / G1-PLUS 号的目录里都有,**不是 Ultra 独占**)
//! 2. **实时动态扩展与持久化回写**:
//!    每当任一账号完成 `session/new` 返回 `models.availableModels` 时,自动收录其中所有非 `-disabled`
//!    的 `gemini-*` 模型并派生对应家族别名,按账号粒度记录其实际可用集合并通过 `poll_token_updates`
//!    回写 SQLite `extra.available_models` —— 从而保证无论冷启动还是温热态,Pro 号与 Ultra 号混池时
//!    `gemini-4-*` 请求 100% 精准路由给具备权限的 Ultra 号,绝不误派给普通号撞错!
//! 3. **热配置叠加(`agy_extra_models`)**:管理员可在 `/admin` 热追加额外模型名。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::RwLock;

use gw_core::Account;
use serde_json::Value;

/// agy 通道全模型的实际上下文上限(token)。
///
/// 模型名义 1M,但 agy 自己只给 200k 级窗口(11-15 读 agy 会话库 `gen_metadata`:
/// argon/carbon/hydrogen/3.8-flash 一律 200000 阈值 + 256000 窗口;`session/new` 的
/// `configOptions` 只有 model/thought_level/mode,没有可选的 1M 档)。超了 agy 会**静默压缩**
/// 历史,客户端毫不知情、模型像「失忆」。agy 按自己的口径(含它的系统提示与工具定义)到 256k 就压缩;网关按请求体估算 240k 硬拦(11-15 用户定),让客户端自己压缩。
pub const AGY_CONTEXT_LIMIT_TOKENS: u64 = 240_000;

/// Gemini 4 全系(argon/carbon/hydrogen)的上下文硬上限。
///
/// 2026-11-16 谷歌下发的 `CASCADE_USE_EXPERIMENT_CHECKPOINTER` 把 gemini-4 全系
/// `max_token_limit` 从 256000 提到 512000(5 个号一致;3.8-flash 仍是 256000)。
/// 取 450k(11-16 用户定,比 512k 留足余量给 agy 自己的系统提示与工具定义)。
pub const AGY_GEMINI4_CONTEXT_LIMIT_TOKENS: u64 = 450_000;

/// 与 gemini-4 同档(对外 450k / 拦截 500k)的模型族。
///
/// Claude(2026-12-05 加,用户定「和 gemini 一样」):此前落到默认 240k/250k,客户反馈「agy Claude 上下文只有 250k」。
/// 谷歌给 agy 的 Claude 目录是 1M 窗口(实验 `CASCADE_USE_EXPERIMENT_CHECKPOINTER/claude-1m_840k`,
/// 官方 agy 到 840k 才自己压缩);wire2 不做服务端压缩,超了照样 400 让客户端自己压缩。
///
/// Gemini Helium(2026-12-18 谷歌发布,官方模型 ID `gemini-helium`,名义 1M 上下文 / 最大输出 64K):
/// 与 Gemini 4 Hydrogen 同价同档,上下文上限按 Gemini 4 档处理(名字不带 `gemini-4` 前缀,单独认)。
fn uses_gemini4_tier(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    m.starts_with("gemini-4") || m.starts_with("gemini-helium") || m.starts_with("claude-")
}

/// 某模型(客户端名或上游名均可)在本通道的上下文硬上限。
pub fn context_limit_for(model: &str) -> u64 {
    if uses_gemini4_tier(model) {
        AGY_GEMINI4_CONTEXT_LIMIT_TOKENS
    } else {
        AGY_CONTEXT_LIMIT_TOKENS
    }
}

/// Gemini 4 全系按「谷歌实际 input token」计的拦截线。
///
/// agy 自己在 512000(`max_token_limit`)前压缩,真 agy 不会把更长的上下文发给谷歌;
/// 留 12k 余量给本轮新增内容和输出前的波动。比较的是 [`crate::ctx_calib::predict`]
/// 校准后的预测值,不是本地估算。
pub const AGY_GEMINI4_UPSTREAM_LIMIT_TOKENS: u64 = 500_000;

/// 其他模型(3.8 Flash、GPT-OSS 等,agy 在 256000 压缩)按谷歌实际 token 计的拦截线(Claude 已归 gemini-4 档,见 `uses_gemini4_tier`)。
pub const AGY_UPSTREAM_LIMIT_TOKENS: u64 = 250_000;

/// 某模型按「谷歌实际 input token」计的拦截线(网关硬拦用这个)。
pub fn upstream_context_limit_for(model: &str) -> u64 {
    if uses_gemini4_tier(model) {
        AGY_GEMINI4_UPSTREAM_LIMIT_TOKENS
    } else {
        AGY_UPSTREAM_LIMIT_TOKENS
    }
}

/// 请求体估算超过该模型上限([`context_limit_for`])时给客户端的 400 文案。
///
/// 前半句照抄 Anthropic 官方原文 `prompt is too long: N tokens > M maximum`:
/// Claude Code 等客户端按这句触发自动压缩,别改格式。
pub fn context_too_long_message(estimated_tokens: u64, limit: u64) -> String {
    let k = limit / 1000;
    format!(
        "prompt is too long: {estimated_tokens} tokens > {limit} maximum。\
本通道(反重力)该模型的上下文上限是 {k}k(不是 1M),请先压缩对话(如 /compact)或新开会话后重试。"
    )
}

/// 默认暴露的 Gemini 模型列表(底座置顶 + Gemini 4 Ultra 系列)。
pub const DEFAULT_GEMINI_MODELS: &[&str] = &[
    // Gemini 3.8 Flash 已下架(2026-12-05:号目录只剩 gemini-3.8-flash-tiered,网关恒 503;用户定取消),不再对外列出。
    // Gemini 4 Carbon (Ultra)
    "gemini-4-carbon",
    "gemini-4-carbon-high",
    "gemini-4-carbon-medium",
    "gemini-4-carbon-low",
    // Gemini 4 Argon (Ultra)
    "gemini-4-argon",
    "gemini-4-argon-high",
    "gemini-4-argon-medium",
    "gemini-4-argon-low",
    // Gemini 4 Hydrogen (Ultra,含 xhigh 超高推理档)
    "gemini-4-hydrogen",
    "gemini-4-hydrogen-xhigh",
    "gemini-4-hydrogen-high",
    "gemini-4-hydrogen-medium",
    "gemini-4-hydrogen-low",
    // Gemini 4 Neon (Ultra,含 xhigh;2026-11-19 谷歌下发,目录默认模型 gemini-4-neon-high)
    "gemini-4-neon",
    "gemini-4-neon-xhigh",
    "gemini-4-neon-high",
    "gemini-4-neon-medium",
    "gemini-4-neon-low",
    // Gemini Helium(2026-12-18 谷歌发布,官方模型 ID `gemini-helium`;与 Gemini 4 Hydrogen 同价同档,
    // 含 xhigh 超高推理档;agy 号目录里只有带档位的 4 个 ID,不带档位的家族别名由网关按 effort 选档。
    // **非 Ultra 独占**:Ultra / PRO / G1-PLUS 号的目录里都有,所以不算进 `is_ultra_only_gemini_model`。)
    "gemini-helium",
    "gemini-helium-xhigh",
    "gemini-helium-high",
    "gemini-helium-medium",
    "gemini-helium-low",
    // Gemini Orchestrator (Ultra)
    "gemini-pro-orchestrator",
    "gemini-pro-orchestrator-argon",
];

/// 多档位家族别名及其前缀映射表。
const FAMILY_ALIASES: &[(&str, &str)] = &[
    ("gemini-3.8-flash", "gemini-3.8-flash-"),
    ("gemini-4-carbon", "gemini-4-carbon-"),
    ("gemini-4-argon", "gemini-4-argon-"),
    ("gemini-4-hydrogen", "gemini-4-hydrogen-"),
    ("gemini-4-neon", "gemini-4-neon-"),
    // 2026-12-18 谷歌发布的 Gemini Helium(agy 目录只有带档位的 ID,别名由网关折叠)
    ("gemini-helium", "gemini-helium-"),
    ("claude-opus-5-5", "claude-opus-5-5-"),
    ("claude-sonnet-5-5", "claude-sonnet-5-5-"),
];

/// 反重力目录里的非 Gemini 模型(Claude Opus/Sonnet 5.5 三档、GPT-OSS),走 Claude/GPT 额度池。
///
/// 2026-11-21 用户要求接入。先只给显式开了 [`AGY_CLAUDE_FLAG`] 的号用(官方 agy 与 agy-wire
/// 驱动都行);其余号一律不接,
/// 对外 `/v1/models` 也不列(除非 `agy_extra_models` 热配置显式加了)。
pub(crate) const NON_GEMINI_PREFIXES: &[&str] = &["claude-", "gpt-oss-"];

/// 账号级开关:`extra.agy_claude = true` 才接 Claude / GPT-OSS。
pub const AGY_CLAUDE_FLAG: &str = "agy_claude";

/// 是否反重力目录里的非 Gemini 模型(已规范化的名字)。
pub fn is_non_gemini_model(norm_model: &str) -> bool {
    NON_GEMINI_PREFIXES.iter().any(|p| norm_model.starts_with(p))
}

/// 该号能否接非 Gemini 模型:开了 [`AGY_CLAUDE_FLAG`] 就接,官方 agy 与 agy-wire 驱动都行。
///
/// 2026-11-21:agy 1.5.13 静态分析确认 Pro 号上的 Claude / GPT-OSS 仍走 cloudcode 的 Gemini 报文
/// (同端点、同外壳,只差模型 ID、labels、maxOutputTokens 与 thinking 字段),agy-wire 已按目录补齐,
/// 不再限定官方 agy。agy-wire 必须是带 Claude 支持的版本(目录解析 apiProvider / thinkingBudget)。
pub(crate) fn account_claude_enabled(account: &Account) -> bool {
    match account.extra.get(AGY_CLAUDE_FLAG) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.trim().eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// 有 `-xhigh` 档的 4 档家族(目录里 xhigh 的 thinkingLevel=100)。
/// 2026-12-18 起含 `gemini-helium`(目录同样是 `-xhigh` / `-high` / `-medium` / `-low` 四档)。
const FOUR_TIER_FAMILIES: &[&str] = &["gemini-4-hydrogen", "gemini-4-neon", "gemini-helium"];

/// 4 档家族别名 → 具体档位:默认 `-high`(= agy 目录默认 `gemini-4-neon-high` 的档位),
/// 客户端要了 low/medium/xhigh(max)就直达对应档。
fn map_four_tier(family: &str, effort: Option<&str>) -> String {
    let tier = match effort {
        Some("low") => "low",
        Some("medium") => "medium",
        Some("xhigh") => "xhigh",
        _ => "high",
    };
    format!("{family}-{tier}")
}

/// 判断请求模型是否属于仅 Ultra 账号才具备权限的高阶 Gemini 4 / Orchestrator 系列。
pub fn is_ultra_only_gemini_model(norm_model: &str) -> bool {
    norm_model.starts_with("gemini-4-") || norm_model.starts_with("gemini-pro-orchestrator")
}

fn family_prefix_for_alias(norm_model: &str) -> Option<&'static str> {
    FAMILY_ALIASES
        .iter()
        .find_map(|(alias, prefix)| (*alias == norm_model).then_some(*prefix))
}

/// 请求解析后的上游目标模型与思考参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModelSpec {
    /// 传给 `agy` `session/set_model` 的真实模型 ID(如 `gemini-4-hydrogen-xhigh`)。
    pub upstream_model: String,
    /// 可选的 `thought_level` 配置项(`"low"` / `"medium"` / `"high"` / `"xhigh"`),用于支持动态档位的模型。
    pub thought_level: Option<String>,
    /// 下游客户端是否禁用了返回 thinking 块(`thinking.type == "disabled"`)。
    pub emit_thinking: bool,
}

/// 进程内模型目录与分账号模型能力表。
pub struct AgyModelCatalog {
    inner: RwLock<CatalogInner>,
}

#[derive(Default)]
struct CatalogInner {
    /// `account_id` → 该账号在 `agy` 侧实测返回的全部可用 `gemini-*` / Claude / GPT-OSS 模型集合(含自动派生的家族别名)。
    per_account_live: HashMap<String, HashSet<String>>,
    /// 待通过 `poll_token_updates` 持久化写入 SQLite `extra.available_models` 的账号模型列表。
    dirty_account_models: HashMap<String, Vec<String>>,
    /// 系统热配置 `agy_extra_models` 追加的模型名。
    extra_models: Vec<String>,
}

impl Default for AgyModelCatalog {
    fn default() -> Self {
        Self {
            inner: RwLock::new(CatalogInner::default()),
        }
    }
}

impl AgyModelCatalog {
    pub fn with_extra_models(extra: Vec<String>) -> Self {
        let cat = Self::default();
        cat.set_extra_models(extra);
        cat
    }

    pub fn set_extra_models(&self, extra: Vec<String>) {
        let cleaned: Vec<String> = extra
            .into_iter()
            .map(|s| normalize_model_id(&s))
            .filter(|s| !s.is_empty() && !s.ends_with("-disabled"))
            .collect();
        let mut g = self.inner.write().unwrap_or_else(|p| p.into_inner());
        g.extra_models = cleaned;
    }

    /// 记录某账号从 `agy` `session/new` 返回的真实可用模型列表。
    pub fn record_account_live_models(&self, account_id: &str, raw_model_ids: &[String]) {
        let mut live_set = HashSet::new();
        for id in raw_model_ids {
            let norm = normalize_model_id(id);
            if (norm.starts_with("gemini-") || is_non_gemini_model(&norm)) && !norm.ends_with("-disabled") {
                live_set.insert(norm);
            }
        }
        if live_set.is_empty() {
            return;
        }
        // 自动为具备分档模型的账号注入对应家族别名(如 gemini-4-hydrogen)
        for &(alias, prefix) in FAMILY_ALIASES {
            if live_set.iter().any(|m| m.starts_with(prefix)) {
                live_set.insert(alias.to_string());
            }
        }

        let mut sorted_vec: Vec<String> = live_set.iter().cloned().collect();
        sorted_vec.sort();

        let mut g = self.inner.write().unwrap_or_else(|p| p.into_inner());
        let changed = g.per_account_live.get(account_id) != Some(&live_set);
        g.per_account_live.insert(account_id.to_string(), live_set);
        if changed {
            g.dirty_account_models
                .insert(account_id.to_string(), sorted_vec);
        }
    }

    /// 取出尚未落库的账号 `available_models` 快照(供 `Provider::poll_token_updates` 持久化至 SQLite)。
    pub fn drain_dirty_account_models(&self) -> Vec<(String, Vec<String>)> {
        let mut g = self.inner.write().unwrap_or_else(|p| p.into_inner());
        g.dirty_account_models.drain().collect()
    }

    /// 查询该账号是否已完成过至少一次实时 `availableModels` 探测。
    pub fn has_live_models(&self, account_id: &str) -> bool {
        let g = self.inner.read().unwrap_or_else(|p| p.into_inner());
        g.per_account_live.contains_key(account_id)
    }

    /// 若该账号已完成实时模型探测,精确判断其上游 `availableModels` 是否包含 `upstream_model`。
    /// 若尚未探测则返回 `true`(交由 `session/set_model` 实测)。
    pub fn live_supports_upstream_model(&self, account_id: &str, upstream_model: &str) -> bool {
        let norm = normalize_model_id(upstream_model);
        let g = self.inner.read().unwrap_or_else(|p| p.into_inner());
        match g.per_account_live.get(account_id) {
            Some(live) => live.contains(&norm),
            None => true,
        }
    }

    /// 汇总当前 worker 对外宣告支持的全部模型列表(默认目录置顶,其余按字典序追加)。
    pub fn supported_models(&self) -> Vec<String> {
        let g = self.inner.read().unwrap_or_else(|p| p.into_inner());
        let mut ordered = Vec::new();
        let mut seen = HashSet::new();

        for &m in DEFAULT_GEMINI_MODELS {
            if seen.insert(m.to_string()) {
                ordered.push(m.to_string());
            }
        }

        let mut dynamic = BTreeSet::new();
        for set in g.per_account_live.values() {
            // 非 Gemini(Claude/GPT-OSS)只给开了开关的号接,不进对外目录(要列就走 agy_extra_models)
            for m in set.iter().filter(|m| !is_non_gemini_model(m)) {
                dynamic.insert(m.clone());
            }
        }
        for m in &g.extra_models {
            dynamic.insert(m.clone());
        }

        for m in dynamic {
            if seen.insert(m.clone()) {
                ordered.push(m);
            }
        }
        ordered
    }

    /// 校验该模型是否在网关允许的 Gemini 目录中。
    pub fn is_model_supported(&self, requested_model: &str) -> bool {
        let norm = normalize_model_id(requested_model);
        if norm.is_empty() || norm.ends_with("-disabled") {
            return false;
        }
        if DEFAULT_GEMINI_MODELS.contains(&norm.as_str()) {
            return true;
        }
        let g = self.inner.read().unwrap_or_else(|p| p.into_inner());
        if g.extra_models.iter().any(|m| m == &norm) {
            return true;
        }
        if !is_non_gemini_model(&norm) && g.per_account_live.values().any(|s| s.contains(&norm)) {
            return true;
        }
        false
    }

    /// 调度选号前置过滤:判断指定 `account` 是否支持请求的 `model`。
    pub fn account_supports_model(&self, account: &Account, requested_model: &str) -> bool {
        let norm = normalize_model_id(requested_model);
        if norm.is_empty() || norm.ends_with("-disabled") {
            return false;
        }

        // 1. 管理员在账号上显式配了 model_allowlist 白名单时优先遵守(与 AccountModelsDialog 逐项勾选语义 1:1 对齐)
        if !gw_core::account::model_allowlist_allows(account, &norm) {
            return false;
        }

        // 1b. Claude / GPT-OSS 只给显式开了开关、走官方 agy 的号(见 NON_GEMINI_PREFIXES)
        if is_non_gemini_model(&norm) && !account_claude_enabled(account) {
            return false;
        }

        // 2. 若该账号已启动过并拿到了真实 availableModels,精确核验!
        //    (普通 Pro 号只有 3.8-flash,当请求 gemini-4-* 时立即返回 false 跳过该号)
        let g = self.inner.read().unwrap_or_else(|p| p.into_inner());
        if let Some(live) = g.per_account_live.get(&account.account_id) {
            if let Some(prefix) = family_prefix_for_alias(&norm) {
                return live.contains(&norm) || live.iter().any(|m| m.starts_with(prefix));
            }
            return live.contains(&norm);
        }
        drop(g);

        // 3. 若账号尚未懒启动,检查导入或历史回写携带的 extra.available_models(若有)
        if let Some(arr) = account
            .extra
            .get("available_models")
            .and_then(Value::as_array)
        {
            let static_models: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(normalize_model_id)
                .collect();
            if !static_models.is_empty() {
                if let Some(prefix) = family_prefix_for_alias(&norm) {
                    return static_models
                        .iter()
                        .any(|m| m == &norm || m.starts_with(prefix));
                }
                return static_models.iter().any(|m| m == &norm);
            }
        }

        // 4. 冷启动兜底:尚未拿到 available_models 时,标明为 Pro / Free 的账号不接 Ultra 专属 Gemini 4 模型,
        //    确保刚重启容器后的首笔 Gemini 4 请求即刻直达 Ultra 号。
        if is_ultra_only_gemini_model(&norm) {
            if let Some(plan) = account.extra.get("plan_type").and_then(Value::as_str) {
                let p = plan.trim();
                if p.eq_ignore_ascii_case("pro") || p.eq_ignore_ascii_case("free") {
                    return false;
                }
            }
        }

        true
    }
}

/// 去掉客户端可能携带的 `models/` 前缀并转小写。
pub fn normalize_model_id(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix("models/").unwrap_or(trimmed);
    stripped.to_ascii_lowercase()
}

/// 根据请求体 `model`、`thinking`、`output_config.effort` / `reasoning_effort` 解析最终上游模型与推理档位。
pub fn resolve_model_and_thought_level(body: &Value) -> ResolvedModelSpec {
    let raw_model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("gemini-3.8-flash");
    let norm = normalize_model_id(raw_model);

    let thinking_disabled = body
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|ty| ty.eq_ignore_ascii_case("disabled"));

    let explicit_effort = extract_requested_effort(body, thinking_disabled);

    // 家族别名折叠:
    // - 3 档家族(gemini-3.8-flash / gemini-4-carbon / gemini-4-argon)→ -{low|medium|high}(默认 -high)
    // - 4 档家族(gemini-4-hydrogen / gemini-4-neon / gemini-helium)→ -{low|medium|high|xhigh}(默认 -high,xhigh/max 直达 -xhigh)
    let upstream_model = match norm.as_str() {
        "" | "gemini-3.8-flash" => map_three_tier("gemini-3.8-flash", explicit_effort.as_deref()),
        "gemini-4-carbon" => map_three_tier("gemini-4-carbon", explicit_effort.as_deref()),
        "gemini-4-argon" => map_three_tier("gemini-4-argon", explicit_effort.as_deref()),
        "claude-opus-5-5" | "claude-sonnet-5-5" => map_three_tier(&norm, explicit_effort.as_deref()),
        f if FOUR_TIER_FAMILIES.contains(&f) => map_four_tier(f, explicit_effort.as_deref()),
        _ => norm,
    };

    // 若上游模型名本身已钉死档位(-low/-medium/-high/-xhigh),无需再额外发 set_config_option
    // (尤其防止显式请求 gemini-4-hydrogen-xhigh 时被泛化的 high 档位反向覆盖降级!);
    // 对不带后缀的多档模型(如 gemini-pro-orchestrator / gemini-3-flash)则透传兼容的 thought_level。
    let pinned_tier = upstream_model.ends_with("-low")
        || upstream_model.ends_with("-medium")
        || upstream_model.ends_with("-high")
        || upstream_model.ends_with("-xhigh");
    let thought_level = if pinned_tier {
        None
    } else {
        explicit_effort.map(|lvl| {
            let has_xhigh = FOUR_TIER_FAMILIES.iter().any(|f| upstream_model.starts_with(f));
            if lvl == "xhigh" && !has_xhigh {
                "high".to_string()
            } else {
                lvl
            }
        })
    };

    ResolvedModelSpec {
        upstream_model,
        thought_level,
        emit_thinking: !thinking_disabled,
    }
}

fn map_three_tier(family: &str, effort: Option<&str>) -> String {
    match effort {
        Some("low") => format!("{family}-low"),
        Some("medium") => format!("{family}-medium"),
        _ => format!("{family}-high"),
    }
}

fn extract_requested_effort(body: &Value, thinking_disabled: bool) -> Option<String> {
    if thinking_disabled {
        return Some("low".to_string());
    }

    // 1. Anthropic Claude 4.6+ output_config.effort / OpenAI reasoning_effort
    let raw_str = body
        .get("output_config")
        .and_then(|o| o.get("effort"))
        .and_then(Value::as_str)
        .or_else(|| body.get("reasoning_effort").and_then(Value::as_str))
        .or_else(|| {
            body.get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str)
        });

    if let Some(e) = raw_str {
        return match e.trim().to_ascii_lowercase().as_str() {
            "minimal" | "low" => Some("low".to_string()),
            "medium" => Some("medium".to_string()),
            "high" => Some("high".to_string()),
            "max" | "xhigh" => Some("xhigh".to_string()),
            _ => None,
        };
    }

    // 2. Anthropic thinking.budget_tokens 数值折算 / adaptive 档位
    if let Some(thinking_obj) = body.get("thinking") {
        if let Some(budget) = thinking_obj.get("budget_tokens").and_then(Value::as_u64) {
            return Some(if budget <= 1024 {
                "low".to_string()
            } else if budget <= 8192 {
                "medium".to_string()
            } else if budget >= 32_000 {
                "xhigh".to_string()
            } else {
                "high".to_string()
            });
        }
        if let Some(ty) = thinking_obj.get("type").and_then(Value::as_str) {
            if ty.eq_ignore_ascii_case("enabled") || ty.eq_ignore_ascii_case("adaptive") {
                return Some("high".to_string());
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn 超上下文文案保持官方原文前缀_客户端据此自动压缩() {
        let m = context_too_long_message(243_456, context_limit_for("gemini-3.8-flash-high"));
        assert!(m.starts_with("prompt is too long: 243456 tokens > 240000 maximum"));
        assert!(m.contains("240k"));
        let m = context_too_long_message(463_456, context_limit_for("gemini-4-carbon"));
        assert!(m.starts_with("prompt is too long: 463456 tokens > 450000 maximum"));
        assert!(m.contains("450k"));
        assert_eq!(context_limit_for("gemini-4-argon-medium"), 450_000);
        assert_eq!(context_limit_for("gemini-3.8-flash"), 240_000);
    }

    #[test]
    fn claude_与_gemini4_同档上下文上限_gpt_oss_不变() {
        for m in ["claude-opus-5-5", "claude-sonnet-5-5-high", " Claude-Opus-5-5-low "] {
            assert_eq!(context_limit_for(m), 450_000, "{m}");
            assert_eq!(upstream_context_limit_for(m), 500_000, "{m}");
        }
        assert_eq!(upstream_context_limit_for("gemini-4-neon-high"), 500_000);
        assert_eq!(context_limit_for("gpt-oss-120b-medium"), 240_000);
        assert_eq!(upstream_context_limit_for("gpt-oss-120b-medium"), 250_000);
        let m = context_too_long_message(512_345, upstream_context_limit_for("claude-opus-5-5-high"));
        assert!(m.starts_with("prompt is too long: 512345 tokens > 500000 maximum"));
    }

    #[test]
    fn 别名按推理强度精确映射且分账号过滤高阶模型() {
        let s1 = resolve_model_and_thought_level(&json!({
            "model": "gemini-3.8-flash",
            "output_config": { "effort": "medium" }
        }));
        assert_eq!(s1.upstream_model, "gemini-3.8-flash-medium");
        assert!(s1.emit_thinking);

        let s2 = resolve_model_and_thought_level(&json!({
            "model": "models/gemini-3.8-flash",
            "thinking": { "type": "disabled" }
        }));
        assert_eq!(s2.upstream_model, "gemini-3.8-flash-low");
        assert!(!s2.emit_thinking);

        // Gemini 4 家族别名与 xhigh 档位防覆盖验证
        let s_carb = resolve_model_and_thought_level(&json!({
            "model": "gemini-4-carbon",
            "reasoning_effort": "medium"
        }));
        assert_eq!(s_carb.upstream_model, "gemini-4-carbon-medium");
        assert_eq!(s_carb.thought_level, None);

        let s_hyd_max = resolve_model_and_thought_level(&json!({
            "model": "gemini-4-hydrogen",
            "output_config": { "effort": "max" }
        }));
        assert_eq!(s_hyd_max.upstream_model, "gemini-4-hydrogen-xhigh");
        assert_eq!(s_hyd_max.thought_level, None);

        let s_hyd_explicit = resolve_model_and_thought_level(&json!({
            "model": "gemini-4-hydrogen-xhigh",
            "thinking": { "type": "enabled", "budget_tokens": 16000 }
        }));
        assert_eq!(s_hyd_explicit.upstream_model, "gemini-4-hydrogen-xhigh");
        assert_eq!(s_hyd_explicit.thought_level, None);

        // 用户 11-19 定:不许客户端借 fast 模式(Claude Code /fast 的 speed:"fast"、fast-mode beta 头)
        // 改变 agy 侧的模型或档位 —— 网关只读 model/thinking/output_config/reasoning*,speed 一律忽略,
        // 不会落到 3.8 Flash(agy 目录里标 Fast 的模型)或更低档。
        for model in ["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen-high"] {
            let plain = resolve_model_and_thought_level(&json!({"model": model}));
            let fast = resolve_model_and_thought_level(&json!({"model": model, "speed": "fast"}));
            assert_eq!(plain, fast, "speed:fast 不得改变 {model} 的解析结果");
            assert!(!fast.upstream_model.contains("flash"), "{}", fast.upstream_model);
        }

        // neon(11-19 新模型):不带档位 → -high(agy 目录默认);effort 直达对应档。
        for (body, want) in [
            (json!({"model": "gemini-4-neon"}), "gemini-4-neon-high"),
            (json!({"model": "gemini-4-neon", "thinking": {"type": "adaptive"}}), "gemini-4-neon-high"),
            (json!({"model": "gemini-4-neon", "reasoning_effort": "low"}), "gemini-4-neon-low"),
            (json!({"model": "gemini-4-neon", "output_config": {"effort": "medium"}}), "gemini-4-neon-medium"),
            (json!({"model": "gemini-4-neon", "output_config": {"effort": "max"}}), "gemini-4-neon-xhigh"),
            (json!({"model": "gemini-4-neon", "thinking": {"type": "disabled"}}), "gemini-4-neon-low"),
            (json!({"model": "gemini-4-neon-xhigh", "reasoning_effort": "low"}), "gemini-4-neon-xhigh"),
        ] {
            let s = resolve_model_and_thought_level(&body);
            assert_eq!(s.upstream_model, want, "{body}");
            assert_eq!(s.thought_level, None, "{body}");
        }

        let cat = AgyModelCatalog::default();
        cat.record_account_live_models(
            "acc-basic",
            &[
                "gemini-3.8-flash-high".into(),
                "gemini-3.8-flash-medium".into(),
                "gemini-3.8-flash-low".into(),
                "gemini-2.5-pro-disabled".into(),
            ],
        );
        cat.record_account_live_models(
            "acc-gem4",
            &[
                "gemini-3.8-flash-high".into(),
                "gemini-4-carbon-high".into(),
                "gemini-4-argon-high".into(),
                "gemini-4-hydrogen-xhigh".into(),
            ],
        );

        let all = cat.supported_models();
        assert!(all.contains(&"gemini-4-hydrogen-xhigh".to_string()));
        assert!(all.contains(&"gemini-4-hydrogen".to_string()));
        assert!(!all.iter().any(|m| m.ends_with("-disabled")));

        let basic_acc = Account {
            account_id: "acc-basic".into(),
            provider: "agy".into(),
            max_concurrency: 5,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::new(),
        };
        let gem4_acc = Account {
            account_id: "acc-gem4".into(),
            ..basic_acc.clone()
        };

        assert!(!cat.account_supports_model(&basic_acc, "gemini-4-hydrogen-xhigh"));
        assert!(!cat.account_supports_model(&basic_acc, "gemini-4-hydrogen"));
        assert!(cat.account_supports_model(&gem4_acc, "gemini-4-hydrogen-xhigh"));
        assert!(cat.account_supports_model(&gem4_acc, "gemini-4-hydrogen"));
        assert!(cat.account_supports_model(&gem4_acc, "gemini-4-carbon"));
        // 目录里没有 neon 的号不接 neon 别名;有 neon 分档的号自动获得 gemini-4-neon 别名。
        assert!(!cat.account_supports_model(&gem4_acc, "gemini-4-neon"));
        cat.record_account_live_models(
            "acc-gem4",
            &["gemini-4-hydrogen-xhigh".into(), "gemini-4-neon-high".into(), "gemini-4-neon-xhigh".into()],
        );
        assert!(cat.account_supports_model(&gem4_acc, "gemini-4-neon"));
        assert!(cat.account_supports_model(&gem4_acc, "gemini-4-neon-xhigh"));
        assert!(cat.supported_models().contains(&"gemini-4-neon".to_string()));
        assert!(cat.account_supports_model(&basic_acc, "gemini-3.8-flash"));

        // 冷启动 Pro 号过滤 Ultra 模型验证
        let mut cold_pro_extra = BTreeMap::new();
        cold_pro_extra.insert("plan_type".into(), json!("Pro"));
        let cold_pro = Account {
            account_id: "acc-cold-pro".into(),
            extra: cold_pro_extra,
            ..basic_acc.clone()
        };
        let mut cold_ultra_extra = BTreeMap::new();
        cold_ultra_extra.insert("plan_type".into(), json!("Ultra"));
        let cold_ultra = Account {
            account_id: "acc-cold-ultra".into(),
            extra: cold_ultra_extra,
            ..basic_acc
        };
        assert!(!cat.account_supports_model(&cold_pro, "gemini-4-carbon-high"));
        assert!(!cat.account_supports_model(&cold_pro, "gemini-4-hydrogen"));
        assert!(cat.account_supports_model(&cold_pro, "gemini-3.8-flash-high"));
        assert!(cat.account_supports_model(&cold_ultra, "gemini-4-hydrogen-xhigh"));
        assert!(cat.account_supports_model(&cold_ultra, "gemini-4-argon"));
    }

    /// 2026-11-21:反重力的 Claude / GPT-OSS 只给开了 `agy_claude` 且走官方 agy 的号;
    /// 其他号、协议模式号一律不接,对外目录也不列,Gemini 行为不变。
    #[test]
    fn claude_models_only_for_opted_in_accounts() {
        let cat = AgyModelCatalog::default();
        let live: Vec<String> = [
            "gemini-3.8-flash-high", "gemini-4-argon-high",
            "claude-opus-5-5-high", "claude-opus-5-5-low", "claude-sonnet-5-5-medium", "gpt-oss-120b-medium",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for id in ["acc-off", "acc-wire", "acc-acp"] {
            cat.record_account_live_models(id, &live);
        }
        let mk = |id: &str, extra: Vec<(&str, Value)>| Account {
            account_id: id.into(),
            provider: "agy".into(),
            max_concurrency: 5,
            disabled: false,
            created_at: 0,
            extra: extra.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        };
        let off = mk("acc-off", vec![("agy_driver", json!("acp"))]);
        let wire = mk("acc-wire", vec![("agy_claude", json!(true)), ("agy_driver", json!("wire2"))]);
        let acp = mk("acc-acp", vec![("agy_claude", json!(true)), ("agy_driver", json!("acp"))]);

        for m in ["claude-opus-5-5-high", "claude-opus-5-5", "claude-sonnet-5-5", "gpt-oss-120b-medium"] {
            assert!(!cat.account_supports_model(&off, m), "没开开关不接 {m}");
            assert!(cat.account_supports_model(&wire, m), "开关+协议模式的号接 {m}");
            assert!(cat.account_supports_model(&acp, m), "开关+官方 agy 的号接 {m}");
        }
        assert!(!cat.account_supports_model(&acp, "claude-sonnet-5-5-high"), "目录里没有的档位不接");
        for acc in [&off, &wire, &acp] {
            assert!(cat.account_supports_model(acc, "gemini-4-argon"), "Gemini 不受影响");
        }
        let listed = cat.supported_models();
        assert!(!listed.iter().any(|m| is_non_gemini_model(m)), "对外目录不列 Claude: {listed:?}");
        assert!(!cat.is_model_supported("claude-opus-5-5-high"));
        cat.set_extra_models(vec!["claude-opus-5-5-high".into()]);
        assert!(cat.supported_models().contains(&"claude-opus-5-5-high".to_string()), "热配置显式加了才列");

        for (body, want) in [
            (json!({"model": "claude-opus-5-5"}), "claude-opus-5-5-high"),
            (json!({"model": "claude-opus-5-5", "output_config": {"effort": "medium"}}), "claude-opus-5-5-medium"),
            (json!({"model": "claude-sonnet-5-5", "reasoning_effort": "low"}), "claude-sonnet-5-5-low"),
            (json!({"model": "claude-sonnet-5-5-medium"}), "claude-sonnet-5-5-medium"),
        ] {
            assert_eq!(resolve_model_and_thought_level(&body).upstream_model, want, "{body}");
        }
    }

    /// 2026-12-18 谷歌发布 Gemini Helium(官方模型 ID `gemini-helium`,与 Gemini 4 Hydrogen 同价同档):
    /// agy 号目录里只有带档位的 4 个 ID,不带档位的名字由网关按 effort 选档 —— 规则与 `gemini-4-neon` 完全一致。
    #[test]
    fn helium_家族别名按推理强度选档_上下文按_gemini4_档_且非_ultra_独占() {
        // 默认目录(/v1/models 冷启动即列)含 5 个 helium 名字:家族别名 + 4 个档位。
        let listed = AgyModelCatalog::default().supported_models();
        for m in [
            "gemini-helium",
            "gemini-helium-xhigh",
            "gemini-helium-high",
            "gemini-helium-medium",
            "gemini-helium-low",
        ] {
            assert!(listed.contains(&m.to_string()), "默认目录缺 {m}: {listed:?}");
        }

        // 不带档位 → -high(与 neon 同一套规则);effort 直达对应档;带档位名原样。
        for (body, want) in [
            (json!({"model": "gemini-helium"}), "gemini-helium-high"),
            (json!({"model": "gemini-helium", "thinking": {"type": "adaptive"}}), "gemini-helium-high"),
            (json!({"model": "gemini-helium", "reasoning_effort": "low"}), "gemini-helium-low"),
            (json!({"model": "gemini-helium", "output_config": {"effort": "medium"}}), "gemini-helium-medium"),
            (json!({"model": "gemini-helium", "output_config": {"effort": "max"}}), "gemini-helium-xhigh"),
            (json!({"model": "gemini-helium", "thinking": {"type": "disabled"}}), "gemini-helium-low"),
            (json!({"model": "gemini-helium-xhigh", "reasoning_effort": "low"}), "gemini-helium-xhigh"),
        ] {
            let s = resolve_model_and_thought_level(&body);
            assert_eq!(s.upstream_model, want, "{body}");
            assert_eq!(s.thought_level, None, "{body}");
        }

        // 上下文上限按 Gemini 4 档(对外 450k / 拦截 500k)。
        for m in ["gemini-helium", "gemini-helium-high", "gemini-helium-xhigh", " Gemini-Helium-Low "] {
            assert_eq!(context_limit_for(m), 450_000, "{m}");
            assert_eq!(upstream_context_limit_for(m), 500_000, "{m}");
        }

        // PRO / G1-PLUS 号的目录里也有 helium:绝不能算进 Ultra 专属(否则冷启动会把 Pro 号误判成不支持)。
        for m in ["gemini-helium", "gemini-helium-high", "gemini-helium-xhigh"] {
            assert!(!is_ultra_only_gemini_model(m), "{m}");
        }

        // 目录里有 helium 分档的号自动获得家族别名;目录里没有的号不接。
        let cat = AgyModelCatalog::default();
        cat.record_account_live_models(
            "acc-helium",
            &["gemini-3.8-flash-high".into(), "gemini-helium-high".into(), "gemini-helium-low".into()],
        );
        let acc = Account {
            account_id: "acc-helium".into(),
            provider: "agy".into(),
            max_concurrency: 5,
            disabled: false,
            created_at: 0,
            extra: BTreeMap::new(),
        };
        assert!(cat.account_supports_model(&acc, "gemini-helium"));
        assert!(cat.account_supports_model(&acc, "gemini-helium-high"));
        assert!(!cat.account_supports_model(&acc, "gemini-helium-medium"), "目录里没有的档位不接");
    }
}
