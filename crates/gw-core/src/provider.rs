//! Provider trait —— 新增上游只需实现它(借鉴 ALLinOne 的"扩展一处")。
//!
//! 关键设计:**内部 IR = Anthropic Messages**(不是 OpenAI)。
//! 主链路 Claude Code(Anthropic)→ claude-all-in-one → 上游(Kiro / claude-subprocess /
//! claude-dario)全程 Anthropic 家族,近乎零转换,保住 thinking 签名透传与
//! cache_read 计费。见 docs/ARCHITECTURE.md §3.1。
//!
//! ## 流模型(对抗审查 H2/H3 后定稿)
//!
//! `chat()` 永远返回一个事件流 [`ChatStream`],其 Item 是 [`StreamItem`]:
//! - `Sse(SseEvent)`:转发给客户端的 Anthropic SSE 事件(线缆协议)。
//! - `Usage(ChatUsage)`:**结构化终结用量**(含 cache_read),provider 解析
//!   上游时顺手交出,gw-app 直接拿去计费,无需 re-parse SSE JSON。
//!
//! 流式 vs 非流式是 **gw-app 的关注点**:provider 一律产流,gw-app 对非流式
//! 请求折叠该流为单个 Anthropic Messages 响应(折叠逻辑只写一次)。
//!
//! ## 重试与 committed 状态(H1)
//!
//! 「首字节是否已写出给客户端」由 **gw-app 转发层**跟踪,不是 provider/错误
//! 的职责。[`UpstreamError`] 只表达"上游发生了什么";能否透明重试由 gw-app
//! 结合 committed 状态 + [`crate::error::UpstreamErrorKind`] 决定。

use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures::Stream;

use crate::account::{Account, FieldSpec};
use crate::error::{UpstreamError, UpstreamErrorKind};
use crate::model::ModelInfo;

/// 一次对话请求(Anthropic-native)。
///
/// `body` 保留客户端原始 Anthropic Messages JSON,**是唯一权威源**;provider
/// 内部按需转换为上游格式。`model` / `stream` 仅为从 body 解析出的便捷副本,
/// 出现分歧时以 `body` 为准(切勿在构造后单独改 model/stream 而不改 body)。
#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    /// 对外模型 id(便捷副本,权威在 `body["model"]`)。
    pub model: String,
    /// 是否流式(便捷副本,权威在 `body["stream"]`)。
    pub stream: bool,
    /// 原始 Anthropic 请求体(权威源,provider 负责转换为上游格式)。
    pub body: serde_json::Value,
    /// 客户端明确请求的逐轮/思考绑定控制 beta;不进入 JSON 请求体或会话亲和键。
    anthropic_beta: Option<String>,
    /// 网关元数据:下游标注的终端用户(`x-gw-end-user`,已清洗;没带 = 空串)。
    pub end_user: String,
    /// 已认证客户 key 的命名空间，用于隔离本地会话状态，不进上游报文。
    pub client_scope: String,
}

impl ChatRequest {
    pub fn from_anthropic_body(body: serde_json::Value) -> Self {
        let model = body
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .to_string();
        let stream = body
            .get("stream")
            .and_then(|s| s.as_bool())
            .unwrap_or(false);
        Self {
            model,
            stream,
            body,
            anthropic_beta: None,
            end_user: String::new(),
            client_scope: String::new(),
        }
    }

    /// 用新请求体构造续轮请求，保留原请求的网关元数据。
    pub fn with_body(&self, body: serde_json::Value) -> Self {
        Self {
            anthropic_beta: self.anthropic_beta.clone(),
            end_user: self.end_user.clone(),
            client_scope: self.client_scope.clone(),
            ..Self::from_anthropic_body(body)
        }
    }

    pub fn set_anthropic_beta<'a>(&mut self, values: impl IntoIterator<Item = &'a str>) {
        self.anthropic_beta = control_beta_header(values);
    }

    pub fn anthropic_beta(&self) -> Option<&str> {
        self.anthropic_beta.as_deref()
    }
}

/// 只恢复已知的逐轮与思考绑定协议开关,不从客户端引入计费、长上下文或未知 beta。
/// 缺失时不补;兼容逗号分隔与重复 HTTP 头,保留首次出现顺序。
pub fn control_beta_header<'a>(values: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut selected = Vec::new();
    for beta in values.into_iter().flat_map(|v| v.split(',')).map(str::trim) {
        if matches!(
            beta,
            "mid-conversation-system-2026-04-07"
                | "per-turn-control-2026-07-01"
                | "thinking-binding-controls-2026-08-01"
        ) && !selected.contains(&beta)
        {
            selected.push(beta);
        }
    }
    (!selected.is_empty()).then(|| selected.join(","))
}

/// 一个 SSE 事件(Anthropic 流式协议)。
///
/// `event` 是 SSE 的事件名(如 `message_start` / `content_block_delta`),
/// `data` 是其 JSON 负载。worker 据此序列化为 `event: ...\ndata: ...\n\n`。
#[derive(Debug, Clone)]
pub struct SseEvent {
    pub event: String,
    pub data: serde_json::Value,
}

impl SseEvent {
    pub fn new(event: impl Into<String>, data: serde_json::Value) -> Self {
        Self {
            event: event.into(),
            data,
        }
    }

    /// 序列化为 SSE 线缆格式。
    ///
    /// 返回 `Err` 表示 `data` 无法序列化(理论上 `Value` 不会失败,但**不静默
    /// 吞错**——审查 M4:旧实现 `unwrap_or_default()` 会发出语法合法却语义损坏的
    /// `data: ` 空帧。调用方应把序列化失败当作内部错误处理)。
    pub fn to_wire(&self) -> Result<String, serde_json::Error> {
        let data = serde_json::to_string(&self.data)?;
        Ok(format!("event: {}\ndata: {}\n\n", self.event, data))
    }
}

/// 一次调用的结构化终结用量(计费一等公民,H2)。
///
/// provider 在解析上游流时产出(Kiro 的权威 usage 在末个事件;subprocess 在
/// `result` 事件;dario 在 message_delta)。gw-app 据此组装 store 的 UsageRecord,
/// 无需重新解析已转好的 Anthropic SSE JSON。
// 注:含 f64(metering_credit)故不能 derive Eq;PartialEq 足够(assert_eq/比较用)。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    /// 真:上游 `tokenUsageEvent.cacheReadInputTokens`——真号在 Kiro 服务端的**真实** prefix
    /// cache 命中(诊断/优化用,**不参与上报计费**;非 Kiro provider 恒 0)。
    pub real_cache_read_tokens: u64,
    /// credit:Kiro `meteringEvent.usage`——本次请求真号的**真实积分消耗**(诊断/优化用,
    /// 反映 Kiro 服务端有没有应用缓存折扣;非 Kiro provider 恒 0.0)。
    pub metering_credit: f64,
}

/// 单次原生 Responses 请求的静默降智与安全缓冲诊断摘要（Codex 渠道采集）。
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NativeDiagnostics {
    pub reasoning_output_tokens: Option<u64>,
    pub safety_buffering: Option<bool>,
    pub sb_engaged: u32,
    pub sb_reasons: Option<String>,
    pub service_tier: Option<String>,
    pub effort_req: Option<String>,
    pub effort_resp: Option<String>,
    pub rerouted: bool,
    pub tps: Option<f64>,
    pub incomplete_reason: Option<String>,
    pub is_user_risk: bool,
    pub is_zero_reasoning_collapse: bool,
    /// 本次请求是否拿到了可观测终态或明确降智/缓冲信号（区分“正常无命中”与“断连/取消/无观测数据”）。
    #[serde(default)]
    pub observed_terminal: bool,
    /// 明确的模型拒答信号（来自 `response.refusal.*`、输出块 `type: "refusal"` 或 `incomplete_details.reason == "content_filter"`）。
    #[serde(default)]
    pub refusal_reason: Option<String>,
}

/// 被动读取的额度快照:provider 手里已有的一份额度,连同它**当初从上游拿到的时刻**。
///
/// 见 [`Provider::quota_is_passive`]。`observed_at` 不是「读取时刻」而是「上游查询时刻」——
/// worker 拿它判断能不能据此提前解除额度冷却(快照早于冷却开始就不能用,否则旧快照里的
/// 「还有余量」会把刚用满的号放出来)。
#[derive(Debug, Clone)]
pub struct QuotaSnapshot {
    pub quota: AccountQuota,
    pub observed_at: std::time::SystemTime,
}

/// 账号配额(积分/额度)只读快照。`getUsageLimits` 这类接口产出,admin 账号页展示
/// "已用 / 上限 / 剩余"。非 Kiro provider 可不实现(默认 `None`)。
///
/// `used`/`limit` 用浮点:Kiro 的 Credit 配额带小数(如 10236.75)。`remaining`
/// `= limit - used`,**可为负**(账号允许超额,负值=已超出多少 Credits,不再 clamp)。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AccountQuota {
    /// 已用额度(Credits)。
    pub used: f64,
    /// 额度上限(base limit)。
    pub limit: f64,
    /// 剩余额度 = limit - used(**可为负**:账号允许超额,负值=已超出多少 Credits)。
    pub remaining: f64,
    /// 已用百分比(0–100+,可超 100 表示已进入 overage)。
    pub percent_used: f64,
    /// 订阅/单位标签(如 "KIRO PRO"),admin 悬浮展示,可空。
    pub currency: Option<String>,
    /// 多窗口利用率(如 Anthropic/Claude OAuth 的 5h / 7d 滚动窗口)。**空 = 基于积分的
    /// provider(Kiro)**,前端走 remaining/limit 显示;非空则前端逐窗口渲染利用率%。
    /// Anthropic 不给积分上限,用 OAuth 用量接口或聊天响应头中的利用率填充。
    pub windows: Vec<QuotaWindow>,
    /// Claude 重置卡只读快照；None = 未查询到，不等于没有卡。
    pub reset_cards: Option<ResetCards>,
    /// 超额(on-demand / usage-based)额度快照。`None` = 该 provider 无此概念或未查到。
    /// 与 `used`/`limit`(**套餐内**额度)是两笔独立的账:套餐用尽后才开始吃超额。
    pub on_demand: Option<OnDemandQuota>,
    /// **账号档位**(`"FREE"` / `"PAID"` / provider 自己的档位名)。`None` = 该 provider
    /// 判不出来 / 未查到。
    ///
    /// ## 为什么要独立于 [`Self::currency`]
    ///
    /// `currency` 是**展示标签**,但 worker 的档位回填一直拿它当档位用
    /// (`backfill_subscription_title(account_id, q.currency)`)—— 对 kiro 成立
    /// (那边 currency 装的就是 `"KIRO PRO"` 这类档位名),对 cursor **不成立**:
    /// gw-cursor 写死 `currency = "USD"`,于是每个 cursor 号的 `subscription_title`
    /// 都被填成字符串 `"USD"`。后果有三条,2026-08-17 一次性暴露:
    ///
    /// 1. 档位在后台**完全看不出来** —— 号被上游降级成 FREE 也不显示;
    /// 2. `warm_subscription_titles` 只补「缺这个字段」的号,填了 `"USD"` 就**永不复查**;
    /// 3. 判付费的地方用的是「`subscription_title` 存在且不含 FREE」——`"USD"` 不含 FREE,
    ///    于是**降级号仍被当付费号**,继续被派发它已经没权限的模型。
    ///
    /// 那天三个新号在 20 分钟内被降级成 FREE,症状是 grok 先 `ModelNotAvailable`、
    /// composer 随后也不可用,而后台额度栏一片空白(FREE 的 `planUsage` 没有
    /// `includedSpend`/`limit`)——没有这个字段就只能靠翻上游报文才看得出是降级。
    pub plan_tier: Option<String>,
    /// **可用重置卡张数**(Codex `wham/usage` 的 `rate_limit_reset_credits.available_count`)。
    /// 一张卡清空该号的 5h/周窗口。`None` = 该 provider 无此概念或上游没给。
    pub reset_credits: Option<i64>,
}

/// 用一张重置卡的结果(上游原样回传)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetCreditOutcome {
    /// 上游结果码:`reset`(已重置)/ `nothing_to_reset`(窗口本来就没用)/
    /// `no_credit`(没卡)/ `already_redeemed`(同一请求号已兑过)。未知值原样保留。
    pub code: String,
    /// 实际被清空的窗口数。
    pub windows_reset: i64,
}

/// 超额(on-demand / usage-based pricing)额度快照。
///
/// Cursor 侧对应 `DashboardService/GetHardLimit`(开关 + 上限)与
/// `GetCurrentPeriodUsage.spendLimitUsage`(本账期已用超额)。金额统一**美元**口径
/// (上游 `hard_limit` 是美元整数、`spendLimitUsage` 是美分,已在 provider 内换算)。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OnDemandQuota {
    /// 是否已开启超额。上游 `no_usage_based_allowed` 取反。
    pub enabled: bool,
    /// 超额上限(美元)。`None` = 未开启或上游未给。
    ///
    /// 上游用 i32 上限(2147483647)表示「不限额」,provider 侧归一为
    /// [`Self::unlimited`] = true 且此字段为 `None`,避免把哨兵值当真额度显示。
    pub limit: Option<f64>,
    /// 本账期已用超额(美元)。上游零值字段缺省,故 `0.0` 是正常值而非「未知」。
    pub used: f64,
    /// 是否「不限额」(上游哨兵值 i32::MAX)。
    pub unlimited: bool,
}

/// 单个用量窗口(5h / 7d 等滚动窗口的利用率快照)。
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct QuotaWindow {
    /// 窗口标签,如 `"5h"` / `"7d"`。
    pub label: String,
    /// 已用利用率(0–100+,可超 100 表示已进入 overage)。
    pub percent_used: f64,
    /// 该窗口重置的 unix 秒(可空;Anthropic 只给统一的 `reset`,各窗口共用)。
    pub reset_at: Option<i64>,
    /// 窗口长度(秒)。`reset_at - window_secs` = 本窗口起点,admin 据此统计窗口内用量。
    /// `None` = provider 没声明(前端不做窗口折算)。
    #[serde(default)]
    pub window_secs: Option<i64>,
    /// 本窗口额度管哪些模型(落库模型名前缀,如 `gemini-`)。空 = 未声明。
    #[serde(default)]
    pub model_prefixes: Vec<String>,
    /// 在 `model_prefixes` 里再排除的前缀(如 Pro 号 Gemini 池不含有独立额度的 argon)。
    #[serde(default)]
    pub exclude_prefixes: Vec<String>,
    /// 上游实际观测时间，不是页面读取缓存的时间。
    #[serde(default)]
    pub observed_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct ResetCards {
    pub eligible: bool,
    pub ineligible_reason: Option<String>,
    pub checked_at: i64,
    #[serde(default)]
    pub next_grant_id: Option<String>,
    pub grants: Vec<ResetGrant>,
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct ResetGrant {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub clears: Vec<String>,
    pub label: Option<String>,
    pub resets_left: u32,
    pub starts_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub paused: bool,
    pub usable_now: bool,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct ResetCardRequest {
    pub confirmed: bool,
    pub grant_id: String,
    pub request_id: String,
}

impl ResetCardRequest {
    pub fn validate(&self) -> Result<(), &'static str> {
        let valid = |s: &str| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        };
        if !self.confirmed || !valid(&self.grant_id) || !valid(&self.request_id) {
            return Err("须确认使用，并提供有效的 grant_id 与 request_id");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct ResetCardResult {
    pub result: String,
}

impl AccountQuota {
    /// 由已用/上限构造,自动算 remaining(**不 clamp**:超额时为负,反映已超出多少)与 percent。
    pub fn from_used_limit(used: f64, limit: f64) -> Self {
        let remaining = limit - used;
        let percent_used = if limit > 0.0 {
            used / limit * 100.0
        } else {
            0.0
        };
        Self {
            used,
            limit,
            remaining,
            percent_used,
            currency: None,
            windows: Vec::new(),
            reset_cards: None,
            on_demand: None,
            plan_tier: None,
            reset_credits: None,
        }
    }

    /// 由多窗口利用率构造(Anthropic OAuth/Max:5h/7d 只给利用率%,无积分上限)。
    /// 积分字段(used/limit/remaining)留 0;`percent_used` 取各窗口最大值作单值摘要,
    /// `windows` 承载逐窗口明细供前端渲染。
    pub fn from_windows(windows: Vec<QuotaWindow>, label: Option<String>) -> Self {
        let percent_used = windows.iter().map(|w| w.percent_used).fold(0.0, f64::max);
        Self {
            used: 0.0,
            limit: 0.0,
            remaining: 0.0,
            percent_used,
            currency: label,
            windows,
            reset_cards: None,
            on_demand: None,
            plan_tier: None,
            reset_credits: None,
        }
    }
}

/// `Provider::chat` 产出的流元素。
#[derive(Debug, Clone)]
pub enum StreamItem {
    /// 转发给客户端的 Anthropic SSE 事件。
    Sse(SseEvent),
    /// 结构化终结用量(gw-app 路由到 UsageSink,不转发客户端)。
    Usage(ChatUsage),
    /// 「上游静默掐流」信号(provider **显式 opt-in** 上报,目前仅 Kiro 发出):
    /// 见过真实上游 payload 之后,底层流在**未收到正常终止事件**的情况下 EOF。
    /// 这是实测的封号前兆(长思考流被掐后 4-20 分钟吃 TEMPORARILY_SUSPENDED)。
    ///
    /// gw-app 收到后**只记录**(请求日志 error_kind=upstream_cut + scheduler 软冷却),
    /// 绝不转发客户端,也绝不进健康/禁用体系。其它 provider 永不发送,行为不变。
    ///
    /// 不能由 worker 的泛型 `None` 推断:provider 可能在底层 EOF 后自己合成
    /// message_stop 收尾(如 Kiro 的 tracker.finish()),把真正的掐流掩盖掉
    /// (codex 对抗评审#1/#3)。
    UpstreamCut,
    /// 「上游还活着但暂时没内容」(provider 显式 opt-in,目前仅 Kiro 新协议的 `kiro:keep_alive`)。
    ///
    /// gw-app 只拿它刷新**上游**空闲计时(不触发静默中止),绝不转发客户端;给客户端的
    /// 保活仍由 worker 按下游静默时长自己发。2026-11-24 起:以前 Kiro 把它当噪声丢掉,
    /// 上游长思考期间只发保活时会被 300s 硬空闲误杀(官方 CLI 3.5.0 把它计入活动)。
    UpstreamKeepAlive,
}

/// Provider::chat 返回的事件流。
///
/// 流正常结束 = `None`;中途上游错误 = `Err(UpstreamError)`(能否重试由
/// gw-app 结合 committed 状态判断,见模块文档 H1)。
pub type ChatStream = Pin<Box<dyn Stream<Item = Result<StreamItem, UpstreamError>> + Send>>;

/// 原生 OpenAI 线缆类型。当前仅支持 Responses，避免经过 Anthropic 中间格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeWire {
    Responses,
}

/// 原生 Responses 请求，body 保留客户端原始 JSON 文本。
#[derive(Debug, Clone)]
pub struct NativeRequest {
    pub wire: NativeWire,
    /// 网关注入的请求级 ID，用于关联实际上游报文与请求日志。
    pub request_id: String,
    pub body: String,
    /// 已由 router/worker 按白名单筛过的客户端请求头。
    pub headers: Vec<(String, String)>,
    pub model: String,
    pub stream: bool,
    /// 网关内部会话隔离作用域（如 authenticated client + group），仅供内部隔离键使用，严禁写入上游线缆头。
    pub session_scope: Option<String>,
}

impl NativeRequest {
    pub fn from_responses_body(
        body: String,
        headers: Vec<(String, String)>,
    ) -> Result<Self, serde_json::Error> {
        let value: serde_json::Value = serde_json::from_str(&body)?;
        let model = value
            .get("model")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_owned();
        let stream = value
            .get("stream")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        Ok(Self {
            wire: NativeWire::Responses,
            request_id: uuid::Uuid::new_v4().to_string(),
            body,
            headers,
            model,
            stream,
            session_scope: None,
        })
    }

    pub fn with_session_scope(mut self, scope: impl Into<String>) -> Self {
        let scope = scope.into();
        self.session_scope = (!scope.trim().is_empty()).then_some(scope);
        self
    }
}

/// 原生 Responses 流元素，上游响应头必须第一个产出。
#[derive(Debug, Clone)]
pub enum NativeItem {
    ResponseHeaders(Vec<(String, String)>),
    Frame(bytes::Bytes),
    Usage(ChatUsage),
}

pub type NativeStream = Pin<Box<dyn Stream<Item = Result<NativeItem, UpstreamError>> + Send>>;

/// 单次调用的上下文(由调度层装配,provider 只读)。
///
/// 携带本次请求选中的账号、会话与缓存亲和 key。account 已由 scheduler 在组内选好。
/// **出口策略**:worker 注入一个绑定源 IP 的 base client,但 provider 可按账号再选出口
/// (如 Kiro 按 `account.extra.proxy` / 全局默认代理解析出专属 client);**同一账号的
/// 刷新/配额/发包应走同一出口**。账号无专属代理时回退 base(进程源 IP)。
/// 客户端 key / usage 归属由 gw-app 持有(provider 只产 [`ChatUsage`] token 数)。
#[derive(Debug, Clone)]
pub struct CallCtx {
    /// 本次选中的账号。
    pub account: Arc<Account>,
    /// 会话标识(用于 conversationId 锚定)。
    pub session_id: String,
    /// 缓存亲和 key(provider 的 cache-hit 模拟据此观测/命中)。
    pub cache_key: String,
}

/// 最优控制调度器的计价模型(按上游标定)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CostModelKind {
    /// Kiro:积分计费,缓存 TTL 约 5 分钟(2026-09-30 标定)。
    #[default]
    Kiro,
    /// Antigravity(谷歌):隐式前缀缓存按号隔离、同号可保持十几分钟;换号还意味着
    /// 「号收到别人生成的历史」的封号风险(2026-12-11 标定)。
    Agy,
}

/// 上游 Provider 抽象。实现此 trait 即可接入一个新上游。
///
/// 线程模型:同一 `Provider` 实例被多请求共享(`Arc<dyn Provider>`),
/// 自身状态应视为不可变;per-request 状态走 [`CallCtx`]。
///
/// **注意**:设备指纹(machineId/UA)是 Kiro 特有概念,不在本 trait 内
/// (subprocess/dario 用 OAuth token + HOME 隔离,无 machineId)。需要的 provider
/// 自行以专属方法暴露。见 [`crate::model::MachineIdentity`](Kiro-only)。
#[async_trait]
pub trait Provider: Send + Sync {
    /// 读取托管管理器已经观察到的账号异常，不发上游探针。
    async fn account_issue_events(
        &self,
        _accounts: &[Arc<Account>],
    ) -> Vec<(String, crate::error::AccountIssue, i64)> {
        Vec::new()
    }
    /// 仅由管理员确认后调用。不得从聊天或额度轮询路径自动兑换。
    async fn redeem_reset_card(
        &self,
        _account: &Account,
        _request: &ResetCardRequest,
    ) -> Result<ResetCardResult, UpstreamError> {
        Err(UpstreamError::bad_request("此 provider 不支持重置卡"))
    }

    /// 家族标识,如 `"kiro"` / `"claude-subprocess"` / `"claude-dario"`。
    fn family(&self) -> &'static str;

    /// 账号字段定义:驱动 admin 前端表单 + accounts.yaml 校验。
    fn account_schema(&self) -> &'static [FieldSpec];

    /// 加载期校验一个账号字段是否完整可用(fail-fast,审查 M5)。
    ///
    /// 默认通过;provider 覆盖以在 worker 启动时拒绝缺关键字段的账号
    /// (如 Kiro 缺 refresh_token / machine_id),避免跑到首个真实请求才深处炸。
    fn validate_account(&self, _account: &Account) -> Result<(), UpstreamError> {
        Ok(())
    }

    /// 列出支持的模型(catalog / `/v1/models`)。
    async fn list_models(&self) -> Result<Vec<ModelInfo>, UpstreamError>;

    /// 核心:吃 Anthropic-native 请求,吐 [`StreamItem`] 事件流。
    ///
    /// 失败返回 `Err(UpstreamError)`；提交后确认丢失必须标注 delivery=Unknown，
    /// 已知被接纳则标注 Submitted。gw-app 结合送达事实、输出阶段和预算决定恢复。
    async fn chat(&self, req: ChatRequest, ctx: &CallCtx) -> Result<ChatStream, UpstreamError>;

    /// 同 [`Self::chat`],但调用方保留原请求(同号/换号重试、终态原文日志都要它)。
    ///
    /// 默认克隆一份交给 [`Self::chat`]。会就地改写报文的 provider 可覆盖为「只在确实要改时
    /// 才复制」,省掉每次发送的整份请求副本;发往上游的字节必须与 `chat(req.clone())` 一致。
    async fn chat_ref(&self, req: &ChatRequest, ctx: &CallCtx) -> Result<ChatStream, UpstreamError> {
        self.chat(req.clone(), ctx).await
    }

    /// 是否支持原生 Responses 通道。默认不支持，现有 provider 无需修改。
    fn native_responses(&self) -> bool {
        false
    }

    /// 原生 Responses 请求入口。默认明确拒绝，不改变现有 provider 行为。
    async fn chat_native(
        &self,
        _req: NativeRequest,
        _ctx: &CallCtx,
    ) -> Result<NativeStream, UpstreamError> {
        Err(UpstreamError::bad_request(
            "该 provider 不支持原生 /v1/responses 通道",
        ))
    }

    /// 清除本 provider 内置协议守卫的锁存状态（默认 no-op）。
    /// worker / admin 人工恢复通道时通过该钩子放行，无需 downcast 具体 provider。
    fn reset_protocol_guard(&self) {}

    /// 按预期世代条件清除协议守卫锁存（默认兼容回退到无条件 `reset_protocol_guard`）。
    /// 返回 `Ok(seq)` 表示已清除，`Err(actual_seq)` 表示守卫世代已推进，调用方应拒绝对新锁存的覆盖。
    fn reset_protocol_guard_if_seq(&self, expected_seq: Option<u64>) -> Result<u64, u64> {
        self.reset_protocol_guard();
        Ok(expected_seq.unwrap_or(0))
    }

    /// 清除本 provider 内置协议守卫对单个账号的隔离状态与伴随冷却态（默认 no-op）。
    /// 供 `POST /accounts/{id}/reset` 人工救号时解除单号协议隔离，不影响全池其他账号。
    fn clear_account_protocol_guard(&self, _account_id: &str) {}

    /// featureConfiguration 的聚合健康快照；只有实际实现该客户端的 provider 返回。
    /// 不得包含单号配置、账号标识或任何令牌。
    fn feature_config_health(&self) -> Option<serde_json::Value> {
        None
    }

    /// 从请求派生**会话亲和键**(worker 据此把同会话钉到组内同一账号)。
    ///
    /// 默认 `None` = 无亲和(每次按负载选号)。Kiro 覆盖为派生的 conversationId
    /// (与上游 prefix cache 的会话粒度同源),保证同会话稳定命中同账号缓存。
    /// 此键应**只依赖请求内容**(无副作用),且与 provider 实际发往上游的会话标识一致。
    fn affinity_key(&self, _req: &ChatRequest) -> Option<String> {
        None
    }

    /// 从请求派生**调度钉号键**(粒度到「会话 + 线程」),只给最优控制调度器用。
    ///
    /// 与 [`Self::affinity_key`] 分开:后者还要进 `CallCtx.session_id/cache_key`(cursor 拿它
    /// 做服务端续聊、dario 拿它做 `x-session-id`),语义不能动;本键只影响选号。
    /// 默认 `None` = 该 provider 不提供线程粒度(调度器此时也不会对它启用最优控制调度)。
    fn thread_key(&self, _req: &ChatRequest) -> Option<String> {
        None
    }

    /// 该账号能否服务该模型(调度选号过滤)。默认全部支持。
    ///
    /// Kiro 覆盖:FREE 订阅不支持 opus——不过滤的话 opus 请求会落到 FREE 号,
    /// 上游 403 被误判 TokenInvalid 而**永久禁用健康号**(对齐 kiro.rs
    /// `supports_opus` 过滤,token_manager.rs:833)。订阅信息未知时放行
    /// (首次配额查询会回填 subscription_title)。**必须无副作用且快**:
    /// 调度器在锁内对每个候选账号调用。
    fn account_supports_model(&self, _account: &Account, _model: &str) -> bool {
        true
    }

    /// 该账号此刻能不能接请求(与模型无关的运行态,如所在子机离线/被排空)。默认都能。
    ///
    /// 与 [`Self::account_supports_model`] 分开:后者全滤空时对外是 400「换模型」,
    /// 而本钩子全滤空是我方运行态问题,worker 会改报 503。**必须无副作用且快**:
    /// 调度器在锁内对每个候选账号调用。
    fn account_routable(&self, _account: &Account) -> bool {
        true
    }

    /// 刷新账号凭据(token),返回更新后的 `Account`。
    ///
    /// **回写契约(H4)**:返回的 `Account` 由 **gw-app 负责写回 store**;provider
    /// 只做刷新计算,不自行持久化。**并发契约**:同一账号同时只允许一个 in-flight
    /// refresh(gw-app 以 per-account 锁/单飞去重保证),避免两请求并发刷新互相
    /// 覆盖 token。**出口契约**:刷新必须与该账号发包走同一出口(防封铁律)——实现应
    /// 用与 chat 相同的按账号出口解析(账号专属代理 → 默认代理 → 进程源 IP,见 [`CallCtx`])。
    async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError>;

    /// 管理员/运维手动强制刷新凭据（默认透传 `refresh_auth`；Codex 覆盖为发送 `refresh_reason: "forced"`）。
    async fn refresh_auth_forced(&self, account: &Account) -> Result<Account, UpstreamError> {
        self.refresh_auth(account).await
    }

    /// access_token 到期前主动刷新的提前量；Codex 与官方客户端一致使用 300 秒。
    fn refresh_lead_secs(&self) -> u64 {
        60
    }

    /// 按账号维度计算 access_token 到期前主动刷新的提前量（秒）。
    /// 默认委托 [Self::refresh_lead_secs]；支持抖动刷新的 provider（如 `google-plan`）
    /// 可按 `(account_id, expires_at)` 派生确定性随机提前量（如 120..=900s），消除整池节拍器刷新。
    fn refresh_lead_secs_for(&self, _account: &Account) -> u64 {
        self.refresh_lead_secs()
    }

    /// 遇到上游 401/被拒后的强制刷新冷却时长（默认 600s）。
    /// 对于短期 AT 通道（如 Kilo 的 600s AT），600s 冷却等于整个 AT 生命周期，会阻止正常续期并误判死号，
    /// 可覆盖为更短冷却（如 30s）。
    fn rejection_refresh_cooldown(&self) -> std::time::Duration {
        std::time::Duration::from_secs(600)
    }

    /// 取走 provider 内部在异步流或控制面静默触发的账号级协议守卫拦截记录（清空语义），
    /// 供 worker 转发到统一的 `record_guard_blocked` 通知管线（邮件 / Qmsg / Webhook）。默认空实现。
    fn drain_guard_block_notifications(&self) -> Vec<(String, UpstreamError)> {
        Vec::new()
    }

    /// 轮询 provider 侧捕获的「外部 token 轮换」,取走上报表(清空语义)。
    ///
    /// 有的 provider 的凭据还有**另一个写者**(如当年 cursor CLI 驱动的子进程,2026-11-10 已删除)会自刷新并
    /// 回写自己的 auth.json,号库里的 refresh_token 随之被上游作废 —— 不捕获的话,
    /// gw-app 下次用旧 rt 刷新直接 invalid_grant,号被判死。provider 观测到轮换
    /// 就记录在此;worker 周期任务取走后做 CAS 落库(增量键与 `refresh_auth`
    /// 回写口径一致:access_token / refresh_token / expires_at)。默认空实现。
    ///
    /// 增量**也可以不带 access_token**:那是非凭据的 extra 更新(如 gw-cursor
    /// 已删除的 sandchat 驱动当年的 `sand_agent_id` 缓存),worker 跳过 token CAS 直接 merge 落库。
    fn poll_token_updates(
        &self,
    ) -> Vec<(
        String,
        std::collections::BTreeMap<String, serde_json::Value>,
    )> {
        Vec::new()
    }

    /// 热应用运行时设置(worker 启动时一次 + 之后每 30s 轮询),无需重启。`settings` 是有效
    /// [`crate::config::SystemSettings`] 序列化后的 JSON(扁平字段)。默认 no-op。
    /// **本上游自己的设置都在这里读**(出口代理、计费、图像、cache_sim、cursor 的追加模型 /
    /// 护栏 / CLI 说明……),worker 不替任何上游下发专属设置。
    /// **必须快、线程安全**(实现内部用 RwLock 等承接,Provider 自身仍按 `&self` 不可变共享)。
    ///
    /// 返回 `Err(原因)` = 有设置项没应用上(该项沿用上一份有效值)。worker 把原因并进本轮
    /// 设置同步错误、在面板上说出来 —— 应用失败绝不能让面板显示「一致」。
    fn apply_hot_settings(&self, _settings: &serde_json::Value) -> Result<(), String> {
        Ok(())
    }

    /// 健康接口 `settings` 段里本上游额外回显的字段(如 cursor 护栏策略句的指纹
    /// `cursor_guard_rev`),回答「线上跑的是哪一版设置」。默认无。
    fn settings_fingerprints(&self) -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::new()
    }

    /// 本 provider 是否**真的**热应用 provider 级设置(缓存计费、图像压缩、实验开关)。
    ///
    /// 默认 `false`,与 [`Self::apply_hot_settings`] 的默认 no-op 保持一致 ——
    /// 二者必须同进退,只覆盖其中一个就是在撒谎。
    ///
    /// 存在的理由:worker 的 `/health` 要回显「我此刻在用什么设置」给面板核对。
    /// 对**没有**覆盖 `apply_hot_settings` 的 provider(如 claude-dario),
    /// provider 级设置改了永远不生效(要重启),但 worker 算得出「有效配置」照样能报出来 ——
    /// 面板会显示绿色「一致」,把原本要抓的那个 bug 原样重演一遍。
    /// 所以这件事必须由 provider 自己声明,不能让面板按 family 名去猜。
    fn hot_settings_supported(&self) -> bool {
        false
    }

    // ───────── 各上游自己的处理特征(2026-10-28 从 worker 的 `family == …` 分支收回) ─────────
    //
    // 默认值 = 此前「其它上游」走的那条分支。通用 worker 只问这些方法,不再按上游名分支。

    /// 是否挂载 Anthropic `/v1/messages` 入口（默认 `true`）。
    /// 仅原生支持 `/v1/responses` 的通道（如 `kilo`）返回 `false`，worker 立即回 `404` +
    /// `x-gw-endpoint-unavailable: 1`，零账号租约与零上游刷新，并允许 router 在混合分组中安全切流。
    fn messages_wire(&self) -> bool {
        true
    }

    /// 是否挂载 OpenAI 线缆入口(`/v1/chat/completions` + `/v1/responses`)。默认不挂:
    /// 主链路全程 Anthropic、零转换,是刻意保住的资产;只有客户端说 OpenAI 的上游才挂。
    fn openai_wire(&self) -> bool {
        false
    }

    /// 是否挂载 `/v1/chat/completions` 入口（默认跟随 [`Self::openai_wire`]）。
    fn chat_completions_wire(&self) -> bool {
        self.openai_wire()
    }

    /// 是否挂载 `/v1/responses` 入口（默认跟随 [`Self::openai_wire`]）。
    fn responses_wire(&self) -> bool {
        self.openai_wire()
    }

    /// 会话亲和键是否再按**客户 key** 分一层。有服务端续写的上游(同一键 = 同一份上游
    /// 会话)不分层就是跨客户串话;每轮重传全量历史的上游分层只会无谓打散前缀缓存。
    fn affinity_scoped_by_client(&self) -> bool {
        false
    }

    /// 是否启用 suspend 生命周期(退避 / 观察期 / 退役 / 落库)。默认关 = 平冷却、到期复活。
    fn suspend_lifecycle(&self) -> bool {
        false
    }

    /// 本上游的计费模型能否用最优控制调度器(代价指数)。默认不能(没标定过的上游恒走旧版)。
    fn cost_index_capable(&self) -> bool {
        false
    }

    /// 最优控制调度器用哪套计价模型(只在 [`Self::cost_index_capable`] 时有意义)。
    /// 冷热价差、缓存热度曲线、换号代价、每号会话上限都随它走,见 gw-app `cost_index::CostModel`。
    fn cost_model(&self) -> CostModelKind {
        CostModelKind::Kiro
    }

    /// 代价指数里该号是否按**企业号**计价(只在 [`Self::cost_index_capable`] 时有意义)。
    fn enterprise_priced(&self, _account: &Account) -> bool {
        false
    }

    /// 本 worker **绝不能刷新**的号(长期有效的 key,或令牌交给别的进程独占刷新)。
    /// 这类号视为凭据恒新鲜;遇到 TokenInvalid 直接按失效处理,不「刷新后重试」。
    fn refresh_exempt(&self, _account: &Account) -> bool {
        false
    }

    /// 启动装载账号时是否按 [`Self::validate_account`] 过滤(不合格的号挡在池外)。
    /// 默认不过滤:有的上游存量号会合法地缺字段,靠运行时兜底。
    fn validate_on_load(&self) -> bool {
        false
    }

    /// 「刷新成功、重试仍失败」时对错误重新归类。默认原样(刷新成功仍被拒 = 凭据真死)。
    fn reclassify_retry_error(&self, e: UpstreamError) -> UpstreamError {
        e
    }

    /// 请求日志里「发给上游的实际报文」(`kiro_payload` 列)。默认不渲染(`None`)。
    /// 在落库的阻塞任务里调用,不在请求热路径上。
    fn render_upstream_payload(&self, _req: &ChatRequest, _account: &Account) -> Option<String> {
        None
    }

    /// 原生 Responses 请求日志的上游报文；默认复用现有渲染入口。
    fn render_native_upstream_payload(
        &self,
        req: &NativeRequest,
        account: &Account,
    ) -> Option<String> {
        let body = serde_json::from_str(&req.body).ok()?;
        self.render_upstream_payload(&ChatRequest::from_anthropic_body(body), account)
    }

    /// 取出本次原生请求的降级/安全缓冲诊断摘要（取走清空语义；非 Codex provider 默认 `None`）。
    fn take_native_diagnostics(
        &self,
        _req: &NativeRequest,
        _account: &Account,
    ) -> Option<NativeDiagnostics> {
        None
    }

    /// worker 从 DB 同步当前有效账号列表后回调（默认空操作）。
    /// Codex provider 据此推进权威配置版本、清扫过期空闲 HTTP/2 连接池并回收已删除账号的传输状态与会话。
    fn sync_accounts(&self, _accounts: &[Arc<Account>]) {}

    /// 独立周期清扫过期空闲传输连接（如 YAML-only 降级模式下无 DB 同步定时任务时由后台定期调用）。
    fn sweep_idle_transports(&self) {}

    /// `/v1/models` 对外目录按本 worker 持有的账号再裁一次(默认原样)。
    /// 例:cursor 纯 bot 池只出 bot 能接的那一项,免得客户端点到接不了的模型。
    fn models_for_accounts(
        &self,
        list: Vec<ModelInfo>,
        _accounts: &[Arc<Account>],
    ) -> Vec<ModelInfo> {
        list
    }

    /// worker 启动时要提醒运维的配置约束(按 warn 打日志)。`egress` 是本 worker 出口的描述。
    fn startup_warnings(&self, _egress: &str) -> Vec<String> {
        Vec::new()
    }

    /// 从 profileArn 读出它所在的**已知**服务区(用于发现 profileArn 后修正账号的 region)。
    /// 认不出 / 无此概念 → `None`(默认,不改动)。纯函数,不发网络请求。
    fn region_from_profile_arn(&self, _arn: &str) -> Option<&'static str> {
        None
    }

    /// 查询账号内存缓存的额度快照（只读、零网络 I/O；默认 `None`）。
    fn cached_account_quota(&self, _account_id: &str) -> Option<AccountQuota> {
        None
    }

    /// 查询账号配额(只读;`getUsageLimits` 这类接口)。返回 `Ok(None)` = 该 provider
    /// 不支持配额查询(默认)。**安全契约**:实现只发只读请求(刷新 + GET),绝不触发
    /// 计费/发包动作。account 应已带有效 access_token(调用方先 ensure_credentialed)。
    async fn account_quota(
        &self,
        _account: &Account,
    ) -> Result<Option<AccountQuota>, UpstreamError> {
        Ok(None)
    }

    /// 查询该账号常驻子进程最近一次真实业务活动的 Unix 秒数（不含后台静默配额巡检）。
    /// 返回 `None` 表示无存活守护进程或该 provider 无常驻子进程概念。
    fn daemon_last_activity_at(&self, _account: &Account) -> Option<i64> {
        None
    }

    /// 是否支持设置超额(on-demand)额度。默认 `false`。
    ///
    /// 与 [`Self::set_on_demand_limit`] 必须同进退:只覆盖其中一个就是在撒谎
    /// (面板会给不支持的 provider 渲染出一个必然失败的入口)。
    fn on_demand_supported(&self) -> bool {
        false
    }

    /// 设置账号的超额(on-demand)额度上限。`limit_usd = None`/`Some(0)` = **关闭**超额。
    ///
    /// ⚠️ 与 [`Self::account_quota`] 的只读契约不同,这是**写**操作:它改的是上游账号的
    /// 计费设置(开启后套餐用尽将产生真实费用)。调用方必须是显式的运维动作,
    /// 绝不能放进任何轮询/自动路径。
    ///
    /// 默认返回 `Unsupported` 错误。**出口契约**同 refresh:与该账号发包走同一出口。
    async fn set_on_demand_limit(
        &self,
        _account: &Account,
        _limit_usd: Option<u32>,
    ) -> Result<(), UpstreamError> {
        Err(UpstreamError::new(
            UpstreamErrorKind::Other,
            "该 provider 不支持设置超额额度",
        ))
    }

    /// 是否支持「重置卡」(Codex 的 rate-limit reset credit)。默认 `false`。
    /// 与 [`Self::consume_reset_credit`] 必须同进退(理由同 [`Self::on_demand_supported`])。
    fn reset_credit_supported(&self) -> bool {
        false
    }

    /// 用掉该号的**一张重置卡**,清空它的 5h/周窗口。
    ///
    /// ⚠️ 写操作且不可逆(卡用掉就没了):只能由 admin 面板的显式运维动作触发,
    /// 绝不放进任何轮询/自动路径。出口契约同 refresh:与该账号发包走同一出口、同一身份。
    ///
    /// `redeem_request_id` 是**幂等键**:同一次人工确认(含它的任何重试)必须复用同一个值,
    /// 上游据此对重复提交回 `already_redeemed` 而不是再扣一张。由调用方(面板)生成。
    async fn consume_reset_credit(
        &self,
        _account: &Account,
        _redeem_request_id: &str,
    ) -> Result<ResetCreditOutcome, UpstreamError> {
        Err(UpstreamError::new(
            UpstreamErrorKind::Other,
            "该 provider 不支持重置卡",
        ))
    }

    /// 拉取上游**模型目录**(只读;Kiro 的 `ListAvailableModels`)。返回 `Ok(None)` =
    /// 该 provider 不支持(默认)。**安全契约**与 [`Provider::account_quota`] 相同:
    /// 只发只读请求,绝不触发计费/发包。
    ///
    /// 返回原样 JSON 而非强类型,是为了让 gw-core 不依赖任一 provider 的目录形态 ——
    /// 调用方只负责落库与透出,解释权归各 provider。
    async fn model_catalog(
        &self,
        _account: &Account,
    ) -> Result<Option<serde_json::Value>, UpstreamError> {
        Ok(None)
    }

    /// `account_quota` 是否为**本地廉价读**(无上游往返)。默认 `false`:像 Kiro 那样每次
    /// 走 `getUsageLimits` 上游查询,gw-app 用 TTL 缓存节流(含失败节流)。返回 `true` 的
    /// provider(如 dario:配额从实时聊天流量的响应头捕获、`account_quota` 只读内存快照)
    /// 告诉 gw-app **不要**把它压在"昂贵调用"的 TTL 后——尤其别让一条陈旧的 `None` 把刚
    /// 从流量捕获到的快照挡住 ~60s(否则面板首次出数据要等一个 TTL,体感"不实时")。
    fn quota_is_local(&self) -> bool {
        false
    }

    /// 后台额度轮询与 `/health` 是否**被动**读取。默认 `false`:照旧走 [`Self::account_quota`]
    /// (Kiro 等:刷新凭据 + 查上游)。
    ///
    /// 返回 `true` 的 provider,worker 的后台轮询与 `/health` 改调
    /// [`Self::passive_account_quota`],**不刷新凭据、不拉起进程、不打上游**;
    /// 管理台手动验活等人工动作仍走 `account_quota`。
    ///
    /// 2026-12-10 为 agy 引入:官方客户端只在启动时查一次额度,我们每 4~5 分钟对所有号轮询
    /// (连闲置号、停用号也拉起进程、续期令牌),是号池整批被识别的嫌疑之一。
    fn quota_is_passive(&self) -> bool {
        false
    }

    /// 被动读取账号额度:只返回 provider 手里已有的快照(带上游查询时刻),绝不发网络请求。
    /// 没有快照 → `None`。只在 [`Self::quota_is_passive`] 为 `true` 时被调用。
    async fn passive_account_quota(&self, _account: &Account) -> Option<QuotaSnapshot> {
        None
    }

    /// 被动额度 provider 的**定时主动刷新**:距下一次刷新还要多久(2026-12-11)。
    /// `None`(默认)= 不做定时主动刷新。
    ///
    /// worker 给每个号**各自**排期、到点单独触发,不按统一节拍成批刷新;间隔由 provider 自己抽
    /// (agy 用两层对数正态,见 `gw_agy::pace`)。`first` = 本进程里该号的第一次排期
    /// (重启后尽快把管理台额度填上,同样随机错开)。
    fn quota_refresh_delay(&self, _account_id: &str, _first: bool) -> Option<std::time::Duration> {
        None
    }

    /// 定时主动刷新一次额度,返回刷新后的快照(带上游查询时刻);拿不到 → `None`。
    /// 只在 [`Self::quota_refresh_delay`] 返回 `Some` 时被调用。默认走 [`Self::account_quota`]。
    async fn scheduled_quota_refresh(&self, account: &Account) -> Option<QuotaSnapshot> {
        match self.account_quota(account).await {
            Ok(Some(quota)) => Some(QuotaSnapshot { quota, observed_at: std::time::SystemTime::now() }),
            _ => None,
        }
    }

    /// 发现该账号缺失的 profileArn(如 Kiro 的 `ListAvailableProfiles`)。
    ///
    /// 返回 `Ok(Some(arn))` = 发现到一个新 profileArn(gw-app 负责持久化进账号 extra,
    /// 与 [`Self::refresh_auth`] 同样的 H4 回写契约);`Ok(None)` = 账号已有可用值、
    /// 不需要、或该 provider 无此概念(默认)。**只读发现调用**,绝不发推理包。
    /// account 应已带有效 access_token(调用方先 ensure_credentialed)。
    async fn discover_profile_arn(
        &self,
        _account: &Account,
    ) -> Result<Option<String>, UpstreamError> {
        Ok(None)
    }

    /// 强制发现 profileArn(**绕过固定兜底短路**)。付费 builderid 号被免费层共享 ARN
    /// 短路、拿不到自己的 profile 时,gw-app 在配额 403 兜底里调本方法查真实值。默认无此
    /// 概念 → `Ok(None)`。**只读发现调用**,绝不发推理包;account 须已带有效 access_token。
    async fn force_discover_profile_arn(
        &self,
        _account: &Account,
    ) -> Result<Option<String>, UpstreamError> {
        Ok(None)
    }

    /// OAuth 上号:`authorization_code` → token set,返回 JSON 对象
    /// `{access_token, refresh_token, expires_at}`(由 gw-app 并入账号 extra 后入库)。
    /// 默认 provider 不支持(返回 BadRequest)。
    ///
    /// **出口契约(防封铁律)**:实现**必须**让换码出口与该号将来 refresh/chat 同一 egress IP
    /// (铸 token IP≠发包 IP = 关联封号);`proxy` = 该号 `extra.proxy`(`None`=组默认出口)。
    /// consent(浏览器登录同意)那一跳由操作员人肉完成,其 IP 不在本契约范围(code 数秒失效)。
    async fn oauth_exchange(
        &self,
        _proxy: Option<&str>,
        _code: &str,
        _verifier: &str,
        _state: &str,
    ) -> Result<serde_json::Value, UpstreamError> {
        Err(UpstreamError::bad_request("该 provider 不支持 OAuth 上号"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_card_request_requires_confirmation_and_stable_valid_ids() {
        let mut request = ResetCardRequest { confirmed: false, grant_id: "gift".into(), request_id: "req-1".into() };
        assert!(request.validate().is_err());
        request.confirmed = true;
        assert!(request.validate().is_ok());
        request.request_id.clear();
        assert!(request.validate().is_err());
        request.request_id = "req-2".into();
        request.grant_id = "../../other".into();
        assert!(request.validate().is_err());
    }

    #[test]
    fn control_betas_keep_only_explicit_protocol_flags_in_first_seen_order() {
        assert_eq!(control_beta_header([
            "context-1m-2025-08-07, per-turn-control-2026-07-01,unknown-beta",
            "mid-conversation-system-2026-04-07,per-turn-control-2026-07-01",
            "thinking-binding-controls-2026-08-01,thinking-binding-controls-2026-08-01",
            "oauth-2025-04-20,fallback-credit-2026-06-01,extended-cache-ttl-2025-04-11",
        ]).as_deref(), Some("per-turn-control-2026-07-01,mid-conversation-system-2026-04-07,thinking-binding-controls-2026-08-01"));
    }

    #[test]
    fn control_betas_do_not_invent_missing_or_unknown_flags() {
        for values in [vec![], vec!["", " , "], vec!["PER-TURN-CONTROL-2026-07-01", "unknown-beta"]] {
            assert!(control_beta_header(values).is_none());
        }
        assert_eq!(control_beta_header(["per-turn-control-2026-07-01"]).as_deref(),
            Some("per-turn-control-2026-07-01"));
    }

    #[test]
    fn control_betas_are_request_metadata_not_body_fields() {
        let body = serde_json::json!({"model": "m", "messages": [{"role": "user", "content": "hi"}],
            "anthropic_beta": "per-turn-control-2026-07-01"});
        let mut req = ChatRequest::from_anthropic_body(body.clone());
        assert!(req.anthropic_beta().is_none(), "JSON cannot supply trusted header metadata");
        req.set_anthropic_beta(["per-turn-control-2026-07-01,unknown-beta"]);
        assert_eq!(req.clone().anthropic_beta(), Some("per-turn-control-2026-07-01"));
        assert_eq!(req.body, body);
        req.set_anthropic_beta(std::iter::empty());
        assert!(req.anthropic_beta().is_none());
    }

    #[test]
    fn chat_request_parses_model_and_stream() {
        let body = serde_json::json!({
            "model": "claude-opus-4-8",
            "stream": true,
            "messages": []
        });
        let req = ChatRequest::from_anthropic_body(body);
        assert_eq!(req.model, "claude-opus-4-8");
        assert!(req.stream);
        let next = req.with_body(serde_json::json!({"model": "other"}));
        assert_eq!(next.model, "other");
        assert!(!next.stream);
    }

    #[test]
    fn chat_request_defaults_non_stream() {
        let body = serde_json::json!({"model": "m"});
        let req = ChatRequest::from_anthropic_body(body);
        assert!(!req.stream);
    }

    #[test]
    fn sse_event_wire_format() {
        let e = SseEvent::new(
            "message_start",
            serde_json::json!({"type": "message_start"}),
        );
        let wire = e.to_wire().unwrap();
        assert!(wire.starts_with("event: message_start\n"));
        assert!(wire.contains("data: {"));
        assert!(wire.ends_with("\n\n"));
    }

    #[test]
    fn chat_usage_defaults_zero() {
        let u = ChatUsage::default();
        assert_eq!(u.input_tokens, 0);
        assert_eq!(u.cache_read_tokens, 0);
    }

    struct DefaultProvider;

    #[async_trait]
    impl Provider for DefaultProvider {
        fn family(&self) -> &'static str {
            "default"
        }

        fn account_schema(&self) -> &'static [FieldSpec] {
            &[]
        }

        async fn list_models(&self) -> Result<Vec<ModelInfo>, UpstreamError> {
            Ok(Vec::new())
        }

        async fn chat(
            &self,
            _req: ChatRequest,
            _ctx: &CallCtx,
        ) -> Result<ChatStream, UpstreamError> {
            unimplemented!("默认 native 测试不经过 Anthropic 入口")
        }

        async fn refresh_auth(&self, account: &Account) -> Result<Account, UpstreamError> {
            Ok(account.clone())
        }
    }

    #[test]
    fn native_request_reads_model_and_stream_without_changing_body() {
        let body = r#"{"model":"gpt-test","stream":true,"input":[]}"#;
        let request = NativeRequest::from_responses_body(body.to_owned(), Vec::new()).unwrap();
        assert_eq!(request.wire, NativeWire::Responses);
        assert_eq!(request.model, "gpt-test");
        assert!(request.stream);
        assert_eq!(request.body, body);
    }

    #[test]
    fn native_request_ids_are_unique_per_request() {
        let first = NativeRequest::from_responses_body(
            r#"{"model":"gpt-test","input":[]}"#.to_owned(),
            Vec::new(),
        )
        .unwrap();
        let second = NativeRequest::from_responses_body(
            r#"{"model":"gpt-test","input":[]}"#.to_owned(),
            Vec::new(),
        )
        .unwrap();
        assert_ne!(first.request_id, second.request_id);
        assert!(!first.request_id.is_empty());
    }

    #[test]
    fn native_defaults_reject_without_changing_existing_providers() {
        let provider = DefaultProvider;
        assert!(!provider.native_responses());
        let request = NativeRequest::from_responses_body(
            r#"{"model":"gpt-test","input":[]}"#.to_owned(),
            Vec::new(),
        )
        .unwrap();
        let account = Arc::new(Account {
            account_id: "a".to_owned(),
            provider: "default".to_owned(),
            max_concurrency: 1,
            disabled: false,
            created_at: 0,
            extra: Default::default(),
        });
        let error = match futures::executor::block_on(provider.chat_native(
            request,
            &CallCtx {
                account,
                session_id: String::new(),
                cache_key: String::new(),
            },
        )) {
            Err(error) => error,
            Ok(_) => panic!("默认 chat_native 应拒绝"),
        };
        assert_eq!(error.kind, UpstreamErrorKind::BadRequest);
    }
}
